// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

use std::{collections::HashMap, sync::Arc};

use super::{
    check_path, directory, intern, invalid, u16_at, u32_at, Directory, Entry, CENTRAL, END, END64,
    LOCAL, LOCATOR, MANIFEST_PATH,
};
use crate::{
    container_api::{
        attachment, Io, ItemInfo, ItemUpdate, MetadataUpdate, PlanBuilder, WritePlan,
        MAX_SEGMENT_SIZE,
    },
    ByteRange, Encoding, Error, ItemKind, Name, Result, Role, SegmentId, SegmentKind, Structure,
    Updates,
};

/// What the plan does with one entry of the source.
#[derive(Clone, Copy)]
enum Act<'a> {
    /// Keep the entry's bytes.
    Copy,
    /// Write the manifest, replacing or adding the entry.
    Manifest(&'a [u8]),
    /// Write a stored member with this content, replacing or adding the entry.
    Member(&'a [u8]),
}

/// Segment-order marker for a source segment that is not an entry.
const NOT_AN_ENTRY: usize = usize::MAX;
/// Segment-order marker for the local record of an entry the write drops.
const DROPPED: usize = usize::MAX - 1;

/// A new stored, unencrypted local record holding `data`, written at the end of the
/// output so far. Returns the entry and its central-directory header, which is
/// written once the directory is.
async fn stored<'a>(
    b: &mut PlanBuilder<'_, 'a>,
    io: &Io,
    name: (u32, u16),
    path: &str,
    data: &'a [u8],
    manifest: bool,
) -> Result<(Entry, Vec<u8>)> {
    let start = b.len();
    let mut crc = crc32fast::Hasher::new();
    for chunk in data.chunks(64 * 1024) {
        crc.update(chunk);
        io.yield_now().await;
    }
    let crc = crc.finalize();
    // MAX_SEGMENT_SIZE keeps the stored content below the ZIP64 size threshold.
    let size = u32::try_from(data.len()).map_err(|_| invalid("entry size overflow"))?;
    let offset64 = start >= u32::MAX as u64;
    let bytes = path.as_bytes();
    // Bit 11: the path is UTF-8, which a non-ASCII path needs.
    let flags: u16 = if path.is_ascii() { 0 } else { 0x800 };
    // Shared fields from version-needed through name length; DOS date 1980-01-01.
    let fields = |version: u16| {
        let mut h = Vec::with_capacity(46 + bytes.len() + 12);
        h.extend_from_slice(&version.to_le_bytes());
        h.extend_from_slice(&flags.to_le_bytes());
        h.extend_from_slice(&[0, 0, 0, 0, 0x21, 0]);
        h.extend_from_slice(&crc.to_le_bytes());
        h.extend_from_slice(&size.to_le_bytes());
        h.extend_from_slice(&size.to_le_bytes());
        h.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
        h
    };
    let mut head = LOCAL.to_le_bytes().to_vec();
    head.extend(fields(20));
    head.extend_from_slice(&[0, 0]);
    head.extend_from_slice(bytes);
    let mut central = CENTRAL.to_le_bytes().to_vec();
    let version: u16 = if offset64 { 45 } else { 20 };
    central.extend_from_slice(&version.to_le_bytes());
    central.extend(fields(version));
    central.extend_from_slice(&(if offset64 { 12u16 } else { 0 }).to_le_bytes());
    central.extend_from_slice(&[0; 10]);
    central.extend_from_slice(&(if offset64 { u32::MAX } else { start as u32 }).to_le_bytes());
    central.extend_from_slice(bytes);
    if offset64 {
        central.extend_from_slice(&[1, 0, 8, 0]);
        central.extend_from_slice(&start.to_le_bytes());
    }
    let kind = if manifest {
        SegmentKind::Metadata
    } else {
        SegmentKind::MediaData
    };
    let id = b.put_segment(kind, Name::Id(LOCAL as u64), head, data, &[][..])?;
    let info = if manifest {
        ItemInfo::c2pa()
    } else {
        ItemInfo::new(ItemKind::EmbeddedAsset, Encoding::Asset).uri(path.to_owned())
    };
    b.item(info, &[id])?;
    Ok((
        Entry {
            name: name.0,
            name_len: name.1,
            local: ByteRange::new(start, b.len() - start)?,
            central: ByteRange::new(0, 0)?,
            local_id: id,
            central_id: SegmentId::from_index(0)?,
            offset_field: if offset64 {
                (46 + bytes.len() + 4) as u32
            } else {
                42
            },
            offset64,
            compressed: data.len() as u64,
            uncompressed: data.len() as u64,
            crc,
            flags,
            method: 0,
            large_sizes: false,
        },
        central,
    ))
}

