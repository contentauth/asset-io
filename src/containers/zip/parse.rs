// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

use std::{
    borrow::Cow,
    collections::{hash_map::RandomState, HashMap},
    hash::BuildHasher,
    mem::size_of,
    sync::Arc,
};

use super::{
    check_path, intern, invalid, u16_at, u32_at, u64_at, Directory, Entry, CENTRAL, DESCRIPTOR,
    END, END64, LOCAL, LOCATOR, MANIFEST_PATH,
};
use crate::{
    container_api::{
        ContainerHandler, Io, ItemInfo, StructureBuilder, MAX_SEGMENTS, MAX_SEGMENT_SIZE,
    },
    ByteRange, Encoding, Error, ItemKind, Name, Result, SegmentId, SegmentKind, Structure,
    TransferEncoding,
};

struct End {
    at: u64,
    start: u64,
    size: u64,
    count: u64,
    end64: Option<u64>,
}

pub(super) fn checked_end(at: u64, len: u64, bound: u64) -> Result<u64> {
    at.checked_add(len)
        .filter(|&end| end <= bound)
        .ok_or_else(|| invalid("record extends beyond its containing region"))
}

// Locate and bound the end records. The archive offset is fixed at zero: no
// recovery scans through member data or unbounded ZIP64 extensible sectors.
async fn end_record(io: &mut Io) -> Result<End> {
    if io.len() < 22 {
        return Err(invalid("missing end of central directory"));
    }
    let tail_len = io.len().min(22 + u16::MAX as u64) as usize;
    let tail_at = io.len() - tail_len as u64;
    let tail = io.read_vec(tail_at, tail_len).await?;
    let pos = (0..=tail_len - 22)
        .rev()
        .find(|&at| {
            u32_at(&tail, at) == END && at + 22 + u16_at(&tail, at + 20) as usize == tail_len
        })
        .ok_or_else(|| invalid("missing end of central directory"))?;
    let h = &tail[pos..pos + 22];
    if u16_at(h, 4) != 0 || u16_at(h, 6) != 0 {
        return Err(Error::UnsupportedFeature("multi-disk ZIP"));
    }
    if u16_at(h, 8) != u16_at(h, 10) {
        return Err(invalid("inconsistent entry counts"));
    }
    let mut end = End {
        at: tail_at + pos as u64,
        start: u32_at(h, 16) as u64,
        size: u32_at(h, 12) as u64,
        count: u16_at(h, 10) as u64,
        end64: None,
    };
    let mut locator = [0; 20];
    if end.at >= 20 {
        io.read_at(end.at - 20, &mut locator).await?;
    }
    if u32_at(&locator, 0) == LOCATOR {
        if u32_at(&locator, 4) != 0 || u32_at(&locator, 16) != 1 {
            return Err(Error::UnsupportedFeature("multi-disk ZIP64"));
        }
        let at = u64_at(&locator, 8);
        checked_end(at, 56, end.at - 20)?;
        let mut h = [0; 56];
        io.read_at(at, &mut h).await?;
        if u32_at(&h, 0) != END64 || u64_at(&h, 4) < 44 {
            return Err(invalid("invalid ZIP64 end record"));
        }
        let length = u64_at(&h, 4)
            .checked_add(12)
            .ok_or_else(|| invalid("ZIP64 length overflow"))?;
        if checked_end(at, length, end.at - 20)? != end.at - 20 {
            return Err(invalid("ZIP64 end record does not meet locator"));
        }
        if length > u16::MAX as u64 + 56 {
            return Err(Error::LimitExceeded {
                what: "ZIP64 end metadata",
                limit: u16::MAX as u64 + 56,
            });
        }
        if u32_at(&h, 16) != 0 || u32_at(&h, 20) != 0 {
            return Err(Error::UnsupportedFeature("multi-disk ZIP64"));
        }
        let count = u64_at(&h, 32);
        let size = u64_at(&h, 40);
        let start = u64_at(&h, 48);
        if u64_at(&h, 24) != count
            || (end.count != u16::MAX as u64 && end.count != count)
            || (end.size != u32::MAX as u64 && end.size != size)
            || (end.start != u32::MAX as u64 && end.start != start)
        {
            return Err(invalid("ZIP32 and ZIP64 end records disagree"));
        }
        end.count = count;
        end.size = size;
        end.start = start;
        end.end64 = Some(at);
    } else if end.count == u16::MAX as u64
        || end.size == u32::MAX as u64
        || end.start == u32::MAX as u64
    {
        return Err(invalid("missing ZIP64 locator"));
    }
    let bound = end.end64.unwrap_or(end.at);
    if checked_end(end.start, end.size, bound)? != bound {
        return Err(Error::UnsupportedFeature(
            "ZIP central-directory signatures or extra end records",
        ));
    }
    if end.count > (MAX_SEGMENTS / 3) as u64 {
        return Err(Error::LimitExceeded {
            what: "ZIP entries",
            limit: (MAX_SEGMENTS / 3) as u64,
        });
    }
    if end.count > end.size / 46 {
        return Err(invalid("entry count exceeds directory size"));
    }
    Ok(end)
}

