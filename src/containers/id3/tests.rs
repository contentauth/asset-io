// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

// Unless required by applicable law or agreed to in writing,
// this software is distributed on an "AS IS" BASIS, WITHOUT
// WARRANTIES OR REPRESENTATIONS OF ANY KIND, either express or
// implied. See the LICENSE-MIT and LICENSE-APACHE files for the
// specific language governing permissions and limitations under
// each license.

use std::io::Cursor;

use super::*;
use crate::testing::{c2pa_store_of_len, rewrite, Conformance};

// ── Builders ─────────────────────────────────────────────────────────────────

fn frame(major: u8, id: &[u8; 4], format_flags: u8, body: &[u8]) -> Vec<u8> {
    let len = body.len() as u32;
    let mut v = id.to_vec();
    v.extend_from_slice(&if major == 4 {
        to_synchsafe(len)
    } else {
        len.to_be_bytes()
    });
    v.extend_from_slice(&[0, format_flags]);
    v.extend_from_slice(body);
    v
}

fn geob(major: u8, mime: &str, data: &[u8]) -> Vec<u8> {
    let mut body = b"\0".to_vec(); // ISO-8859-1
    body.extend_from_slice(mime.as_bytes());
    body.extend_from_slice(b"\0name\0desc\0");
    body.extend_from_slice(data);
    frame(major, b"GEOB", 0, &body)
}

fn xmp_frame(major: u8, data: &[u8]) -> Vec<u8> {
    frame(major, b"PRIV", 0, &[b"XMP\0".as_slice(), data].concat())
}

fn text(major: u8) -> Vec<u8> {
    frame(major, b"TIT2", 0, b"\0title")
}

/// A tag of `frames` and `pad` zero bytes, with a footer if `flags` asks for one.
fn tag(major: u8, flags: u8, frames: &[Vec<u8>], pad: usize) -> Vec<u8> {
    let body = frames.iter().map(Vec::len).sum::<usize>() + pad;
    let mut v = b"ID3".to_vec();
    v.extend_from_slice(&[major, 0, flags]);
    v.extend_from_slice(&to_synchsafe(body as u32));
    frames.iter().for_each(|f| v.extend_from_slice(f));
    v.resize(v.len() + pad, 0);
    if major == 4 && flags & 0x10 != 0 {
        v.extend_from_slice(b"3DI");
        v.extend_from_slice(&[major, 0, flags]);
        v.extend_from_slice(&to_synchsafe(body as u32));
    }
    v
}

fn flac() -> Vec<u8> {
    let mut v = b"fLaC".to_vec();
    v.extend_from_slice(&[0x80, 0, 0, 34]);
    v.extend_from_slice(&[0; 34]);
    v.extend_from_slice(&[0xff, 0xf8, 1, 2, 3]);
    v
}

fn mp3() -> Vec<u8> {
    vec![
        0xff, 0xfb, 0x90, 0x00, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
    ]
}

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

// ── Helpers ──────────────────────────────────────────────────────────────────

fn parse(bytes: &[u8]) -> Result<Structure> {
    handler().parse(&mut Cursor::new(bytes.to_vec()))
}

fn edit(bytes: &[u8], updates: &Updates) -> Result<Vec<u8>> {
    Ok(rewrite(handler(), bytes, updates)?.0)
}

fn items(bytes: &[u8], kind: ItemKind) -> Vec<Vec<u8>> {
    let s = parse(bytes).unwrap();
    s.items_of(kind)
        .map(|i| s.read_item(&mut Cursor::new(bytes.to_vec()), i).unwrap())
        .collect()
}