pub(super) async fn plan<'a>(
    src: &Structure,
    mut io: Io,
    updates: &'a Updates,
) -> Result<WritePlan<'a>> {
    if matches!(updates.xmp(), MetadataUpdate::Set(_)) {
        return Err(Error::UnsupportedItem(ItemKind::Xmp));
    }
    let d = directory(src)?;
    // Member changes, in the order they were made. Other kinds are left for the
    // placement check to reject.
    let mut edits: Vec<(&'a str, &'a ItemUpdate)> = Vec::new();
    for (kind, uri, update) in updates.item_updates() {
        if kind != ItemKind::EmbeddedAsset {
            continue;
        }
        check_path(uri)?;
        if uri.ends_with('/') || uri == MANIFEST_PATH {
            return Err(Error::UnsupportedFeature(
                "only files other than the manifest may be replaced in a ZIP",
            ));
        }
        if let ItemUpdate::Replace(data) = update {
            if data.len() as u64 > MAX_SEGMENT_SIZE {
                return Err(Error::LimitExceeded {
                    what: "ZIP entry size",
                    limit: MAX_SEGMENT_SIZE,
                });
            }
        }
        if uri.len() > u16::MAX as usize {
            return Err(invalid("entry path too long"));
        }
        edits.push((uri, update));
    }
    let edit_of: HashMap<&str, usize> = edits
        .iter()
        .enumerate()
        .map(|(i, &(uri, _))| (uri, i))
        .collect();
    let old = d.entries.iter().find(|e| d.is_manifest(e));
    let mut b = PlanBuilder::new(src);
    if edits.is_empty()
        && (matches!(updates.c2pa(), MetadataUpdate::Keep)
            || old.is_none() && matches!(updates.c2pa(), MetadataUpdate::Remove))
    {
        for i in 0..src.segments().len() {
            if i % 64 == 0 {
                io.yield_now().await;
            }
            b.copy_segment(SegmentId::from_index(i)?)?;
        }
        b.carry_items(|_| true);
        b.attach(
            attachment::<Arc<Directory>>(src)
                .ok_or(Error::NotFound {
                    what: "ZIP directory",
                })?
                .clone(),
        );
        return b.finish();
    }
    let manifest = match updates.c2pa() {
        MetadataUpdate::Set(data) => Some(data.as_slice()),
        _ => None,
    };
    if manifest.is_some_and(|data| data.len() as u64 > MAX_SEGMENT_SIZE) {
        return Err(Error::LimitExceeded {
            what: "ZIP manifest size",
            limit: MAX_SEGMENT_SIZE,
        });
    }
    let mut names = d.names.clone();
    let mut entries = Vec::with_capacity(d.entries.len() + 1);
    let mut acts = Vec::with_capacity(d.entries.len() + 1);
    // Source local offsets (`u64::MAX` for a new entry), the new central header of an
    // entry the write makes, and the entry index of each source segment.
    let mut old_locals = Vec::with_capacity(d.entries.len() + 1);
    let mut centrals: Vec<Option<Vec<u8>>> = Vec::with_capacity(d.entries.len() + 1);
    let mut order = vec![NOT_AN_ENTRY; src.segments().len()];
    let mut used = vec![false; edits.len()];
    for (i, e) in d.entries.iter().enumerate() {
        if i % 64 == 0 {
            io.yield_now().await;
        }
        let path = d.path(e);
        let act = if path == MANIFEST_PATH {
            match updates.c2pa() {
                MetadataUpdate::Set(data) => Some(Act::Manifest(data)),
                MetadataUpdate::Remove => None,
                _ => Some(Act::Copy),
            }
        } else if let Some(&k) = edit_of.get(path) {
            used[k] = true;
            match edits[k].1 {
                ItemUpdate::Replace(data) => Some(Act::Member(data)),
                _ => None,
            }
        } else {
            Some(Act::Copy)
        };
        match act {
            Some(act) => {
                order[e.local_id.index()] = entries.len();
                old_locals.push(e.local.offset());
                centrals.push(None);
                acts.push(act);
                entries.push(e.clone());
            }
            None => order[e.local_id.index()] = DROPPED,
        }
    }
    for (i, segment) in src.segments().iter().enumerate() {
        if segment.range().offset() >= d.start {
            break;
        }
        if i % 64 == 0 {
            io.yield_now().await;
        }
        let sid = SegmentId::from_index(i)?;
        match order[i] {
            NOT_AN_ENTRY => {
                b.copy_segment(sid)?;
            }
            DROPPED => {}
            index => {
                let e = &mut entries[index];
                match acts[index] {
                    Act::Copy => {
                        let start = b.len();
                        e.local_id = b.copy_segment(sid)?;
                        e.local = ByteRange::new(start, segment.range().len())?;
                    }
                    Act::Manifest(data) => {
                        let (entry, central) =
                            stored(&mut b, &io, (e.name, e.name_len), MANIFEST_PATH, data, true)
                                .await?;
                        *e = entry;
                        centrals[index] = Some(central);
                    }
                    Act::Member(data) => {
                        let path = e.path_in(&names).to_owned();
                        let (entry, central) =
                            stored(&mut b, &io, (e.name, e.name_len), &path, data, false).await?;
                        *e = entry;
                        centrals[index] = Some(central);
                    }
                }
            }
        }
    }
    // Entries the source has no counterpart for: new members, then a new manifest.
    let mut added: Vec<(&str, &'a [u8], bool)> = edits
        .iter()
        .zip(&used)
        .filter(|(_, &used)| !used)
        .filter_map(|(&(uri, update), _)| match update {
            ItemUpdate::Replace(data) => Some((uri, data.as_slice(), false)),
            _ => None,
        })
        .collect();
    if let (None, Some(data)) = (old, manifest) {
        added.push((MANIFEST_PATH, data, true));
    }
    for (path, data, is_manifest) in added {
        let name = intern(&mut names, path)?;
        let (entry, central) = stored(&mut b, &io, name, path, data, is_manifest).await?;
        old_locals.push(u64::MAX);
        centrals.push(Some(central));
        entries.push(entry);
    }
    let start = b.len();
    for (i, e) in entries.iter_mut().enumerate() {
        if i % 64 == 0 {
            io.yield_now().await;
        }
        if let Some(central) = centrals[i].take() {
            let at = b.len();
            e.central_id = b.put_segment(
                SegmentKind::Other,
                Name::Id(CENTRAL as u64),
                central[..46].to_vec(),
                central[46..].to_vec(),
                &[][..],
            )?;
            e.central = ByteRange::new(at, b.len() - at)?;
        } else if old_locals[i] == e.local.offset() {
            let at = b.len();
            e.central_id = b.copy_segment(e.central_id)?;
            e.central = ByteRange::new(at, b.len() - at)?;
        } else {
            copy_central(&mut b, &mut io, e).await?;
        }
    }
    b.carry_items(|_| true);
    let size = b.len() - start;
    let count = entries.len() as u64;
    let zip64 = d.end64.is_some()
        || start >= u32::MAX as u64
        || size >= u32::MAX as u64
        || count >= u16::MAX as u64;
    let (end64, locator) = if zip64 {
        let at = b.len();
        let mut h = match d.end64 {
            Some(id) => io.read_vec(src.segment(id)?.header().offset(), 56).await?,
            None => {
                let mut h = vec![0; 56];
                h[..4].copy_from_slice(&END64.to_le_bytes());
                h[4..12].copy_from_slice(&44u64.to_le_bytes());
                h[12..14].copy_from_slice(&45u16.to_le_bytes());
                h[14..16].copy_from_slice(&45u16.to_le_bytes());
                h
            }
        };
        h[24..32].copy_from_slice(&count.to_le_bytes());
        h[32..40].copy_from_slice(&count.to_le_bytes());
        h[40..48].copy_from_slice(&size.to_le_bytes());
        h[48..56].copy_from_slice(&start.to_le_bytes());
        let end64 = put_end(&mut b, d.end64, END64, h)?;
        let mut h = vec![0; 20];
        h[..4].copy_from_slice(&LOCATOR.to_le_bytes());
        h[8..16].copy_from_slice(&at.to_le_bytes());
        h[16..20].copy_from_slice(&1u32.to_le_bytes());
        (Some(end64), Some(put_end(&mut b, d.locator, LOCATOR, h)?))
    } else {
        (None, None)
    };
    let mut h = io
        .read_vec(src.segment(d.end)?.header().offset(), 22)
        .await?;
    let count16 = if zip64 { u16::MAX } else { count as u16 };
    h[8..10].copy_from_slice(&count16.to_le_bytes());
    h[10..12].copy_from_slice(&count16.to_le_bytes());
    h[12..16].copy_from_slice(&(if zip64 { u32::MAX } else { size as u32 }).to_le_bytes());
    h[16..20].copy_from_slice(&(if zip64 { u32::MAX } else { start as u32 }).to_le_bytes());
    let end = put_end(&mut b, Some(d.end), END, h)?;
    b.attach(Arc::new(Directory {
        entries,
        names,
        start,
        end64,
        locator,
        end,
    }));
    b.finish()
}