struct Extras<'a> {
    uncompressed: u64,
    compressed: u64,
    // Value and position of a ZIP64 local-header offset, if present.
    offset: Option<(u64, Option<usize>)>,
    unicode_path: Option<&'a [u8]>,
}

// Parse the extra fields used for validation. ZIP64 values appear, in order,
// only for fixed fields holding 0xFFFFFFFF; trailing ZIP64 bytes are ignored.
fn parse_extras(
    extra: &[u8],
    uncompressed: u32,
    compressed: u32,
    offset: Option<u32>,
) -> Result<Extras<'_>> {
    let mut zip64 = None;
    let mut unicode_path = None;
    let mut at = 0;
    while at < extra.len() {
        if extra.len() - at < 4 {
            return Err(invalid("truncated extra field"));
        }
        let end = at + 4 + u16_at(extra, at + 2) as usize;
        if end > extra.len() {
            return Err(invalid("truncated extra-field payload"));
        }
        let duplicate = match u16_at(extra, at) {
            1 => zip64.replace((at + 4, end)).is_some(),
            0x7075 => unicode_path.replace(&extra[at + 4..end]).is_some(),
            _ => false,
        };
        if duplicate {
            return Err(invalid("duplicate ZIP64 or Unicode path extra field"));
        }
        at = end;
    }
    let (mut at, end) = zip64.unwrap_or((0, 0));
    let mut value = |fixed: u32| {
        if fixed != u32::MAX {
            return Ok((fixed as u64, None));
        }
        if end - at < 8 {
            return Err(invalid("missing ZIP64 field"));
        }
        at += 8;
        Ok((u64_at(extra, at - 8), Some(at - 8)))
    };
    Ok(Extras {
        uncompressed: value(uncompressed)?.0,
        compressed: value(compressed)?.0,
        offset: offset.map(value).transpose()?,
        unicode_path,
    })
}

/// The item of a member: its stored bytes, wrapped as its compression method says.
pub(super) fn member_info(e: &Entry, path: &str) -> ItemInfo {
    let transfer = match (e.flags & 1, e.method) {
        (0, 0) => TransferEncoding::Identity,
        (0, 8) => TransferEncoding::Deflate,
        (1, _) => TransferEncoding::Unknown(Cow::Borrowed("zip-encrypted")),
        (_, method) => TransferEncoding::Unknown(Cow::Owned(format!("zip-method-{method}"))),
    };
    ItemInfo::new(ItemKind::EmbeddedAsset, Encoding::Asset)
        .transfer(transfer)
        .uri(path.to_owned())
}

