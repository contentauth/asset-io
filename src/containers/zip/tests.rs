// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

use std::{
    borrow::Cow,
    io::{Cursor, Read, Seek, SeekFrom},
};

use sha2::{Digest, Sha256};

use super::*;
use crate::{
    container_api::{Crc32, Step},
    plan::validate,
    task::{Progress, Task},
    testing::{c2pa_store_of_len, rewrite, Conformance},
    NullSink,
};

fn drive<T>(mut task: Task<'_, T>, bytes: &[u8]) -> (T, usize, usize) {
    let mut yields = 0;
    let mut reads = 0;
    loop {
        match task.resume().unwrap() {
            Progress::Yield => yields += 1,
            Progress::Read(mut request) => {
                reads += 1;
                assert!(request.window_len() <= 46 + 3 * u16::MAX as usize);
                let at = request.offset() as usize;
                let end = at + request.window_len();
                request.buffer().extend_from_slice(&bytes[at..end]);
            }
            Progress::Done(value) => return (value, yields, reads),
        }
    }
}

struct Member<'a> {
    name: &'a str,
    content: &'a [u8],
    packed: Option<&'a [u8]>,
    flags: u16,
    descriptor: Option<bool>,
    zip64: bool,
}

impl<'a> Member<'a> {
    fn stored(name: &'a str, content: &'a [u8]) -> Self {
        Self {
            name,
            content,
            packed: None,
            flags: 0,
            descriptor: None,
            zip64: false,
        }
    }
}

