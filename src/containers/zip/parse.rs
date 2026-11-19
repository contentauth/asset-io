// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read, Seek, SeekFrom},
    mem::size_of,
    sync::Arc,
};

use ::zip::{
    read::{ArchiveOffset, Config, HasZipMetadata},
    unstable::read::ZipIterable,
};

use super::{
    invalid, u16_at, u32_at, u64_at, zip_error, Directory, Entry, CENTRAL, DESCRIPTOR, END, END64,
    LOCAL, LOCATOR, MANIFEST_PATH,
};
use crate::{
    container_api::{
        ContainerHandler, Io, ItemInfo, StructureBuilder, MAX_SEGMENTS, MAX_SEGMENT_SIZE,
    },
    ByteRange, Error, Name, Result, SegmentId, SegmentKind, Structure,
};

// Only these prefetched windows are visible to the synchronous ZIP library.
// Missing bytes are an error, never a request to block or replay the parser.
#[derive(Clone)]
struct Windows {
    len: u64,
    pos: u64,
    ranges: Vec<(u64, Arc<Vec<u8>>)>,
}

impl Read for Windows {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos == self.len {
            return Ok(0);
        }
        let (at, bytes) = self
            .ranges
            .iter()
            .rev()
            .find(|(at, bytes)| self.pos >= *at && self.pos - *at < bytes.len() as u64)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "ZIP read outside prefetched metadata",
                )
            })?;
        let from = (self.pos - at) as usize;
        let n = buf.len().min(bytes.len() - from);
        buf[..n].copy_from_slice(&bytes[from..from + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Windows {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let pos = match from {
            SeekFrom::Start(n) => i128::from(n),
            SeekFrom::End(n) => i128::from(self.len) + i128::from(n),
            SeekFrom::Current(n) => i128::from(self.pos) + i128::from(n),
        };
        self.pos = u64::try_from(pos)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "ZIP seek overflow"))?;
        Ok(self.pos)
    }
}

struct End {
    at: u64,
    start: u64,
    size: u64,
    count: u64,
    end64: Option<u64>,
    windows: Windows,
}

pub(super) fn checked_end(at: u64, len: u64, bound: u64) -> Result<u64> {
    at.checked_add(len)
        .filter(|&end| end <= bound)
        .ok_or_else(|| invalid("record extends beyond its containing region"))
}

// Locate and bound the metadata needed to initialize ZipIterable. The crate
// independently parses these records with a known archive offset (no recovery
// scans through member data or unbounded ZIP64 extensible sectors).
async fn end_record(io: &mut Io) -> Result<End> {
    if io.len() < 22 {
        return Err(invalid("missing end of central directory"));
    }
    let tail_len = io.len().min(22 + u16::MAX as u64) as usize;
    let tail_at = io.len() - tail_len as u64;
    let tail: Arc<Vec<u8>> = io.read_vec(tail_at, tail_len).await?.into();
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
        windows: Windows {
            len: io.len(),
            pos: 0,
            ranges: vec![(tail_at, tail)],
        },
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
        end.windows
            .ranges
            .push((at, io.read_vec(at, length as usize + 20).await?.into()));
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
    if end.count != 0 {
        end.windows
            .ranges
            .push((end.start, io.read_vec(end.start, 4).await?.into()));
    }
    Ok(end)
}

// Locate only the offset slot needed by write plans. Values, encodings and
// local/central consistency are parsed and validated by zip, not by this helper.
fn offset_slot(extra: &[u8], fixed: &[u8]) -> Result<Option<usize>> {
    let mut at = 0;
    let mut zip64 = None;
    while at < extra.len() {
        if extra.len() - at < 4 {
            return Err(invalid("truncated extra field"));
        }
        let len = u16_at(extra, at + 2) as usize;
        let end = at + 4 + len;
        if end > extra.len() {
            return Err(invalid("truncated extra-field payload"));
        }
        if u16_at(extra, at) == 1 {
            if zip64.is_some() {
                return Err(invalid("duplicate ZIP64 extra field"));
            }
            zip64 = Some((at + 4, end));
        }
        at = end;
    }
    if u32_at(fixed, 42) != u32::MAX {
        return Ok(None);
    }
    let (at, end) = zip64.ok_or_else(|| invalid("missing ZIP64 offset"))?;
    let sizes =
        usize::from(u32_at(fixed, 24) == u32::MAX) + usize::from(u32_at(fixed, 20) == u32::MAX);
    let at = at + sizes * 8;
    if at + 8 > end {
        return Err(invalid("missing ZIP64 offset"));
    }
    Ok(Some(at))
}