async fn copy_central(b: &mut PlanBuilder<'_, '_>, io: &mut Io, e: &mut Entry) -> Result<()> {
    let old = e.central;
    let start = b.len();
    if !e.offset64 && e.local.offset() >= u32::MAX as u64 {
        promote_offset(b, io, e).await?;
    } else {
        let segment = b.source().segment(e.central_id)?;
        let header = segment.header();
        let payload = segment.payload();
        let id = b.shape_like(e.central_id)?;
        let at = old.offset() + e.offset_field as u64;
        let bytes = if e.offset64 {
            e.local.offset().to_le_bytes().to_vec()
        } else {
            (e.local.offset() as u32).to_le_bytes().to_vec()
        };
        for (role, range) in [(Role::Header, header), (Role::Payload, payload)] {
            if range.offset() <= at && at < range.end() {
                b.copy(
                    id,
                    role,
                    ByteRange::new(range.offset(), at - range.offset())?,
                );
                let end = at + bytes.len() as u64;
                b.put(id, role, bytes.clone());
                b.copy(id, role, ByteRange::new(end, range.end() - end)?);
            } else {
                b.copy(id, role, range);
            }
        }
        e.central_id = id;
    }
    e.central = ByteRange::new(start, b.len() - start)?;
    Ok(())
}

