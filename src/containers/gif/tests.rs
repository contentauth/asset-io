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

/// Header, a 1x1 screen with a two-entry global color table, `blocks`, trailer.
fn gif(version: &[u8; 6], blocks: &[Vec<u8>]) -> Vec<u8> {
    let mut v = version.to_vec();
    v.extend_from_slice(&[1, 0, 1, 0, 0x80, 0, 0]);
    v.extend_from_slice(&[0, 0, 0, 255, 255, 255]);
    blocks.iter().for_each(|b| v.extend_from_slice(b));
    v.push(TRAILER);
    v
}

const SCREEN_END: usize = 19;

fn image() -> Vec<u8> {
    let mut v = vec![IMAGE, 0, 0, 0, 0, 1, 0, 1, 0, 0];
    v.extend_from_slice(&[2, 2, 0x4c, 0x01, 0]);
    v
}

fn control() -> Vec<u8> {
    vec![EXTENSION, 0xf9, 4, 0, 0, 0, 0, 0]
}

fn comment(text: &[u8]) -> Vec<u8> {
    let mut v = vec![EXTENSION, 0xfe, text.len() as u8];
    v.extend_from_slice(text);
    v.push(0);
    v
}

fn netscape() -> Vec<u8> {
    let mut v = vec![EXTENSION, APPLICATION, 11];
    v.extend_from_slice(b"NETSCAPE2.0");
    v.extend_from_slice(&[3, 1, 0, 0, 0]);
    v
}