pub(super) async fn parse(handler: Arc<dyn ContainerHandler>, mut io: Io) -> Result<Structure> {
    let end = end_record(&mut io).await?;
    // The count is bounded by the directory size, which lies within the input.
    let count = end.count as usize;
    let mut entries: Vec<Entry> = Vec::with_capacity(count);
    // (local offset, entry index, local header length, descriptor length)
    let mut order = Vec::with_capacity(count);
    // Path hash to entry index; distinct paths with equal hashes go to `collided`.
    let hasher = RandomState::new();
    let mut names: HashMap<u64, usize> = HashMap::with_capacity(count);
    let mut collided: Vec<(u64, usize)> = Vec::new();
    // The paths of all entries, one after another; `Entry::name` points into it.
    let mut arena = String::new();
    // Per entry: the entry, its item and uri, and the segments and bookkeeping.
    let mut memory = end.count * (size_of::<Entry>() + size_of::<crate::Item>() + 96) as u64;
    let mut at = end.start;
    let mut local_io = io.fork();
    for ordinal in 0..end.count {
        if ordinal % 64 == 0 {
            io.yield_now().await;
        }
        if memory > MAX_SEGMENT_SIZE {
            return Err(Error::LimitExceeded {
                what: "ZIP directory metadata",
                limit: MAX_SEGMENT_SIZE,
            });
        }
        checked_end(at, 46, end.start + end.size)?;
        let mut fixed = [0; 46];
        io.read_at(at, &mut fixed).await?;
        if u32_at(&fixed, 0) != CENTRAL {
            return Err(invalid("invalid or encrypted central directory"));
        }
        if u16_at(&fixed, 34) != 0 {
            return Err(Error::UnsupportedFeature("multi-disk ZIP entry"));
        }
        let names_len = u16_at(&fixed, 28) as usize;
        let extras = u16_at(&fixed, 30) as usize;
        let len = 46 + names_len + extras + u16_at(&fixed, 32) as usize;
        checked_end(at, len as u64, end.start + end.size)?;
        let central = &io.fetch(at, len).await?[..len];
        let name = &central[46..46 + names_len];
        let cx = parse_extras(
            &central[46 + names_len..46 + names_len + extras],
            u32_at(&fixed, 24),
            u32_at(&fixed, 20),
            Some(u32_at(&fixed, 42)),
        )?;
        let (local, slot) = cx.offset.ok_or_else(|| invalid("missing local offset"))?;
        checked_end(local, 30, end.start)?;
        let mut h = [0; 30];
        local_io.read_at(local, &mut h).await?;
        let local_names = u16_at(&h, 26) as usize;
        let header = 30 + local_names + u16_at(&h, 28) as usize;
        checked_end(local, header as u64, end.start)?;
        let local_bytes = local_io.fetch(local, header).await?;
        let lx = parse_extras(
            &local_bytes[30 + local_names..header],
            u32_at(&h, 22),
            u32_at(&h, 18),
            None,
        )?;
        let flags = u16_at(&fixed, 8);
        let method = u16_at(&fixed, 10);
        if u32_at(&h, 0) != LOCAL {
            return Err(invalid("missing local file header"));
        }
        // Flag bits that change how member data is located or decoded.
        let mask = if method == 6 { 0x080f } else { 0x0809 };
        let descriptor_flag = flags & 8 != 0;
        let matches =
            |local: u64, central: u64| local == central || (descriptor_flag && local == 0);
        if (u16_at(&h, 6) ^ flags) & mask != 0
            || u16_at(&h, 8) != method
            || !matches(u32_at(&h, 14) as u64, u32_at(&fixed, 16) as u64)
            || !matches(lx.compressed, cx.compressed)
            || !matches(lx.uncompressed, cx.uncompressed)
        {
            return Err(invalid("local and central headers disagree"));
        }
        if &local_bytes[30..30 + local_names] != name
            || lx.unicode_path != cx.unicode_path
            || cx.unicode_path.is_some_and(|u| u.get(5..) != Some(name))
            || !name.is_ascii() && flags & 0x800 == 0
        {
            return Err(Error::UnsupportedFeature(
                "ZIP path encoding or Unicode override",
            ));
        }
        let path = std::str::from_utf8(name).map_err(|_| invalid("entry path is not UTF-8"))?;
        check_path(path)?;
        memory += 2 * path.len() as u64;
        if memory > MAX_SEGMENT_SIZE {
            return Err(Error::LimitExceeded {
                what: "ZIP directory metadata",
                limit: MAX_SEGMENT_SIZE,
            });
        }
        let hash = hasher.hash_one(path);
        let same = |i: usize| entries[i].path_in(&arena) == path;
        match names.get(&hash) {
            None => {
                names.insert(hash, entries.len());
            }
            Some(&i) => {
                if same(i) || collided.iter().any(|&(h, i)| h == hash && same(i)) {
                    return Err(invalid("duplicate entry path"));
                }
                collided.push((hash, entries.len()));
            }
        }
        if flags & 0x2000 != 0 {
            return Err(Error::UnsupportedFeature("ZIP masked local headers"));
        }
        let (compressed, uncompressed) = (cx.compressed, cx.uncompressed);
        if method == 0 && flags & 1 == 0 && compressed != uncompressed {
            return Err(invalid("stored member sizes disagree"));
        }
        if path == MANIFEST_PATH && (flags != 0 || method != 0 || compressed != uncompressed) {
            return Err(invalid("manifest must be stored with flags zero"));
        }
        let content_end = checked_end(local + header as u64, compressed, end.start)?;
        let is_dir = path.ends_with('/');
        let (name_at, name_len) = intern(&mut arena, path)?;
        let mut e = Entry {
            name: name_at,
            name_len,
            local: ByteRange::new(local, 0)?,
            central: ByteRange::new(at, len as u64)?,
            local_id: SegmentId::from_index(0)?,
            central_id: SegmentId::from_index(0)?,
            offset_field: slot.map_or(42, |p| (46 + names_len + p) as u32),
            offset64: slot.is_some(),
            compressed,
            uncompressed,
            crc: u32_at(&fixed, 16),
            flags,
            method,
            large_sizes: u32_at(&fixed, 20) == u32::MAX || u32_at(&fixed, 24) == u32::MAX,
        };
        let descriptor = descriptor(&mut local_io, content_end, end.start, &e, is_dir, &h).await?;
        e.local = ByteRange::new(local, header as u64 + compressed + descriptor as u64)?;
        order.push((local, entries.len(), header as u32, descriptor));
        entries.push(e);
        at += len as u64;
    }
    if at != end.start + end.size {
        return Err(Error::UnsupportedFeature(
            "extra ZIP central-directory records",
        ));
    }
    // Equal offsets are rejected below as overlapping local entries.
    order.sort_unstable_by_key(|&(local, ..)| local);
    let mut b = StructureBuilder::new(handler, "application/zip", io.len());
    // One local and one central segment per entry, an item for most of them, and a
    // few for the end records and gaps.
    b.reserve(2 * entries.len() + 4, entries.len());
    for (ordinal, (local, index, header, descriptor)) in order.into_iter().enumerate() {
        if ordinal % 64 == 0 {
            io.yield_now().await;
        }
        let e = &mut entries[index];
        let path = e.path_in(&arena);
        if local < b.cursor() {
            return Err(invalid("overlapping local entries"));
        }
        if local > b.cursor() {
            b.push_span(SegmentKind::Other, Name::None, 0, local - b.cursor(), 0)?;
        }
        e.local_id = if path == MANIFEST_PATH {
            b.push_item(
                SegmentKind::Metadata,
                Name::Id(LOCAL as u64),
                header,
                e.compressed,
                descriptor,
                ItemInfo::c2pa(),
            )?
        } else if path.ends_with('/') {
            b.push_span(
                SegmentKind::MediaData,
                Name::Id(LOCAL as u64),
                header,
                e.compressed,
                descriptor,
            )?
        } else {
            b.push_item(
                SegmentKind::MediaData,
                Name::Id(LOCAL as u64),
                header,
                e.compressed,
                descriptor,
                member_info(e, path),
            )?
        };
    }
    if b.cursor() < end.start {
        b.push_span(SegmentKind::Other, Name::None, 0, end.start - b.cursor(), 0)?;
    }
    for (index, e) in entries.iter_mut().enumerate() {
        if index % 64 == 0 {
            io.yield_now().await;
        }
        e.central_id = b.push_span(
            SegmentKind::Other,
            Name::Id(CENTRAL as u64),
            46,
            e.central.len() - 46,
            0,
        )?;
    }
    let (end64, locator) = if let Some(at) = end.end64 {
        let id = b.push_span(
            SegmentKind::Other,
            Name::Id(END64 as u64),
            56,
            end.at - 20 - at - 56,
            0,
        )?;
        let locator = b.push_span(SegmentKind::Other, Name::Id(LOCATOR as u64), 20, 0, 0)?;
        (Some(id), Some(locator))
    } else {
        (None, None)
    };
    let id = b.push_span(
        SegmentKind::Other,
        Name::Id(END as u64),
        22,
        io.len() - end.at - 22,
        0,
    )?;
    b.attach(Arc::new(Directory {
        entries,
        names: arena,
        start: end.start,
        end64,
        locator,
        end: id,
    }));
    b.finish()
}