/// Where the audio starts in `bytes`, from the tag's size field.
fn audio_start(bytes: &[u8]) -> usize {
    10 + synchsafe(&bytes[6..10]).unwrap() as usize
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[test]
fn conforms() {
    let c = Conformance::new(handler())
        .c2pa(Some(c2pa_store_of_len(64)))
        .xmp(Some(b"<x/>".to_vec()));
    let g = |m| geob(m, "application/c2pa", &c2pa_store_of_len(48));
    c.check("bare mp3", &mp3());
    c.check("bare flac", &flac());
    c.check("empty v4 tag, flac", &cat(&[&tag(4, 0, &[], 0), &flac()]));
    c.check(
        "v4 tag with padding, flac",
        &cat(&[&tag(4, 0, &[text(4)], 16), &flac()]),
    );
    c.check(
        "v3 tag with manifest and xmp, mp3",
        &cat(&[
            &tag(3, 0, &[text(3), g(3), xmp_frame(3, b"<a/>")], 0),
            &mp3(),
        ]),
    );
    c.check(
        "v4 footer, flac",
        &cat(&[&tag(4, 0x10, &[g(4)], 8), &flac()]),
    );
}

#[test]
fn media_type_follows_the_audio() {
    assert_eq!(parse(&mp3()).unwrap().media_type(), "audio/mpeg");
    assert_eq!(parse(&flac()).unwrap().media_type(), "audio/flac");
    let t = tag(4, 0, &[], 0);
    assert_eq!(
        parse(&cat(&[&t, &flac()])).unwrap().media_type(),
        "audio/flac"
    );
    assert_eq!(
        parse(&cat(&[&t, &mp3()])).unwrap().media_type(),
        "audio/mpeg"
    );
    assert!(parse(b"not audio at all").is_err());
}

#[test]
fn finds_items_in_v3_and_v4() {
    for major in [3, 4] {
        let frames = [
            text(major),
            geob(major, "application/c2pa", b"manifest!"),
            xmp_frame(major, b"<x/>"),
        ];
        let f = cat(&[&tag(major, 0, &frames, 4), &flac()]);
        assert_eq!(items(&f, ItemKind::C2pa), [b"manifest!".to_vec()]);
        assert_eq!(items(&f, ItemKind::Xmp), [b"<x/>".to_vec()]);
    }
}

#[test]
fn geob_mime_and_encoding() {
    let with = |g: Vec<u8>| cat(&[&tag(4, 0, &[g], 0), &mp3()]);
    let old = geob(4, "application/x-c2pa-manifest-store", b"old");
    assert_eq!(items(&with(old), ItemKind::C2pa), [b"old".to_vec()]);
    let other = geob(4, "application/octet-stream", b"x");
    assert!(items(&with(other), ItemKind::C2pa).is_empty());

    // UTF-16: the file name and description end in two NULs.
    let mut body = vec![1u8];
    body.extend_from_slice(b"application/c2pa\0");
    body.extend_from_slice(&[0xff, 0xfe, b'a', 0, 0, 0]); // file name
    body.extend_from_slice(&[0, 0]); // empty description
    body.extend_from_slice(b"utf16");
    let utf16 = frame(4, b"GEOB", 0, &body);
    assert_eq!(items(&with(utf16), ItemKind::C2pa), [b"utf16".to_vec()]);
}

#[test]
fn data_hash_excludes_only_the_object_data() {
    let stub = c2pa_store_of_len(64);
    let t = tag(4, 0, &[text(4), geob(4, "application/c2pa", &stub)], 0);
    let f = cat(&[&t, &mp3()]);
    let s = parse(&f).unwrap();
    let item = s.require_item(ItemKind::C2pa).unwrap();
    let ex = s.c2pa_data_hash_exclusions(item).unwrap();
    assert_eq!(ex.len(), 1);
    assert_eq!(&f[ex[0].offset() as usize..ex[0].end() as usize], &stub[..]);
    assert!(!s.supports_named_boxes());
}

#[test]
fn footer_is_counted_then_dropped_on_write() {
    let f = cat(&[&tag(4, 0x10, &[text(4)], 6), &flac()]);
    assert_eq!(parse(&f).unwrap().media_type(), "audio/flac");

    let out = edit(&f, &Updates::new().set_c2pa(c2pa_store_of_len(48))).unwrap();
    assert_eq!(out[5] & 0x10, 0);
    assert!(!out.windows(3).any(|w| w == b"3DI"));
    assert_eq!(items(&out, ItemKind::C2pa), [c2pa_store_of_len(48)]);
    let end = audio_start(&out);
    assert_eq!(&out[end..end + 4], b"fLaC");
}

#[test]
fn rejects_bad_tags() {
    let good = cat(&[&tag(4, 0, &[text(4)], 0), &mp3()]);

    let mut f = good.clone();
    f[6] = 0x80; // size is not synchsafe
    assert!(parse(&f).is_err());

    let mut f = good.clone();
    f[3] = 5; // no such version
    assert!(parse(&f).is_err());

    assert!(parse(&good[..14]).is_err()); // the tag runs past the end
}

#[test]
fn unwritable_tags_pass_through_untouched_and_refuse_metadata() {
    let hidden = geob(4, "application/c2pa", b"hidden");
    let cases = [
        cat(&[&tag(4, 0x01, std::slice::from_ref(&hidden), 0), &mp3()]), // unknown flag
        cat(&[&tag(4, 0x81, std::slice::from_ref(&hidden), 0), &mp3()]), // unknown flag and unsync
        cat(&[&tag(3, 0x10, &[hidden], 0), &mp3()]),                     // no footer in v2.3
        cat(&[&tag(2, 0, &[], 4), &mp3()]),                              // ID3v2.2
    ];
    for f in cases {
        assert_eq!(parse(&f).unwrap().items().count(), 0);
        assert_eq!(edit(&f, &Updates::new()).unwrap(), f);
        assert_eq!(edit(&f, &Updates::new().remove_c2pa()).unwrap(), f);
        assert!(edit(&f, &Updates::new().set_c2pa(c2pa_store_of_len(48))).is_err());
        assert!(edit(&f, &Updates::new().set_xmp(b"<x/>".to_vec())).is_err());
    }
}

/// Inserts a zero after every `FF`, which `undo_unsync` takes out again.
fn unsync(data: &[u8]) -> Vec<u8> {
    data.iter()
        .flat_map(|&b| if b == 0xff { vec![b, 0] } else { vec![b] })
        .collect()
}

/// A frame with bytes that unsynchronisation changes.
fn tricky(major: u8) -> Vec<u8> {
    frame(major, b"TXXX", 0, b"\0k\0\xff\0\xff\xff\xe0\xff\0\0end\xff")
}

/// A v2.3 tag of `frames` with the unsynchronisation flag, and padding.
fn unsynced_v3(frames: &[Vec<u8>]) -> Vec<u8> {
    let mut body = unsync(&frames.concat());
    body.extend_from_slice(&[0; 6]);
    let mut v = b"ID3\x03\0\x80".to_vec();
    v.extend_from_slice(&to_synchsafe(body.len() as u32));
    v.extend_from_slice(&body);
    v
}

/// A v2.4 tag of `frames` as the spec has it: every frame body unsynchronised,
/// and its size that of the result.
fn unsynced_v4(frames: &[(u8, Vec<u8>)], extra_flags: u8) -> Vec<u8> {
    let body = frames
        .iter()
        .flat_map(|(flags, f)| frame(4, f[..4].try_into().unwrap(), *flags, &unsync(&f[10..])))
        .collect::<Vec<_>>();
    let mut v = b"ID3\x04\0".to_vec();
    v.push(0x80 | extra_flags);
    v.extend_from_slice(&to_synchsafe(body.len() as u32 + 4));
    v.extend_from_slice(&body);
    v.extend_from_slice(&[0; 4]);
    v
}

fn assert_normalized(out: &[u8], major: u8, audio: &[u8]) {
    assert_eq!(&out[..4], &[b'I', b'D', b'3', major]);
    assert_eq!(
        out[5] & 0xd0,
        0,
        "unsync, extended header and footer cleared"
    );
    assert_eq!(&out[audio_start(out)..], audio);
}

#[test]
fn unsynchronised_v3_tag_is_normalized_on_write() {
    let tricky = tricky(3);
    let f = cat(&[&unsynced_v3(&[text(3), tricky.clone()]), &mp3()]);
    assert_eq!(parse(&f).unwrap().items().count(), 0);

    let store = c2pa_store_of_len(48);
    let out = edit(&f, &Updates::new().set_c2pa(store.clone())).unwrap();
    assert_normalized(&out, 3, &mp3());
    assert_eq!(items(&out, ItemKind::C2pa), [store]);
    assert!(out.windows(tricky.len()).any(|w| w == &tricky[..]));
    let title = text(3);
    assert!(out.windows(title.len()).any(|w| w == &title[..]));
    // The zero padding is kept after the new frame.
    assert!(out[..audio_start(&out)].ends_with(&[0; 6]));

    // Normalized once, it writes as any tag.
    let back = edit(&out, &Updates::new().remove_c2pa()).unwrap();
    assert!(items(&back, ItemKind::C2pa).is_empty());
    assert!(back.windows(tricky.len()).any(|w| w == &tricky[..]));
}

#[test]
fn unsynchronised_v3_tag_replaces_and_removes_its_manifest() {
    let old = geob(3, "application/c2pa", b"old\xff\0manifest");
    let f = cat(&[
        &unsynced_v3(&[old.clone(), tricky(3), xmp_frame(3, b"<a\xff/>")]),
        &flac(),
    ]);

    let store = c2pa_store_of_len(48);
    let out = edit(&f, &Updates::new().set_c2pa(store.clone())).unwrap();
    assert_normalized(&out, 3, &flac());
    assert_eq!(items(&out, ItemKind::C2pa), [store]);
    assert_eq!(items(&out, ItemKind::Xmp), [b"<a\xff/>".to_vec()]);
    assert_eq!(&out[10..14], b"GEOB"); // replaced in place

    let out = edit(&f, &Updates::new().set_xmp(b"<b/>".to_vec())).unwrap();
    assert_eq!(items(&out, ItemKind::Xmp), [b"<b/>".to_vec()]);
    assert_eq!(items(&out, ItemKind::C2pa), [b"old\xff\0manifest".to_vec()]);

    let out = edit(&f, &Updates::new().remove_c2pa().remove_xmp()).unwrap();
    assert_normalized(&out, 3, &flac());
    assert!(items(&out, ItemKind::C2pa).is_empty());
    assert!(items(&out, ItemKind::Xmp).is_empty());
    let tricky = tricky(3);
    assert!(out.windows(tricky.len()).any(|w| w == &tricky[..]));

    // Nothing to remove, nothing to write.
    let plain = cat(&[&unsynced_v3(&[text(3), tricky.clone()]), &mp3()]);
    assert_eq!(edit(&plain, &Updates::new().remove_c2pa()).unwrap(), plain);
}

#[test]
fn unsynchronised_v4_tag_is_normalized_on_write() {
    let tricky = tricky(4);
    let old = geob(4, "application/c2pa", b"old\xff\0manifest");
    // The title carries its own unsynchronisation bit as well.
    let f = cat(&[
        &unsynced_v4(&[(0, tricky.clone()), (0x02, text(4)), (0, old)], 0),
        &flac(),
    ]);
    assert_eq!(parse(&f).unwrap().items().count(), 0);

    let store = c2pa_store_of_len(48);
    let out = edit(&f, &Updates::new().set_c2pa(store.clone())).unwrap();
    assert_normalized(&out, 4, &flac());
    assert_eq!(items(&out, ItemKind::C2pa), [store]);
    assert!(out.windows(tricky.len()).any(|w| w == &tricky[..]));
    let title = text(4);
    assert!(out.windows(title.len()).any(|w| w == &title[..]));
    assert!(!out.windows(b"old".len()).any(|w| w == b"old"));

    let out = edit(&f, &Updates::new().set_xmp(b"<x\xff/>".to_vec())).unwrap();
    assert_eq!(items(&out, ItemKind::Xmp), [b"<x\xff/>".to_vec()]);
    assert_eq!(items(&out, ItemKind::C2pa), [b"old\xff\0manifest".to_vec()]);
}

#[test]
fn v4_frame_unsynchronisation_bit_is_cleared_in_a_normalized_tag() {
    // The tag flag is set but the frame bit is not: the frame is unsynchronised
    // anyway, and the experimental bit is kept.
    let f = cat(&[&unsynced_v4(&[(0, tricky(4))], 0x20), &mp3()]);
    let out = edit(&f, &Updates::new().set_xmp(b"<x/>".to_vec())).unwrap();
    assert_eq!(out[5], 0x20);
    assert_eq!(&out[audio_start(&out)..], &mp3()[..]);
    let tricky = tricky(4);
    assert!(out.windows(tricky.len()).any(|w| w == &tricky[..]));
}

#[test]
fn extended_header_is_dropped_on_write() {
    let g = |major| geob(major, "application/c2pa", b"old");
    let ext3 = [0, 0, 0, 6, 0x80, 0, 1, 2, 3, 4]; // size, flags (CRC), padding size
    let ext4 = [0, 0, 0, 6, 1, 0]; // synchsafe size, one flag byte
    for (major, ext) in [(3, &ext3[..]), (4, &ext4[..])] {
        let frames = [text(major), g(major)].concat();
        let body = [ext, &frames, &[0; 4]].concat();
        let mut t = b"ID3".to_vec();
        t.extend_from_slice(&[major, 0, 0x40]);
        t.extend_from_slice(&to_synchsafe(body.len() as u32));
        t.extend_from_slice(&body);
        let f = cat(&[&t, &flac()]);

        let store = c2pa_store_of_len(48);
        let out = edit(&f, &Updates::new().set_c2pa(store.clone())).unwrap();
        assert_normalized(&out, major, &flac());
        assert_eq!(out[5], 0);
        assert_eq!(&out[10..14], b"TIT2"); // the extended header is gone
        assert_eq!(items(&out, ItemKind::C2pa), [store]);
        assert!(!out.windows(3).any(|w| w == b"old"));

        let out = edit(&f, &Updates::new().remove_c2pa()).unwrap();
        assert!(items(&out, ItemKind::C2pa).is_empty());
        assert_eq!(&out[10..14], b"TIT2");
        assert_eq!(edit(&f, &Updates::new()).unwrap(), f);
    }

    // An extended header that does not fit is an error, not data loss.
    let mut t = tag(4, 0x40, &[], 3);
    t.extend_from_slice(&mp3());
    assert!(edit(&t, &Updates::new().set_xmp(b"<x/>".to_vec())).is_err());
}

#[test]
fn unsynchronised_tag_with_extended_header_and_experimental_bit() {
    let frames = unsync(&[text(3), tricky(3)].concat());
    let body = [&unsync(&[0, 0, 0, 6, 0, 0, 0, 0, 0, 0])[..], &frames].concat();
    let mut t = b"ID3\x03\0\xe0".to_vec();
    t.extend_from_slice(&to_synchsafe(body.len() as u32));
    t.extend_from_slice(&body);
    let f = cat(&[&t, &mp3()]);
    let out = edit(&f, &Updates::new().set_c2pa(c2pa_store_of_len(48))).unwrap();
    assert_eq!(out[5], 0x20);
    assert_eq!(&out[audio_start(&out)..], &mp3()[..]);
    assert_eq!(items(&out, ItemKind::C2pa), [c2pa_store_of_len(48)]);
    let tricky = tricky(3);
    assert!(out.windows(tricky.len()).any(|w| w == &tricky[..]));
}

#[test]
fn encoded_frames_are_not_items() {
    let flagged = |major, flags| {
        let mut f = geob(major, "application/c2pa", b"x");
        f[9] = flags;
        cat(&[&tag(major, 0, &[f], 0), &mp3()])
    };
    // v2.4: compression, encryption, unsynchronisation, data length, grouping.
    for flags in [0x08, 0x04, 0x02, 0x01, 0x40] {
        assert!(items(&flagged(4, flags), ItemKind::C2pa).is_empty());
    }
    // v2.3: compression, encryption, grouping.
    for flags in [0x80, 0x40, 0x20] {
        assert!(items(&flagged(3, flags), ItemKind::C2pa).is_empty());
    }
}

#[test]
fn a_bad_frame_ends_the_frames() {
    let mut bad = frame(4, b"TIT2", 0, b"x");
    bad[4..8].copy_from_slice(&to_synchsafe(1000)); // runs past the tag
    let frames = [
        xmp_frame(4, b"<x/>"),
        bad,
        geob(4, "application/c2pa", b"later"),
    ];
    let f = cat(&[&tag(4, 0, &frames, 0), &mp3()]);
    assert_eq!(items(&f, ItemKind::Xmp).len(), 1);
    assert!(items(&f, ItemKind::C2pa).is_empty());

    // New metadata goes ahead of the unparsed remainder, which is kept.
    let out = edit(&f, &Updates::new().set_c2pa(c2pa_store_of_len(48))).unwrap();
    assert_eq!(items(&out, ItemKind::C2pa), [c2pa_store_of_len(48)]);
    assert_eq!(items(&out, ItemKind::Xmp).len(), 1);
    assert!(out.windows(5).any(|w| w == b"later"));
}

#[test]
fn set_replaces_the_first_in_place_and_drops_the_rest() {
    let one = geob(4, "application/c2pa", b"one");
    let two = geob(4, "application/c2pa", b"two");
    let f = cat(&[&tag(4, 0, &[one, text(4), two], 8), &flac()]);
    assert_eq!(items(&f, ItemKind::C2pa).len(), 2);

    let out = edit(&f, &Updates::new().set_c2pa(c2pa_store_of_len(48))).unwrap();
    assert_eq!(items(&out, ItemKind::C2pa), [c2pa_store_of_len(48)]);
    assert_eq!(&out[10..14], b"GEOB"); // still the first frame

    let gone = edit(&f, &Updates::new().remove_c2pa()).unwrap();
    assert!(items(&gone, ItemKind::C2pa).is_empty());
    let title = text(4);
    assert!(gone.windows(title.len()).any(|w| w == &title[..]));
    assert_eq!(&gone[audio_start(&gone)..], &flac()[..]);
}

#[test]
fn a_tag_is_added_to_a_bare_file() {
    let f = flac();
    let updates = Updates::new()
        .set_c2pa(c2pa_store_of_len(48))
        .set_xmp(b"<x/>".to_vec());
    let out = edit(&f, &updates).unwrap();
    assert_eq!(&out[..4], b"ID3\x04");
    assert_eq!(&out[audio_start(&out)..], &f[..]);
    assert_eq!(items(&out, ItemKind::Xmp), [b"<x/>".to_vec()]);

    let back = edit(&out, &Updates::new().remove_c2pa().remove_xmp()).unwrap();
    assert!(items(&back, ItemKind::C2pa).is_empty());
    assert_eq!(&back[audio_start(&back)..], &f[..]);
}

#[test]
fn real_file_round_trip() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/sample1.mp3");
    let Ok(f) = std::fs::read(path) else { return };
    let updates = Updates::new()
        .set_c2pa(c2pa_store_of_len(256))
        .set_xmp(b"<x/>".to_vec());
    let out = edit(&f, &updates).unwrap();
    assert_eq!(items(&out, ItemKind::C2pa), [c2pa_store_of_len(256)]);
    let back = edit(&out, &Updates::new().remove_c2pa().remove_xmp()).unwrap();
    assert!(back.ends_with(&f[f.len() - 1000..]));
}