fn block(kind: ItemKind, data: &[u8]) -> Vec<u8> {
    handler().compose(kind, data).unwrap()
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

// ── Tests ────────────────────────────────────────────────────────────────────

#[test]
fn conforms() {
    let c = Conformance::new(handler())
        .c2pa(Some(c2pa_store_of_len(600)))
        .xmp(Some(b"<x:xmpmeta/>".to_vec()));
    c.check("89a", &gif(b"GIF89a", &[image()]));
    c.check("87a", &gif(b"GIF87a", &[image()]));
    c.check(
        "extensions",
        &gif(
            b"GIF89a",
            &[netscape(), control(), comment(b"hi"), image(), image()],
        ),
    );
    c.check(
        "with c2pa and xmp",
        &gif(
            b"GIF89a",
            &[
                block(ItemKind::C2pa, &c2pa_store_of_len(300)),
                block(ItemKind::Xmp, b"<x/>"),
                image(),
            ],
        ),
    );
    let mut trailing = gif(b"GIF89a", &[image()]);
    trailing.extend_from_slice(b"junk");
    c.check("trailing bytes", &trailing);
}

#[test]
fn compose_matches_c2pa_rs() {
    // The block c2pa-rs composes for the manifest [1, 2, 3].
    assert_eq!(
        block(ItemKind::C2pa, &[1, 2, 3]),
        [33, 255, 11, 67, 50, 80, 65, 95, 71, 73, 70, 1, 0, 0, 3, 1, 2, 3, 0]
    );
    assert!(handler().compose(ItemKind::Exif, b"x").is_err());
}

#[test]
fn items_round_trip_across_sub_blocks() {
    let g = gif(b"GIF89a", &[image()]);
    let store = c2pa_store_of_len(1000); // four sub-blocks
    let packet = b"<x:xmpmeta>packet</x:xmpmeta>".repeat(20);
    let updates = Updates::new()
        .set_c2pa(store.clone())
        .set_xmp(packet.clone());
    let out = edit(&g, &updates).unwrap();
    assert_eq!(items(&out, ItemKind::C2pa), [store]);
    assert_eq!(items(&out, ItemKind::Xmp), [packet]);
    // New blocks follow the global color table, C2PA first.
    assert_eq!(
        &out[SCREEN_END..SCREEN_END + 3],
        &[EXTENSION, APPLICATION, 11]
    );
    assert_eq!(&out[SCREEN_END + 3..SCREEN_END + 14], C2PA_APP);
}

#[test]
fn reads_xmp_written_by_c2pa_rs() {
    // c2pa-rs chunks the packet and the trailer together.
    let packet = b"<x:xmpmeta/>".repeat(30);
    let mut stored = packet.clone();
    stored.extend_from_slice(&XMP_TRAILER);
    let mut xmp = vec![EXTENSION, APPLICATION, 11];
    xmp.extend_from_slice(XMP_APP);
    for c in stored.chunks(255) {
        xmp.push(c.len() as u8);
        xmp.extend_from_slice(c);
    }
    xmp.push(0);
    let g = gif(b"GIF89a", &[xmp, image()]);
    assert_eq!(items(&g, ItemKind::Xmp), [packet]);

    // Kept as it is, it keeps its extents.
    let out = edit(&g, &Updates::new().set_c2pa(c2pa_store_of_len(64))).unwrap();
    assert_eq!(items(&out, ItemKind::Xmp).len(), 1);
}

#[test]
fn xmp_without_its_trailer_is_not_an_item() {
    let mut bad = block(ItemKind::Xmp, b"<x/>");
    let at = bad.len() - 2; // last trailer byte
    bad[at] = 9;
    let short = {
        let mut v = vec![EXTENSION, APPLICATION, 11];
        v.extend_from_slice(XMP_APP);
        v.extend_from_slice(&[10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        v
    };
    for xmp in [bad, short] {
        let g = gif(b"GIF89a", &[xmp, image()]);
        assert!(items(&g, ItemKind::Xmp).is_empty());
        assert_eq!(edit(&g, &Updates::new()).unwrap(), g);
    }
}

#[test]
fn replace_in_place_and_remove_restores_the_original() {
    let g = gif(b"GIF89a", &[netscape(), image()]);
    let signed = edit(&g, &Updates::new().set_c2pa(c2pa_store_of_len(300))).unwrap();
    let again = edit(&signed, &Updates::new().set_c2pa(c2pa_store_of_len(48))).unwrap();
    assert_eq!(items(&again, ItemKind::C2pa), [c2pa_store_of_len(48)]);
    assert_eq!(&again[SCREEN_END + 3..SCREEN_END + 14], C2PA_APP);
    assert_eq!(edit(&again, &Updates::new().remove_c2pa()).unwrap(), g);
}

#[test]
fn a_second_store_is_dropped_on_write() {
    let one = block(ItemKind::C2pa, &c2pa_store_of_len(64));
    let two = block(ItemKind::C2pa, &c2pa_store_of_len(80));
    let g = gif(b"GIF89a", &[one, image(), two]);
    assert_eq!(items(&g, ItemKind::C2pa).len(), 2);
    let out = edit(&g, &Updates::new().set_c2pa(c2pa_store_of_len(50))).unwrap();
    assert_eq!(items(&out, ItemKind::C2pa), [c2pa_store_of_len(50)]);
}

#[test]
fn gif87a_becomes_89a_only_when_a_block_is_added() {
    let g = gif(b"GIF87a", &[image()]);
    assert_eq!(edit(&g, &Updates::new()).unwrap(), g);
    let out = edit(&g, &Updates::new().set_c2pa(c2pa_store_of_len(64))).unwrap();
    assert_eq!(&out[..6], b"GIF89a");
}

#[test]
fn data_hash_excludes_the_whole_block() {
    let manifest = block(ItemKind::C2pa, &c2pa_store_of_len(600));
    let g = gif(b"GIF89a", &[manifest.clone(), image()]);
    let s = parse(&g).unwrap();
    assert!(s.supports_named_boxes());
    let ex = s
        .c2pa_data_hash_exclusions(s.require_item(ItemKind::C2pa).unwrap())
        .unwrap();
    assert_eq!(ex.len(), 1);
    assert_eq!(
        (ex[0].offset(), ex[0].len()),
        (SCREEN_END as u64, manifest.len() as u64)
    );
}

#[test]
fn unknown_extensions_are_skipped() {
    let odd = vec![EXTENSION, 0x99, 2, 7, 7, 0];
    let g = gif(b"GIF89a", &[odd, image()]);
    assert!(parse(&g).is_ok());
}

#[test]
fn rejects_bad_files() {
    assert!(parse(b"GIF90a\0\0\0\0\0\0\0").is_err());
    let g = gif(b"GIF89a", &[image()]);
    assert!(parse(&g[..g.len() - 1]).is_err()); // no trailer
    let mut odd = g.clone();
    odd[SCREEN_END] = 0x42; // no such block
    assert!(parse(&odd).is_err());
    let mut long = gif(b"GIF89a", &[comment(b"abc")]);
    long[SCREEN_END + 2] = 200; // sub-block runs past the end
    assert!(parse(&long).is_err());
}

#[test]
fn real_file_round_trip() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/sample1.gif");
    let Ok(g) = std::fs::read(path) else { return };
    let updates = Updates::new()
        .set_c2pa(c2pa_store_of_len(5000))
        .set_xmp(b"<x:xmpmeta/>".to_vec());
    let out = edit(&g, &updates).unwrap();
    assert_eq!(items(&out, ItemKind::C2pa), [c2pa_store_of_len(5000)]);
    let back = edit(&out, &Updates::new().remove_c2pa().remove_xmp()).unwrap();
    assert_eq!(back, g);
}

/// Box names and ranges, as `(name, offset, len)`.
fn boxes_of(s: &Structure) -> Vec<(String, u64, u64)> {
    s.c2pa_boxes()
        .unwrap()
        .iter()
        .map(|b| {
            (
                b.name.as_deref().unwrap().to_owned(),
                b.range.offset(),
                b.range.len(),
            )
        })
        .collect()
}

#[test]
fn box_hash_lists_each_block_as_c2pa_rs_does() {
    let netscape = netscape();
    let xmp = block(ItemKind::Xmp, &b"<x:xmpmeta/>".repeat(30)); // three sub-blocks
    let image = image();
    let g = gif(
        b"GIF87a",
        &[
            netscape.clone(),
            control(),
            comment(b"hi"),
            xmp.clone(),
            image,
        ],
    );
    let store = c2pa_store_of_len(600); // three sub-blocks
    let updates = Updates::new().set_c2pa(store.clone());
    let src = parse(&g).unwrap();
    let planned = src.plan(&mut Cursor::new(&g), &updates).unwrap();
    let out = edit(&g, &updates).unwrap();
    let written = parse(&out).unwrap();
    assert!(written.supports_named_boxes());

    let c2pa = block(ItemKind::C2pa, &store).len() as u64;
    let mut at = 0;
    let mut next = |name: &str, len: u64| {
        let b = (name.to_string(), at, len);
        at += len;
        b
    };
    let want = vec![
        next("GIF89a", 6),
        next("LSD", 13),
        next("C2PA", c2pa),
        next("21FF", netscape.len() as u64),
        next("21F9", 8),
        next("21FE", 6),
        next("21FF", xmp.len() as u64),
        next("2C", 10),
        next("TBID", 5),
        next("3B", 1),
    ];
    assert_eq!(boxes_of(&written), want);
    assert_eq!(boxes_of(&planned), want);

    // The XMP packet, without its magic trailer, is metadata the hash may exclude.
    let boxes = written.c2pa_boxes().unwrap();
    let item = written.require_item(ItemKind::Xmp).unwrap();
    let extents: Vec<_> = item.extents().map(|e| e.range()).collect();
    assert_eq!(extents.len(), 2);
    assert_eq!(boxes[6].metadata, extents);
}

#[test]
fn box_hash_of_c2pa_rs_sample_matches_its_box_map() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/sample1.gif");
    let Ok(g) = std::fs::read(path) else { return };
    let store = c2pa_store_of_len(100);
    let out = edit(&g, &Updates::new().set_c2pa(store.clone())).unwrap();
    let boxes = boxes_of(&parse(&out).unwrap());

    // c2pa-rs's `test_box_hash_locations` for the same file, whose box map holds an
    // empty C2PA placeholder where the store is written here.
    let c2pa = block(ItemKind::C2pa, &store).len() as u64;
    assert_eq!(boxes.len(), 276);
    assert_eq!(boxes[0], ("GIF89a".into(), 0, 6));
    assert_eq!(boxes[2].0, "C2PA");
    assert_eq!(boxes[2].2, c2pa);
    assert_eq!(boxes[boxes.len() / 2], ("2C".into(), 368494 + c2pa, 778));
    assert_eq!(boxes[275], ("3B".into(), out.len() as u64 - 1, 1));
}

// ── Long images ──────────────────────────────────────────────────────────────

/// An image whose data is sub-blocks of varied sizes (a few of them a full 255),
/// adding up to about `size` bytes.
fn long_image(size: usize) -> Vec<u8> {
    let mut v = vec![IMAGE, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2];
    let mut state = 0x2545_f491u32;
    while v.len() < size {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let n = match state >> 28 {
            0..=5 => 255,
            _ => 1 + (state >> 8) as usize % 255,
        };
        v.push(n as u8);
        v.extend((0..n).map(|i| (i as u32 ^ state) as u8));
    }
    v.push(0);
    v
}

#[test]
fn an_image_longer_than_a_scan_window_is_walked_in_full() {
    let long = long_image(700 * 1024);
    let store = c2pa_store_of_len(300);
    let bytes = gif(
        b"GIF89a",
        &[long, block(ItemKind::C2pa, &store), long_image(1024)],
    );
    // The block after the image is found only if the walk ended exactly at the
    // image's terminator, however the sub-blocks fall across windows.
    assert_eq!(items(&bytes, ItemKind::C2pa), std::slice::from_ref(&store));
    Conformance::new(handler())
        .c2pa(Some(c2pa_store_of_len(600)))
        .check("long image", &bytes);
}

#[test]
fn truncating_a_long_image_anywhere_is_an_error() {
    let bytes = gif(b"GIF89a", &[long_image(600 * 1024)]);
    // Every cut near a window boundary, and a sample of the rest.
    let boundary = SCREEN_END + 256 * 1024;
    let cuts = (boundary - 300..boundary + 300).chain((0..bytes.len()).step_by(9_973));
    for cut in cuts {
        assert!(parse(&bytes[..cut]).is_err(), "cut at {cut} parsed");
    }
    assert!(parse(&bytes).is_ok());
}