async fn descriptor(
    io: &mut Io,
    at: u64,
    bound: u64,
    e: &Entry,
    dir: bool,
    h: &[u8],
) -> Result<u16> {
    if e.flags & 8 == 0 {
        return Ok(0);
    }
    let zip64 = e.large_sizes
        || u32_at(h, 18) == u32::MAX
        || u32_at(h, 22) == u32::MAX
        || e.compressed >= u32::MAX as u64
        || e.uncompressed >= u32::MAX as u64;
    let base = if zip64 { 20 } else { 12 };
    // Some writers omit descriptors for empty directory entries.
    let needed = (bound - at).min(base + 4) as usize;
    let bytes = &io.fetch(at, needed).await?[..needed];
    if dir
        && e.compressed == 0
        && e.uncompressed == 0
        && (bytes.len() < base as usize || u32_at(bytes, 0) == LOCAL || u32_at(bytes, 0) == CENTRAL)
    {
        return Ok(0);
    }
    let matches = |skip: usize| {
        bytes.len() >= skip + base as usize
            && u32_at(bytes, skip) == e.crc
            && if zip64 {
                u64_at(bytes, skip + 4) == e.compressed
                    && u64_at(bytes, skip + 12) == e.uncompressed
            } else {
                u32_at(bytes, skip + 4) as u64 == e.compressed
                    && u32_at(bytes, skip + 8) as u64 == e.uncompressed
            }
    };
    if matches(0) {
        return Ok(base as u16);
    }
    if bytes.len() >= 4 && u32_at(bytes, 0) == DESCRIPTOR && matches(4) {
        return Ok((base + 4) as u16);
    }
    Err(invalid("data descriptor disagrees with central header"))
}