async fn promote_offset(b: &mut PlanBuilder<'_, '_>, io: &mut Io, e: &mut Entry) -> Result<()> {
    let mut h = io.read_vec(e.central.offset(), 46).await?;
    let names = u16_at(&h, 28) as usize;
    let extras = u16_at(&h, 30) as usize;
    let mut data = io.read_vec(e.central.offset() + 46, names + extras).await?;
    let mut at = names;
    let mut insertion = None;
    while at < data.len() {
        let len = u16_at(&data, at + 2) as usize;
        if u16_at(&data, at) == 1 {
            let sizes =
                usize::from(u32_at(&h, 24) == u32::MAX) + usize::from(u32_at(&h, 20) == u32::MAX);
            let pos = at + 4 + sizes * 8;
            let new_len = u16::try_from(len + 8)
                .map_err(|_| invalid("ZIP64 extra field too long to extend"))?;
            data[at + 2..at + 4].copy_from_slice(&new_len.to_le_bytes());
            insertion = Some(pos);
            break;
        }
        at += 4 + len;
    }
    let added = if insertion.is_some() { 8 } else { 12 };
    let new_extras = u16::try_from(extras + added)
        .map_err(|_| invalid("ZIP extra fields too long to extend"))?;
    let pos = match insertion {
        Some(pos) => pos,
        None => {
            data.extend_from_slice(&1u16.to_le_bytes());
            data.extend_from_slice(&8u16.to_le_bytes());
            data.len()
        }
    };
    data.splice(pos..pos, e.local.offset().to_le_bytes());
    let version = u16_at(&h, 6).max(45);
    h[6..8].copy_from_slice(&version.to_le_bytes());
    h[30..32].copy_from_slice(&new_extras.to_le_bytes());
    h[42..46].copy_from_slice(&u32::MAX.to_le_bytes());
    let id = b.shape(
        SegmentKind::Other,
        Name::Id(CENTRAL as u64),
        46,
        e.central.len() - 46 + added as u64,
        0,
    )?;
    b.put(id, Role::Header, h);
    b.put(id, Role::Payload, data);
    let comment = e.central.offset() + 46 + names as u64 + extras as u64;
    b.copy(
        id,
        Role::Payload,
        ByteRange::new(comment, e.central.end() - comment)?,
    );
    e.offset_field = (46 + pos) as u32;
    e.offset64 = true;
    e.central_id = id;
    Ok(())
}

fn put_end(
    b: &mut PlanBuilder<'_, '_>,
    old: Option<SegmentId>,
    signature: u32,
    header: Vec<u8>,
) -> Result<SegmentId> {
    match old {
        Some(old) => {
            let payload = b.source().segment(old)?.payload();
            let id = b.shape_like(old)?;
            b.put(id, Role::Header, header);
            b.copy(id, Role::Payload, payload);
            Ok(id)
        }
        None => b.put_segment(
            SegmentKind::Other,
            Name::Id(signature as u64),
            header,
            &[][..],
            &[][..],
        ),
    }
}