fn archive(members: &[Member<'_>], end64: bool, reverse: bool, comment: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for member in members {
        let data = member.packed.unwrap_or(member.content);
        let flags = member.flags | if member.descriptor.is_some() { 8 } else { 0 };
        let method: u16 = if member.packed.is_some() { 8 } else { 0 };
        let mut crc = Crc32::new();
        crc.update(member.content);
        let crc = crc.finalize();
        let offset = out.len() as u64;
        let mut extra = Vec::new();
        if member.zip64 {
            extra.extend_from_slice(&1u16.to_le_bytes());
            extra.extend_from_slice(&16u16.to_le_bytes());
            extra.extend_from_slice(&(member.content.len() as u64).to_le_bytes());
            extra.extend_from_slice(&(data.len() as u64).to_le_bytes());
        }
        let mut h = vec![0; 30];
        h[..4].copy_from_slice(&LOCAL.to_le_bytes());
        h[4..6].copy_from_slice(&(if member.zip64 { 45u16 } else { 20 }).to_le_bytes());
        h[6..8].copy_from_slice(&flags.to_le_bytes());
        h[8..10].copy_from_slice(&method.to_le_bytes());
        if member.descriptor.is_none() {
            h[14..18].copy_from_slice(&crc.to_le_bytes());
        }
        let compressed = if member.zip64 {
            u32::MAX
        } else if flags & 8 == 0 {
            data.len() as u32
        } else {
            0
        };
        let uncompressed = if member.zip64 {
            u32::MAX
        } else if flags & 8 == 0 {
            member.content.len() as u32
        } else {
            0
        };
        h[18..22].copy_from_slice(&compressed.to_le_bytes());
        h[22..26].copy_from_slice(&uncompressed.to_le_bytes());
        h[26..28].copy_from_slice(&(member.name.len() as u16).to_le_bytes());
        h[28..30].copy_from_slice(&(extra.len() as u16).to_le_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(member.name.as_bytes());
        out.extend_from_slice(&extra);
        out.extend_from_slice(data);
        if let Some(signature) = member.descriptor {
            if signature {
                out.extend_from_slice(&DESCRIPTOR.to_le_bytes());
            }
            out.extend_from_slice(&crc.to_le_bytes());
            if member.zip64 {
                out.extend_from_slice(&(data.len() as u64).to_le_bytes());
                out.extend_from_slice(&(member.content.len() as u64).to_le_bytes());
            } else {
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(&(member.content.len() as u32).to_le_bytes());
            }
        }
        if member.zip64 {
            extra[2..4].copy_from_slice(&24u16.to_le_bytes());
            extra.extend_from_slice(&offset.to_le_bytes());
        }
        let mut h = vec![0; 46];
        h[..4].copy_from_slice(&CENTRAL.to_le_bytes());
        h[4..6].copy_from_slice(&45u16.to_le_bytes());
        h[6..8].copy_from_slice(&(if member.zip64 { 45u16 } else { 20 }).to_le_bytes());
        h[8..10].copy_from_slice(&flags.to_le_bytes());
        h[10..12].copy_from_slice(&method.to_le_bytes());
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        h[20..24].copy_from_slice(
            &(if member.zip64 {
                u32::MAX
            } else {
                data.len() as u32
            })
            .to_le_bytes(),
        );
        h[24..28].copy_from_slice(
            &(if member.zip64 {
                u32::MAX
            } else {
                member.content.len() as u32
            })
            .to_le_bytes(),
        );
        h[28..30].copy_from_slice(&(member.name.len() as u16).to_le_bytes());
        h[30..32].copy_from_slice(&(extra.len() as u16).to_le_bytes());
        h[32..34].copy_from_slice(&6u16.to_le_bytes());
        h[42..46].copy_from_slice(
            &(if member.zip64 {
                u32::MAX
            } else {
                offset as u32
            })
            .to_le_bytes(),
        );
        h.extend_from_slice(member.name.as_bytes());
        h.extend_from_slice(&extra);
        h.extend_from_slice(b"member");
        central.push(h);
    }
    let start = out.len() as u64;
    if reverse {
        central.reverse();
    }
    for h in central {
        out.extend_from_slice(&h);
    }
    let size = out.len() as u64 - start;
    if end64 {
        let offset = out.len() as u64;
        let mut h = vec![0; 56];
        h[..4].copy_from_slice(&END64.to_le_bytes());
        h[4..12].copy_from_slice(&44u64.to_le_bytes());
        h[12..14].copy_from_slice(&45u16.to_le_bytes());
        h[14..16].copy_from_slice(&45u16.to_le_bytes());
        h[24..32].copy_from_slice(&(members.len() as u64).to_le_bytes());
        h[32..40].copy_from_slice(&(members.len() as u64).to_le_bytes());
        h[40..48].copy_from_slice(&size.to_le_bytes());
        h[48..56].copy_from_slice(&start.to_le_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(&LOCATOR.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
    }
    let mut h = vec![0; 22];
    h[..4].copy_from_slice(&END.to_le_bytes());
    let count = if end64 {
        u16::MAX
    } else {
        members.len() as u16
    };
    h[8..10].copy_from_slice(&count.to_le_bytes());
    h[10..12].copy_from_slice(&count.to_le_bytes());
    h[12..16].copy_from_slice(&(if end64 { u32::MAX } else { size as u32 }).to_le_bytes());
    h[16..20].copy_from_slice(&(if end64 { u32::MAX } else { start as u32 }).to_le_bytes());
    h[20..22].copy_from_slice(&(comment.len() as u16).to_le_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(comment);
    out
}

fn parse(bytes: &[u8]) -> Structure {
    handler().parse(&mut Cursor::new(bytes)).unwrap()
}

fn slice(bytes: &[u8], range: ByteRange) -> &[u8] {
    &bytes[range.offset() as usize..range.end() as usize]
}

fn hash(bytes: &[u8], ranges: impl IntoIterator<Item = ByteRange>) -> Vec<u8> {
    let mut hash = Sha256::new();
    for range in ranges {
        hash.update(slice(bytes, range));
    }
    hash.finalize().to_vec()
}

fn checks() -> Conformance {
    Conformance::new(handler())
        .xmp(None)
        .c2pa(Some(c2pa_store_of_len(200)))
        .patch_exclusions(manifest_mutable_ranges)
}

#[test]
fn zip32_zip64_and_descriptors_conform() {
    checks().check("empty ZIP", &archive(&[], false, false, b""));
    checks().check("empty ZIP64", &archive(&[], true, false, b"comment"));
    for zip64 in [false, true] {
        for descriptor in [None, Some(false), Some(true)] {
            let mut member = Member::stored("hello.txt", b"hello");
            member.packed = Some(b"\xcb\x48\xcd\xc9\xc9\x07\x00");
            member.descriptor = descriptor;
            member.zip64 = zip64;
            let bytes = archive(
                &[
                    Member::stored("mimetype", b"application/epub+zip"),
                    member,
                    Member::stored("META-INF/", b""),
                ],
                zip64,
                true,
                b"archive comment PK\x05\x06",
            );
            checks().check(&format!("ZIP64={zip64}, descriptor={descriptor:?}"), &bytes);
        }
    }
}

#[test]
fn manifest_replacement_removal_and_two_pass_hashes() {
    let store = c2pa_store_of_len(200);
    let bytes = archive(
        &[
            Member::stored("first", b"first content"),
            Member::stored(MANIFEST_PATH, &store),
            Member::stored("after", b"second content"),
        ],
        true,
        true,
        b"comment",
    );
    checks().check("existing manifest", &bytes);
    let src = parse(&bytes);
    let (placeholder, structure) =
        rewrite(handler(), &bytes, &Updates::new().set_c2pa(vec![0; 400])).unwrap();
    let item = structure.c2pa_item().unwrap().unwrap();
    assert!(matches!(
        structure.c2pa_data_hash_exclusions(item),
        Err(Error::UnsupportedFeature(_))
    ));
    assert!(!structure.supports_named_boxes());
    let directory_ranges = central_directory_ranges(&structure).unwrap();
    let before = hash(&placeholder, directory_ranges.clone());
    let members: Vec<_> = entry_ranges(&structure)
        .unwrap()
        .map(|(name, range)| (name.to_owned(), slice(&placeholder, range).to_vec()))
        .collect();
    assert_eq!(members.len(), 2);
    for (name, range) in entry_ranges(&src).unwrap() {
        let (_, new) = members.iter().find(|(path, _)| path == name).unwrap();
        assert_eq!(new, slice(&bytes, range));
    }
    let signed = c2pa_store_of_len(400);
    let mut patched = Cursor::new(placeholder.clone());
    structure.patch_exact(&mut patched, item, &signed).unwrap();
    let patched = patched.into_inner();
    assert_eq!(before, hash(&patched, directory_ranges));
    assert_eq!(
        structure.c2pa_store(&mut Cursor::new(&patched)).unwrap(),
        Some(signed.clone())
    );
    assert_eq!(
        entry_ranges(&structure)
            .unwrap()
            .map(|(name, range)| (name.to_owned(), slice(&patched, range).to_vec()))
            .collect::<Vec<_>>(),
        members
    );
    let parsed = parse(&patched);
    let d = directory(&parsed).unwrap();
    let e = d.entries.iter().find(|e| d.is_manifest(e)).unwrap();
    let mut crc = Crc32::new();
    crc.update(&signed);
    assert_eq!(e.crc, crc.finalize());
    assert_eq!(u32_at(&patched, e.local.offset() as usize + 14), e.crc);
    let (removed, s) = rewrite(handler(), &patched, &Updates::new().remove_c2pa()).unwrap();
    assert!(s.c2pa_item().unwrap().is_none());
    assert_eq!(entry_ranges(&s).unwrap().count(), 2);
    for (name, range) in entry_ranges(&s).unwrap() {
        assert_eq!(
            slice(&removed, range),
            &members.iter().find(|(p, _)| p == name).unwrap().1
        );
    }
    let last = removed.len() - 1;
    let mut tampered = removed.clone();
    tampered[last] ^= 1;
    assert_ne!(
        hash(&removed, central_directory_ranges(&s).unwrap()),
        hash(&tampered, central_directory_ranges(&s).unwrap())
    );
}

#[test]
fn central_directory_hash_skips_only_manifest_crc() {
    let bytes = archive(
        &[
            Member::stored("a", b"one"),
            Member::stored(MANIFEST_PATH, b"manifest"),
            Member::stored("b", b"two"),
        ],
        false,
        false,
        b"archive comment",
    );
    let s = parse(&bytes);
    let d = directory(&s).unwrap();
    let crc = d.entries[1].central.offset() + 16;
    assert_eq!(
        central_directory_ranges(&s).unwrap(),
        vec![
            ByteRange::new(d.start, crc - d.start).unwrap(),
            ByteRange::new(crc + 4, bytes.len() as u64 - crc - 4).unwrap(),
        ]
    );
    assert_eq!(
        entry_ranges(&s)
            .unwrap()
            .map(|(p, _)| p)
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    for e in &d.entries {
        let range = e.local;
        assert_eq!(u32_at(slice(&bytes, range), 0), LOCAL);
    }
}

#[test]
fn reference_collection_geometry_matches_c2pa_rs() {
    let bytes = include_bytes!("../../../tests/fixtures/zip_reference.zip");
    let s = parse(bytes);
    assert_eq!(
        central_directory_ranges(&s).unwrap(),
        vec![ByteRange::new(369, 727).unwrap()]
    );
    let entries: Vec<_> = entry_ranges(&s).unwrap().collect();
    assert_eq!(entries.len(), 7);
    assert!(entries.contains(&("sample1/test1.txt", ByteRange::new(44, 47).unwrap())));
    assert!(entries.contains(&("sample1/test2.txt", ByteRange::new(313, 56).unwrap())));
}

#[test]
fn raw_encrypted_members_and_opc_content_types_are_preserved() {
    let mut encrypted = Member::stored("encrypted", b"opaque ciphertext");
    encrypted.flags = 1;
    let xml = b"<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"/>";
    let bytes = archive(
        &[encrypted, Member::stored("[Content_Types].xml", xml)],
        false,
        false,
        b"",
    );
    let src = parse(&bytes);
    let updates = Updates::new().set_c2pa(c2pa_store_of_len(200));
    let (output, s) = rewrite(handler(), &bytes, &updates).unwrap();
    for ((name, old), (new_name, new)) in entry_ranges(&src).unwrap().zip(entry_ranges(&s).unwrap())
    {
        assert_eq!(name, new_name);
        assert_eq!(slice(&bytes, old), slice(&output, new));
    }
}

#[test]
fn rejects_ambiguous_malformed_and_unsupported_archives() {
    let bytes = archive(
        &[Member::stored("a", b"data"), Member::stored("b", b"other")],
        false,
        false,
        b"",
    );
    let s = parse(&bytes);
    let d = directory(&s).unwrap();
    let c0 = d.entries[0].central.offset() as usize;
    let c1 = d.entries[1].central.offset() as usize;
    let local1 = d.entries[1].local.offset() as usize;
    let end = bytes.len() - 22;
    let mut corruptions = Vec::new();
    for (at, data) in [
        (c0 + 42, u32::MAX.to_le_bytes().to_vec()),
        (c0 + 20, u32::MAX.to_le_bytes().to_vec()),
        (c0 + 30, u16::MAX.to_le_bytes().to_vec()),
        (c0 + 34, 1u16.to_le_bytes().to_vec()),
        (c0 + 8, 0x2000u16.to_le_bytes().to_vec()),
        (c1 + 42, 0u32.to_le_bytes().to_vec()),
        (end + 4, 1u16.to_le_bytes().to_vec()),
        (end + 10, u16::MAX.to_le_bytes().to_vec()),
        (end + 16, u32::MAX.to_le_bytes().to_vec()),
        (0, 0u32.to_le_bytes().to_vec()),
        (6, 8u16.to_le_bytes().to_vec()),
        (30, b"z".to_vec()),
        (c0 + 16, 0u32.to_le_bytes().to_vec()),
    ] {
        let mut changed = bytes.clone();
        changed[at..at + data.len()].copy_from_slice(&data);
        corruptions.push(changed);
    }
    let mut duplicate = bytes.clone();
    duplicate[local1 + 30] = b'a';
    duplicate[c1 + 46] = b'a';
    corruptions.push(duplicate);
    for bytes in corruptions {
        assert!(handler().parse(&mut Cursor::new(&bytes)).is_err());
    }
    for name in [
        "../escape",
        "/absolute",
        "a/../b",
        "a\\b",
        "a//b",
        "a/./b",
        "C:drive",
        "",
    ] {
        let bytes = archive(&[Member::stored(name, b"")], false, false, b"");
        assert!(handler().parse(&mut Cursor::new(bytes)).is_err(), "{name}");
    }
    for flags in [1, 8, 0x800] {
        let mut member = Member::stored(MANIFEST_PATH, b"manifest");
        member.flags = flags;
        assert!(handler()
            .parse(&mut Cursor::new(archive(&[member], false, false, b"")))
            .is_err());
    }
    let mut compressed = Member::stored(MANIFEST_PATH, b"hello");
    compressed.packed = Some(b"\xcb\x48\xcd\xc9\xc9\x07\x00");
    assert!(handler()
        .parse(&mut Cursor::new(archive(&[compressed], false, false, b"")))
        .is_err());
}

#[test]
fn descriptors_are_validated_and_included_in_hash_ranges() {
    for zip64 in [false, true] {
        for signature in [false, true] {
            let mut member = Member::stored("file", b"hello");
            member.descriptor = Some(signature);
            member.zip64 = zip64;
            let bytes = archive(&[member], zip64, false, b"");
            let s = parse(&bytes);
            let e = &directory(&s).unwrap().entries[0];
            let trailer = s.segment(e.local_id).unwrap().trailer();
            assert_eq!(
                trailer.len(),
                (if zip64 { 20 } else { 12 }) + if signature { 4 } else { 0 }
            );
            assert_eq!(
                entry_ranges(&s).unwrap().next().unwrap().1.end(),
                trailer.end()
            );
            let mut changed = bytes.clone();
            changed[trailer.end() as usize - 1] ^= 1;
            assert!(handler().parse(&mut Cursor::new(changed)).is_err());
        }
    }
}

#[test]
fn planned_manifest_borrows_updates_and_local_members_copy_through() {
    let bytes = archive(
        &[Member::stored("file", &vec![7; 128 * 1024])],
        false,
        false,
        b"",
    );
    let s = parse(&bytes);
    let updates = Updates::new().set_c2pa(vec![9; 200]);
    let plan = s.write_plan(&mut Cursor::new(&bytes), &updates).unwrap();
    validate(&plan, bytes.len() as u64).unwrap();
    let mut borrowed = false;
    let mut copied = 0;
    for step in plan.steps() {
        match step {
            Step::Put {
                data: Cow::Borrowed(data),
                ..
            } if data.len() == 200 => {
                assert_eq!(
                    data.as_ptr(),
                    match updates.c2pa() {
                        crate::container_api::MetadataUpdate::Set(data) => data.as_ptr(),
                        _ => unreachable!(),
                    }
                );
                borrowed = true;
            }
            Step::Copy { src, .. } => copied += src.len(),
            _ => {}
        }
    }
    assert!(borrowed);
    assert!(copied >= 128 * 1024);
    let item = plan.structure().c2pa_item().unwrap().unwrap();
    let mut output = Vec::new();
    plan.execute(&mut Cursor::new(&bytes), &mut output, &mut NullSink)
        .unwrap();
    assert!(matches!(
        plan.structure().slice_item(&output, item).unwrap(),
        Cow::Borrowed(_)
    ));
}

#[test]
fn cached_metadata_and_large_manifest_planning_yield_without_blocking_io() {
    let names = (0..4096).map(|i| format!("file-{i}")).collect::<Vec<_>>();
    let members = names
        .iter()
        .map(|name| Member::stored(name, b"x"))
        .collect::<Vec<_>>();
    let bytes = archive(&members, false, false, b"");
    let (structure, yields, reads) = drive(
        Task::new(bytes.len() as u64, |io| handler().parse_async(io)),
        &bytes,
    );
    assert!(yields >= 3 * 4096 / 64);
    // Independent cached windows avoid a seek/read for every small entry.
    assert!(reads < 1024, "{reads} read requests");
    let updates = Updates::new().set_c2pa(vec![7; 8 * 1024 * 1024]);
    let (plan, yields, _) = drive(
        Task::new(bytes.len() as u64, |io| {
            structure
                .handler()
                .write_plan_async(&structure, io, &updates)
        }),
        &bytes,
    );
    assert!(yields >= 8 * 1024 * 1024 / (64 * 1024));
    validate(&plan, bytes.len() as u64).unwrap();
    assert!(plan.steps().iter().any(|step| matches!(step,
        Step::Put { data: Cow::Borrowed(data), .. } if data.len() == 8 * 1024 * 1024
    )));
}

#[test]
fn maximum_length_names_remain_bounded_and_crate_readable() {
    let name = "a".repeat(u16::MAX as usize);
    let bytes = archive(&[Member::stored(&name, b"content")], false, false, b"");
    let (structure, _, _) = drive(
        Task::new(bytes.len() as u64, |io| handler().parse_async(io)),
        &bytes,
    );
    assert_eq!(entry_ranges(&structure).unwrap().next().unwrap().0, name);
    let updates = Updates::new().set_c2pa(vec![]);
    let (output, _) = rewrite(handler(), &bytes, &updates).unwrap();
    let mut archive = ::zip::ZipArchive::new(Cursor::new(output)).unwrap();
    let mut content = Vec::new();
    archive
        .by_name(&name)
        .unwrap()
        .read_to_end(&mut content)
        .unwrap();
    assert_eq!(content, b"content");
}

// A virtual multi-GiB member makes archive-size and ZIP64 boundary tests cheap:
// only framing is backed by memory, and every read request is measured.
struct Sparse {
    len: u64,
    pos: u64,
    pieces: Vec<(u64, Vec<u8>)>,
    read: usize,
    max_read: usize,
}

impl Read for Sparse {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = buf.len().min(self.len.saturating_sub(self.pos) as usize);
        buf[..len].fill(0);
        let end = self.pos + len as u64;
        for (start, bytes) in &self.pieces {
            let from = self.pos.max(*start);
            let to = end.min(*start + bytes.len() as u64);
            if from < to {
                buf[(from - self.pos) as usize..(to - self.pos) as usize]
                    .copy_from_slice(&bytes[(from - start) as usize..(to - start) as usize]);
            }
        }
        self.pos = end;
        self.read += len;
        self.max_read = self.max_read.max(len);
        Ok(len)
    }
}

impl Seek for Sparse {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        let next = match from {
            SeekFrom::Start(pos) => pos as i128,
            SeekFrom::End(delta) => self.len as i128 + delta as i128,
            SeekFrom::Current(delta) => self.pos as i128 + delta as i128,
        };
        self.pos = u64::try_from(next).map_err(|_| std::io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}

#[test]
fn huge_members_parse_and_plan_with_bounded_io_and_zip64_offsets() {
    let bytes = archive(&[Member::stored("huge", b"")], true, false, b"");
    let s = parse(&bytes);
    let d = directory(&s).unwrap();
    let e = &d.entries[0];
    let central_at = (1u64 << 32) + 1024;
    let compressed = central_at - e.local.len();
    let mut local = slice(&bytes, e.local).to_vec();
    local[4..6].copy_from_slice(&45u16.to_le_bytes());
    local[18..22].copy_from_slice(&u32::MAX.to_le_bytes());
    local[22..26].copy_from_slice(&u32::MAX.to_le_bytes());
    local[28..30].copy_from_slice(&20u16.to_le_bytes());
    local.extend_from_slice(&1u16.to_le_bytes());
    local.extend_from_slice(&16u16.to_le_bytes());
    local.extend_from_slice(&(compressed - 20).to_le_bytes());
    local.extend_from_slice(&(compressed - 20).to_le_bytes());
    let mut central = slice(&bytes, e.central).to_vec();
    central[6..8].copy_from_slice(&45u16.to_le_bytes());
    central[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
    central[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
    central[30..32].copy_from_slice(&20u16.to_le_bytes());
    let at = 46 + e.name_len as usize;
    central.splice(
        at..at,
        [
            1u16.to_le_bytes().as_slice(),
            16u16.to_le_bytes().as_slice(),
            (compressed - 20).to_le_bytes().as_slice(),
            (compressed - 20).to_le_bytes().as_slice(),
        ]
        .concat(),
    );
    let mut ends = bytes[(d.start + e.central.len()) as usize..].to_vec();
    ends[40..48].copy_from_slice(&(central.len() as u64).to_le_bytes());
    ends[48..56].copy_from_slice(&central_at.to_le_bytes());
    ends[64..72].copy_from_slice(&(central_at + central.len() as u64).to_le_bytes());
    let len = central_at + central.len() as u64 + ends.len() as u64;
    let mut sparse = Sparse {
        len,
        pos: 0,
        pieces: vec![
            (0, local),
            (central_at, central),
            (central_at + e.central.len() + 20, ends),
        ],
        read: 0,
        max_read: 0,
    };
    let s = handler().parse(&mut sparse).unwrap();
    assert!(s.total_size() > u32::MAX as u64);
    assert!(sparse.read < 128 * 1024);
    assert!(sparse.max_read <= 65557);
    let updates = Updates::new().set_c2pa(vec![0; 200]);
    let plan = s.write_plan(&mut sparse, &updates).unwrap();
    validate(&plan, len).unwrap();
    let output = plan.structure();
    let d = directory(output).unwrap();
    let manifest = d.entries.iter().find(|e| d.is_manifest(e)).unwrap();
    assert!(manifest.local.offset() > u32::MAX as u64);
    assert!(manifest.offset64);
    assert!(sparse.read < 256 * 1024);
    let mut written = sparse_output(&plan, &mut sparse);
    let reread = handler().parse(&mut written).unwrap();
    assert_eq!(
        central_directory_ranges(output).unwrap(),
        central_directory_ranges(&reread).unwrap()
    );
    assert_eq!(
        entry_ranges(output).unwrap().collect::<Vec<_>>(),
        entry_ranges(&reread).unwrap().collect::<Vec<_>>()
    );
}

fn sparse_output(plan: &WritePlan<'_>, source: &mut Sparse) -> Sparse {
    let mut pos = 0;
    let mut pieces = Vec::new();
    for step in plan.steps() {
        let data = match step {
            Step::Put { data, .. } => data.to_vec(),
            Step::Copy { src, .. } if src.len() > MAX_TEST_COPY => {
                pos += src.len();
                continue;
            }
            Step::Copy { src, .. } => {
                let mut bytes = vec![0; src.len() as usize];
                source.seek(SeekFrom::Start(src.offset())).unwrap();
                source.read_exact(&mut bytes).unwrap();
                bytes
            }
            _ => panic!("unexpected ZIP plan step"),
        };
        let len = data.len();
        pieces.push((pos, data));
        pos += len as u64;
    }
    assert_eq!(pos, plan.structure().total_size());
    Sparse {
        len: pos,
        pos: 0,
        pieces,
        read: 0,
        max_read: 0,
    }
}

const MAX_TEST_COPY: u64 = 256 * 1024;

#[test]
fn growing_manifest_promotes_a_zip32_member_offset_to_zip64() {
    let bytes = archive(
        &[
            Member::stored("huge", b""),
            Member::stored(MANIFEST_PATH, &[0; 200]),
            Member::stored("after", b"tail"),
        ],
        true,
        false,
        b"preserve comment",
    );
    let s = parse(&bytes);
    let d = directory(&s).unwrap();
    let first = &d.entries[0];
    let shift = u32::MAX as u64 - d.entries[2].local.offset() - 100;
    let mut local = slice(&bytes, first.local).to_vec();
    local[18..22].copy_from_slice(&(shift as u32).to_le_bytes());
    local[22..26].copy_from_slice(&(shift as u32).to_le_bytes());
    let mut tail = bytes[d.start as usize..].to_vec();
    for (i, e) in d.entries.iter().enumerate() {
        let at = (e.central.offset() - d.start) as usize;
        if i == 0 {
            tail[at + 20..at + 24].copy_from_slice(&(shift as u32).to_le_bytes());
            tail[at + 24..at + 28].copy_from_slice(&(shift as u32).to_le_bytes());
        } else {
            tail[at + 42..at + 46]
                .copy_from_slice(&((e.local.offset() + shift) as u32).to_le_bytes());
        }
    }
    let end64 = s.segment(d.end64.unwrap()).unwrap().range().offset();
    let at = (end64 - d.start) as usize;
    tail[at + 48..at + 56].copy_from_slice(&(d.start + shift).to_le_bytes());
    tail[at + 64..at + 72].copy_from_slice(&(end64 + shift).to_le_bytes());
    let mut sparse = Sparse {
        len: bytes.len() as u64 + shift,
        pos: 0,
        pieces: vec![
            (0, local),
            (
                first.local.end() + shift,
                bytes[first.local.end() as usize..d.start as usize].to_vec(),
            ),
            (d.start + shift, tail),
        ],
        read: 0,
        max_read: 0,
    };
    let src = handler().parse(&mut sparse).unwrap();
    let updates = Updates::new().set_c2pa(vec![0; 400]);
    let plan = src.write_plan(&mut sparse, &updates).unwrap();
    validate(&plan, sparse.len).unwrap();
    let after = &directory(plan.structure()).unwrap().entries[2];
    assert!(after.offset64);
    assert!(after.local.offset() > u32::MAX as u64);
    let mut output = sparse_output(&plan, &mut sparse);
    let reread = handler().parse(&mut output).unwrap();
    assert_eq!(
        entry_ranges(plan.structure()).unwrap().collect::<Vec<_>>(),
        entry_ranges(&reread).unwrap().collect::<Vec<_>>()
    );
    assert_eq!(
        central_directory_ranges(plan.structure()).unwrap(),
        central_directory_ranges(&reread).unwrap()
    );
    assert!(sparse.read < 256 * 1024);
}

#[test]
#[ignore = "regenerates committed binary ZIP fuzz seeds"]
fn regenerate_zip_fuzz_seeds() {
    let mut seeds = vec![("zip-empty", archive(&[], false, false, b""))];
    for zip64 in [false, true] {
        let mut member = Member::stored("hello.txt", b"hello");
        member.packed = Some(b"\xcb\x48\xcd\xc9\xc9\x07\x00");
        member.descriptor = Some(zip64);
        member.zip64 = zip64;
        let bytes = archive(
            &[
                Member::stored("mimetype", b"application/epub+zip"),
                Member::stored("META-INF/", b""),
                member,
            ],
            zip64,
            false,
            b"archive comment",
        );
        seeds.push((
            if zip64 {
                "zip64-descriptor"
            } else {
                "zip32-descriptor"
            },
            bytes.clone(),
        ));
        let (signed, _) = rewrite(
            handler(),
            &bytes,
            &Updates::new().set_c2pa(c2pa_store_of_len(200)),
        )
        .unwrap();
        seeds.push((
            if zip64 {
                "zip64-manifest"
            } else {
                "zip32-manifest"
            },
            signed,
        ));
        let s = parse(&bytes);
        let e = &directory(&s).unwrap().entries[2];
        let trailer = s.segment(e.local_id).unwrap().trailer();
        let mut damaged = bytes;
        damaged[trailer.end() as usize - 1] ^= 1;
        seeds.push((
            if zip64 {
                "zip64-bad-descriptor"
            } else {
                "zip32-bad-descriptor"
            },
            damaged,
        ));
    }
    let valid = archive(
        &[
            Member::stored("first", b"a"),
            Member::stored("second", b"b"),
        ],
        false,
        false,
        b"",
    );
    let s = parse(&valid);
    let d = directory(&s).unwrap();
    let mut damaged = valid.clone();
    let at = d.entries[1].central.offset() as usize + 42;
    damaged[at..at + 4].copy_from_slice(&0u32.to_le_bytes());
    seeds.push(("zip-overlap", damaged));
    let mut damaged = valid;
    let at = d.entries[0].central.offset() as usize + 20;
    damaged[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    seeds.push(("zip-missing-zip64-extra", damaged));
    for target in ["fuzz_parse", "fuzz_write", "fuzz_conform"] {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fuzz/seeds")
            .join(target);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in &seeds {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
    }
}

fn item_uris(s: &Structure) -> Vec<(String, String)> {
    s.items_of(crate::ItemKind::EmbeddedAsset)
        .map(|i| {
            (
                i.uri().expect("members have a uri").to_owned(),
                i.transfer().as_str().to_owned(),
            )
        })
        .collect()
}

fn content(bytes: &[u8], s: &Structure, uri: &str) -> Vec<u8> {
    let item = s
        .items_of(crate::ItemKind::EmbeddedAsset)
        .find(|i| i.uri() == Some(uri))
        .expect("item exists");
    s.read_content(&mut Cursor::new(bytes), item)
        .expect("content reads")
}

fn replace(uri: &str, data: &[u8]) -> Updates {
    Updates::new().replace_item(crate::ItemKind::EmbeddedAsset, uri, data.to_vec())
}

fn sample() -> Vec<u8> {
    let mut packed = Member::stored("deflated.txt", b"hello");
    packed.packed = Some(b"\xcb\x48\xcd\xc9\xc9\x07\x00");
    let mut encrypted = Member::stored("encrypted.bin", b"opaque ciphertext");
    encrypted.flags = 1;
    archive(
        &[
            Member::stored("[Content_Types].xml", b"<Types/>"),
            Member::stored("dir/", b""),
            Member::stored("dir/a.txt", b"alpha"),
            packed,
            encrypted,
            Member::stored("z.txt", b"omega"),
        ],
        false,
        false,
        b"comment",
    )
}

#[test]
fn members_are_items_with_their_transfer_encoding() {
    let s = parse(&sample());
    assert_eq!(
        item_uris(&s),
        [
            ("[Content_Types].xml", "identity"),
            ("dir/a.txt", "identity"),
            ("deflated.txt", "deflate"),
            ("encrypted.bin", "unknown"),
            ("z.txt", "identity"),
        ]
        .map(|(a, b)| (a.to_owned(), b.to_owned()))
    );
    assert_eq!(content(&sample(), &s, "dir/a.txt"), b"alpha");
    let with_manifest = rewrite(
        handler(),
        &sample(),
        &Updates::new().set_c2pa(c2pa_store_of_len(200)),
    )
    .unwrap();
    // The manifest is not a member, and every member is still an item.
    assert_eq!(item_uris(&with_manifest.1).len(), 5);
    assert_eq!(with_manifest.1.items_of(crate::ItemKind::C2pa).count(), 1);
}

#[test]
fn replacing_adding_and_removing_members() {
    let source = sample();
    let updates = replace(
        "[Content_Types].xml",
        b"<Types><Default Extension=\"c2pa\"/></Types>",
    )
    .replace_item(
        crate::ItemKind::EmbeddedAsset,
        "new/file.txt",
        b"new".to_vec(),
    )
    .replace_item(crate::ItemKind::EmbeddedAsset, "dir/a.txt", Vec::new())
    .remove_item(crate::ItemKind::EmbeddedAsset, "z.txt")
    .remove_item(crate::ItemKind::EmbeddedAsset, "not/there.txt");
    let (output, s) = rewrite(handler(), &source, &updates).unwrap();
    assert_eq!(
        content(&output, &s, "[Content_Types].xml"),
        b"<Types><Default Extension=\"c2pa\"/></Types>"
    );
    assert_eq!(content(&output, &s, "dir/a.txt"), b"");
    assert_eq!(content(&output, &s, "new/file.txt"), b"new");
    let names: Vec<_> = entry_ranges(&s)
        .unwrap()
        .map(|(n, _)| n.to_owned())
        .collect();
    assert_eq!(
        names,
        [
            "[Content_Types].xml",
            "dir/",
            "dir/a.txt",
            "deflated.txt",
            "encrypted.bin",
            "new/file.txt"
        ]
    );
    // Untouched members, deflated and encrypted ones included, keep their bytes.
    let before = parse(&source);
    for name in ["dir/", "deflated.txt", "encrypted.bin"] {
        let old = entry_ranges(&before)
            .unwrap()
            .find(|(n, _)| *n == name)
            .unwrap();
        let new = entry_ranges(&s).unwrap().find(|(n, _)| *n == name).unwrap();
        assert_eq!(slice(&source, old.1), slice(&output, new.1), "{name}");
    }
    // An independent reader accepts the archive and agrees.
    let mut zip = ::zip::ZipArchive::new(Cursor::new(&output)).unwrap();
    let mut text = String::new();
    zip.by_name("[Content_Types].xml")
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "<Types><Default Extension=\"c2pa\"/></Types>");
    assert!(zip.by_name("z.txt").is_err());
    assert_eq!(zip.len(), 6);
}

#[test]
fn replaced_members_and_the_manifest_share_one_plan() {
    let source = sample();
    let updates = replace("z.txt", &[7; 1000]).set_c2pa(c2pa_store_of_len(300));
    let (output, planned) = rewrite(handler(), &source, &updates).unwrap();
    // The planned geometry is the written one, so a collection hash computed from the
    // plan covers the final bytes.
    let written = parse(&output);
    assert_eq!(
        entry_ranges(&planned).unwrap().collect::<Vec<_>>(),
        entry_ranges(&written).unwrap().collect::<Vec<_>>()
    );
    assert_eq!(
        central_directory_ranges(&planned).unwrap(),
        central_directory_ranges(&written).unwrap()
    );
    assert_eq!(content(&output, &written, "z.txt"), [7; 1000]);
    // The manifest can still be filled in place.
    assert!(written.items_of(crate::ItemKind::C2pa).next().is_some());
}

#[test]
fn members_are_replaced_in_zip64_archives_and_with_descriptors() {
    let mut with_descriptor = Member::stored("d.txt", b"descriptor");
    with_descriptor.descriptor = Some(true);
    let mut big = Member::stored("z64.txt", b"zip64");
    big.zip64 = true;
    let source = archive(
        &[
            Member::stored("a.txt", b"a"),
            with_descriptor,
            big,
            Member::stored("b.txt", b"b"),
        ],
        true,
        false,
        b"",
    );
    for target in ["a.txt", "d.txt", "z64.txt", "b.txt"] {
        let (output, s) = rewrite(handler(), &source, &replace(target, &[1; 64])).unwrap();
        assert_eq!(content(&output, &s, target), [1; 64], "{target}");
        let mut zip = ::zip::ZipArchive::new(Cursor::new(&output)).unwrap();
        assert_eq!(zip.len(), 4);
        assert!(zip.by_name(target).is_ok());
    }
}

#[test]
fn unsupported_and_unsafe_item_changes_are_refused() {
    use crate::ItemKind::{C2pa, EmbeddedAsset, Other, Xmp};
    let source = sample();
    let refused = |updates: Updates| rewrite(handler(), &source, &updates).is_err();
    for uri in [
        "",
        "/abs.txt",
        "../up.txt",
        "a/../b.txt",
        "a\\b.txt",
        "c:evil",
        "dir/",
        MANIFEST_PATH,
    ] {
        assert!(refused(replace(uri, b"x")), "replace {uri:?}");
        assert!(
            refused(Updates::new().remove_item(EmbeddedAsset, uri)),
            "remove {uri:?}"
        );
    }
    assert!(refused(replace(&"p".repeat(70_000), b"x")));
    // XMP and C2PA have their own updates, and other kinds are not ZIP members.
    for kind in [Xmp, C2pa, Other] {
        assert!(refused(Updates::new().replace_item(
            kind,
            "z.txt",
            b"x".to_vec()
        )));
    }
    for kind in [Xmp, C2pa] {
        assert!(refused(Updates::new().remove_item(kind, "z.txt")));
    }
}

#[test]
fn non_ascii_member_paths_are_marked_utf8() {
    let (output, s) = rewrite(handler(), &sample(), &replace("dir/é.txt", b"x")).unwrap();
    assert_eq!(content(&output, &s, "dir/é.txt"), b"x");
    let mut zip = ::zip::ZipArchive::new(Cursor::new(&output)).unwrap();
    assert!(zip.by_name("dir/é.txt").is_ok());
}

#[test]
fn many_item_changes_stay_linear() {
    let members: Vec<_> = (0..3000).map(|i| format!("m/{i:05}.bin")).collect();
    let source = archive(
        &members
            .iter()
            .map(|n| Member::stored(n, b"x"))
            .collect::<Vec<_>>(),
        false,
        false,
        b"",
    );
    let mut updates = Updates::new();
    for (i, name) in members.iter().enumerate().step_by(2) {
        updates = if i % 4 == 0 {
            updates.replace_item(crate::ItemKind::EmbeddedAsset, name.as_str(), vec![2; 8])
        } else {
            updates.remove_item(crate::ItemKind::EmbeddedAsset, name.as_str())
        };
    }
    let (output, s) = rewrite(handler(), &source, &updates).unwrap();
    assert_eq!(entry_ranges(&s).unwrap().count(), 3000 - 750);
    assert_eq!(content(&output, &s, "m/00000.bin"), [2; 8]);
}