pub(super) async fn parse(handler: Arc<dyn ContainerHandler>, mut io: Io) -> Result<Structure> {
    let end = end_record(&mut io).await?;
    let config = Config {
        archive_offset: ArchiveOffset::Known(0),
    };
    let mut validator = ZipIterable::try_new(end.windows.clone(), config)
        .map_err(zip_error)?
        .enforce_header_consistency(true);
    if validator.len() as u64 != end.count {
        return Err(invalid("inconsistent archive entry count"));
    }
    let validator = validator.files().map_err(zip_error)?;
    let mut entries = Vec::new();
    let mut names = BTreeSet::new();
    let mut order = BTreeMap::new();
    let mut memory = end.count * (size_of::<Entry>() + 96) as u64;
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
        let central = Arc::new(io.fetch(at, len).await?[..len].to_vec());
        let extra = &central[46 + names_len..46 + names_len + extras];
        let slot = offset_slot(extra, &fixed)?;
        let local = slot.map_or_else(|| u32_at(&fixed, 42) as u64, |p| u64_at(extra, p));
        checked_end(local, 30, end.start)?;
        let mut h = [0; 30];
        local_io.read_at(local, &mut h).await?;
        let header = 30 + u16_at(&h, 26) as usize + u16_at(&h, 28) as usize;
        checked_end(local, header as u64, end.start)?;
        let local_bytes = Arc::new(local_io.fetch(local, header).await?[..header].to_vec());
        validator.reader_mut().ranges = vec![(at, central.clone()), (local, local_bytes.clone())];
        let entry = validator
            .next()
            .ok_or_else(|| invalid("missing validated entry"))?
            .map_err(zip_error)?;
        let path = entry.name().map_err(zip_error)?.into_owned();
        let flags = u16_at(&fixed, 8);
        if entry.header_start() != local
            || path.as_bytes() != &central[46..46 + names_len]
            || path.as_bytes() != &local_bytes[30..30 + u16_at(&h, 26) as usize]
            || !path.is_ascii() && flags & 0x800 == 0
        {
            return Err(Error::UnsupportedFeature(
                "ZIP path encoding or Unicode override",
            ));
        }
        if path.is_empty()
            || path.starts_with('/')
            || path.contains(['\\', '\0', ':'])
            || path
                .trim_end_matches('/')
                .split('/')
                .any(|p| p.is_empty() || p == "." || p == "..")
        {
            return Err(invalid("unsafe or ambiguous entry path"));
        }
        memory += 2 * path.len() as u64;
        if memory > MAX_SEGMENT_SIZE {
            return Err(Error::LimitExceeded {
                what: "ZIP directory metadata",
                limit: MAX_SEGMENT_SIZE,
            });
        }
        if !names.insert(path.clone()) {
            return Err(invalid("duplicate entry path"));
        }
        let data = entry.get_metadata();
        if flags & 0x2000 != 0 {
            return Err(Error::UnsupportedFeature("ZIP masked local headers"));
        }
        let compressed = data.compressed_size;
        let uncompressed = data.uncompressed_size;
        let method = u16_at(&fixed, 10);
        if method == 0 && flags & 1 == 0 && compressed != uncompressed {
            return Err(invalid("stored member sizes disagree"));
        }
        if path == MANIFEST_PATH && (flags != 0 || method != 0 || compressed != uncompressed) {
            return Err(invalid("manifest must be stored with flags zero"));
        }
        let content_end = checked_end(local + header as u64, compressed, end.start)?;
        let mut e = Entry {
            path,
            local: ByteRange::new(local, 0)?,
            central: ByteRange::new(at, len as u64)?,
            local_id: SegmentId::from_index(0)?,
            central_id: SegmentId::from_index(0)?,
            offset_field: slot.map_or(42, |p| (46 + names_len + p) as u32),
            offset64: slot.is_some(),
            compressed,
            uncompressed,
            crc: data.crc32,
            flags,
            large_sizes: u32_at(&fixed, 20) == u32::MAX || u32_at(&fixed, 24) == u32::MAX,
        };
        let descriptor = descriptor(&mut local_io, content_end, end.start, &e, &h).await?;
        e.local = ByteRange::new(local, header as u64 + compressed + descriptor as u64)?;
        if order
            .insert(local, (entries.len(), header as u32, descriptor))
            .is_some()
        {
            return Err(invalid("overlapping local entries"));
        }
        entries.push(e);
        at += len as u64;
    }
    if at != end.start + end.size {
        return Err(Error::UnsupportedFeature(
            "extra ZIP central-directory records",
        ));
    }
    let mut b = StructureBuilder::new(handler, "application/zip", io.len());
    for (ordinal, (local, (index, header, descriptor))) in order.into_iter().enumerate() {
        if ordinal % 64 == 0 {
            io.yield_now().await;
        }
        let e = &mut entries[index];
        if local < b.cursor() {
            return Err(invalid("overlapping local entries"));
        }
        if local > b.cursor() {
            b.push_span(SegmentKind::Other, Name::None, 0, local - b.cursor(), 0)?;
        }
        e.local_id = if e.path == MANIFEST_PATH {
            b.push_item(
                SegmentKind::Metadata,
                Name::Id(LOCAL as u64),
                header,
                e.compressed,
                descriptor,
                ItemInfo::c2pa(),
            )?
        } else {
            b.push_span(
                SegmentKind::MediaData,
                Name::Id(LOCAL as u64),
                header,
                e.compressed,
                descriptor,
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
        start: end.start,
        end64,
        locator,
        end: id,
    }));
    b.finish()
}

async fn descriptor(io: &mut Io, at: u64, bound: u64, e: &Entry, h: &[u8]) -> Result<u16> {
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
    if e.path.ends_with('/')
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
