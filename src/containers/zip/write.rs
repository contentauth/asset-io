// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

use std::sync::Arc;

use super::{
    directory, invalid, u16_at, u32_at, Directory, Entry, CENTRAL, END, END64, LOCAL, LOCATOR,
    MANIFEST_PATH,
};
use crate::{
    container_api::{
        attachment, Io, ItemInfo, MetadataUpdate, PlanBuilder, WritePlan, MAX_SEGMENT_SIZE,
    },
    ByteRange, Error, ItemKind, Name, Result, Role, SegmentId, SegmentKind, Structure, Updates,
};

async fn manifest<'a>(
    b: &mut PlanBuilder<'_, 'a>,
    io: &Io,
    data: &'a [u8],
) -> Result<(Entry, Vec<u8>)> {
    let start = b.len();
    let mut crc = crc32fast::Hasher::new();
    for chunk in data.chunks(64 * 1024) {
        crc.update(chunk);
        io.yield_now().await;
    }
    let crc = crc.finalize();
    // MAX_SEGMENT_SIZE keeps the stored manifest below the ZIP64 size threshold.
    let size = u32::try_from(data.len()).map_err(|_| invalid("manifest size overflow"))?;
    let offset64 = start >= u32::MAX as u64;
    let name = MANIFEST_PATH.as_bytes();
    // Shared fields from version-needed through name length; DOS date 1980-01-01.
    let fields = |version: u16| {
        let mut h = Vec::with_capacity(46 + name.len() + 12);
        h.extend_from_slice(&version.to_le_bytes());
        h.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0x21, 0]);
        h.extend_from_slice(&crc.to_le_bytes());
        h.extend_from_slice(&size.to_le_bytes());
        h.extend_from_slice(&size.to_le_bytes());
        h.extend_from_slice(&(name.len() as u16).to_le_bytes());
        h
    };
    let mut head = LOCAL.to_le_bytes().to_vec();
    head.extend(fields(20));
    head.extend_from_slice(&[0, 0]);
    head.extend_from_slice(name);
    let mut central = CENTRAL.to_le_bytes().to_vec();
    let version: u16 = if offset64 { 45 } else { 20 };
    central.extend_from_slice(&version.to_le_bytes());
    central.extend(fields(version));
    central.extend_from_slice(&(if offset64 { 12u16 } else { 0 }).to_le_bytes());
    central.extend_from_slice(&[0; 10]);
    central.extend_from_slice(&(if offset64 { u32::MAX } else { start as u32 }).to_le_bytes());
    central.extend_from_slice(name);
    if offset64 {
        central.extend_from_slice(&[1, 0, 8, 0]);
        central.extend_from_slice(&start.to_le_bytes());
    }
    let id = b.put_segment(
        SegmentKind::Metadata,
        Name::Id(LOCAL as u64),
        head,
        data,
        &[][..],
    )?;
    b.item(ItemInfo::c2pa(), &[id])?;
    Ok((
        Entry {
            path: MANIFEST_PATH.to_owned(),
            local: ByteRange::new(start, b.len() - start)?,
            central: ByteRange::new(0, 0)?,
            local_id: id,
            central_id: SegmentId::from_index(0)?,
            offset_field: if offset64 {
                (46 + MANIFEST_PATH.len() + 4) as u32
            } else {
                42
            },
            offset64,
            compressed: data.len() as u64,
            uncompressed: data.len() as u64,
            crc,
            flags: 0,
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
    let old = d.entries.iter().find(|e| e.path == MANIFEST_PATH);
    let mut b = PlanBuilder::new(src);
    if matches!(updates.c2pa(), MetadataUpdate::Keep)
        || old.is_none() && matches!(updates.c2pa(), MetadataUpdate::Remove)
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
    let data = match updates.c2pa() {
        MetadataUpdate::Set(data) => Some(data.as_slice()),
        _ => None,
    };
    if data.is_some_and(|data| data.len() as u64 > MAX_SEGMENT_SIZE) {
        return Err(Error::LimitExceeded {
            what: "ZIP manifest size",
            limit: MAX_SEGMENT_SIZE,
        });
    }
    let mut entries = Vec::new();
    // Source local offsets, and the entry index of each source segment.
    let mut old_locals = Vec::new();
    let mut order = vec![usize::MAX; src.segments().len()];
    for (i, e) in d.entries.iter().enumerate() {
        if i % 64 == 0 {
            io.yield_now().await;
        }
        if data.is_some() || e.path != MANIFEST_PATH {
            order[e.local_id.index()] = entries.len();
            old_locals.push(e.local.offset());
            entries.push(e.clone());
        }
    }
    let mut new_central = None;
    for (i, segment) in src.segments().iter().enumerate() {
        if segment.range().offset() >= d.start {
            break;
        }
        if i % 64 == 0 {
            io.yield_now().await;
        }
        let sid = SegmentId::from_index(i)?;
        let index = order[i];
        if index != usize::MAX {
            let e = &mut entries[index];
            if e.path == MANIFEST_PATH {
                if let Some(data) = data {
                    let (entry, central) = manifest(&mut b, &io, data).await?;
                    *e = entry;
                    new_central = Some(central);
                }
            } else {
                let start = b.len();
                e.local_id = b.copy_segment(sid)?;
                e.local = ByteRange::new(start, segment.range().len())?;
            }
        } else if old.is_none_or(|e| e.local_id != sid) {
            b.copy_segment(sid)?;
        }
    }
    if old.is_none() {
        if let Some(data) = data {
            let (entry, central) = manifest(&mut b, &io, data).await?;
            entries.push(entry);
            new_central = Some(central);
        }
    }
    let start = b.len();
    for (i, e) in entries.iter_mut().enumerate() {
        if i % 64 == 0 {
            io.yield_now().await;
        }
        if e.path == MANIFEST_PATH {
            let central = new_central
                .take()
                .ok_or_else(|| invalid("missing manifest central header"))?;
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
