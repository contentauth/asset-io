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

use std::{
    ffi::{c_void, CString},
    ptr,
};

use asset_io::testing::{c2pa_store, jumbf};
use asset_io_c::*;

struct Handle<T>(*mut T);
impl<T> Drop for Handle<T> {
    fn drop(&mut self) {
        assert_eq!(asset_io_free(self.0.cast()), 0);
    }
}
fn owned<T>(p: *mut T) -> Handle<T> {
    assert!(!p.is_null(), "{}", error());
    Handle(p)
}
fn bytes(p: *mut AssetIoBuffer) -> Vec<u8> {
    let mut n = 0;
    let data = asset_io_buffer_data(p, &mut n);
    assert!(!data.is_null());
    unsafe { std::slice::from_raw_parts(data, n).to_vec() }
}
fn error() -> String {
    let p = asset_io_last_error();
    if p.is_null() {
        return String::new();
    }
    let b = bytes(p);
    asset_io_free(p.cast());
    String::from_utf8(b).unwrap()
}
fn registry() -> Handle<AssetIoRegistry> {
    owned(asset_io_registry_new(1))
}
fn format_for(input: &[u8]) -> Option<CString> {
    let is_tiff = input.starts_with(b"II\x2a\0")
        || input.starts_with(b"MM\0\x2a")
        || input.starts_with(b"II\x2b\0")
        || input.starts_with(b"MM\0\x2b");
    is_tiff.then(|| CString::new("tif").unwrap())
}
fn parse(r: &Handle<AssetIoRegistry>, data: &[u8]) -> Handle<AssetIoAsset> {
    let format = format_for(data);
    owned(asset_io_parse_memory(
        r.0,
        format
            .as_ref()
            .map_or(ptr::null(), |format| format.as_ptr()),
        data.as_ptr(),
        data.len(),
    ))
}
fn inspect(a: *mut AssetIoAsset) -> serde_json::Value {
    let s = owned(asset_io_asset_structure(a));
    let b = owned(asset_io_structure_json(s.0));
    serde_json::from_slice(&bytes(b.0)).unwrap()
}
fn fixtures() -> Vec<&'static [u8]> {
    vec![
        #[cfg(feature = "jpeg")]
        &b"\xff\xd8\xff\xd9"[..],
        #[cfg(feature = "png")]
        &b"\x89PNG\r\n\x1a\n\0\0\0\0IEND\xaeB`\x82"[..],
        #[cfg(feature = "tiff")]
        &b"II\x2a\0\x08\0\0\0\0\0\0\0\0\0"[..],
    ]
}

#[test]
#[cfg(feature = "riff")]
fn inspection_uses_contextual_box_names() {
    let r = registry();
    let a = parse(&r, b"RIFF\x10\0\0\0WAVELIST\x04\0\0\0INFO");
    let geometry = inspect(a.0);
    assert_eq!(geometry["segments"][0]["box_name"], "WAVE");
    assert_eq!(geometry["segments"][1]["box_name"], "INFO");
    assert_eq!(
        geometry["segments"][0]["name"]["bytes"],
        serde_json::json!([82, 73, 70, 70])
    );
}

#[test]
fn roundtrip_and_geometry() {
    let r = registry();
    for input in fixtures() {
        let a = parse(&r, input);
        let u = owned(asset_io_updates_new());
        let no_op = owned(asset_io_write_memory(a.0, u.0));
        assert_eq!(bytes(no_op.0), input);
        assert_eq!(
            asset_io_updates_metadata(u.0, 1, 1, b"<xmp/>".as_ptr(), 6),
            0
        );
        let store = c2pa_store(&[]);
        assert_eq!(
            asset_io_updates_metadata(u.0, 2, 1, store.as_ptr(), store.len()),
            0
        );
        let plan = owned(asset_io_plan(a.0, u.0));
        let planned_json = owned(asset_io_structure_json(plan.0));
        let planned: serde_json::Value = serde_json::from_slice(&bytes(planned_json.0)).unwrap();
        let output = owned(asset_io_write_memory(a.0, u.0));
        let b = parse(&r, &bytes(output.0));
        assert_eq!(planned, inspect(b.0));
        let xmp = owned(asset_io_metadata_bytes(b.0, 1));
        assert_eq!(bytes(xmp.0), b"<xmp/>");
        let j = owned(asset_io_metadata_bytes(b.0, 2));
        assert_eq!(bytes(j.0), store);
        let snapshot = inspect(b.0);
        assert_eq!(snapshot["schema"], 1);
        let segments = snapshot["segments"].as_array().unwrap();
        assert!(segments
            .iter()
            .all(|g| g.get("range").is_some() && g.get("extent").is_none()));
        assert!(segments.iter().any(|g| g["kind"] == "metadata"));
        for (i, e) in snapshot["items"].as_array().unwrap().iter().enumerate() {
            let raw = owned(asset_io_item_bytes(b.0, i, 0));
            assert!(!bytes(raw.0).is_empty());
            assert_eq!(e["category"], "metadata");
            assert!(!e["extents"].as_array().unwrap().is_empty());
            assert!(e["relations"].as_array().unwrap().is_empty());
            assert!(e["transfer"]["type"].is_string());
            if e["kind"] == "c2pa" {
                assert_eq!(e["encoding"], "jumbf");
                // Only containers that carry JUMBF of any type record it.
                let ty = asset_io_item_jumbf_type(b.0, i);
                if !ty.is_null() {
                    assert_eq!(bytes(owned(ty).0), asset_io::jumbf::C2PA_STORE_TYPE);
                }
            } else {
                assert_eq!((&e["kind"], &e["encoding"]), (&"xmp".into(), &"xml".into()));
            }
        }
        assert_eq!(asset_io_updates_remove_all(u.0), 0);
        let stripped = owned(asset_io_write_memory(b.0, u.0));
        let stripped = parse(&r, &bytes(stripped.0));
        assert!(inspect(stripped.0)["items"].as_array().unwrap().is_empty());
    }
}

#[test]
fn errors_handles_features_and_lifetimes() {
    let r = registry();
    let formats = owned(asset_io_registry_formats(r.0));
    let f: Vec<String> = serde_json::from_slice(&bytes(formats.0)).unwrap();
    assert_eq!(f.iter().any(|s| s == "jpg"), cfg!(feature = "jpeg"));
    assert_eq!(f.iter().any(|s| s == "png"), cfg!(feature = "png"));
    assert_eq!(f.iter().any(|s| s == "heic"), cfg!(feature = "bmff"));
    assert_eq!(f.iter().any(|s| s == "webp"), cfg!(feature = "riff"));
    assert_eq!(f.iter().any(|s| s == "svg"), cfg!(feature = "svg"));
    assert_eq!(f.iter().any(|s| s == "pdf"), cfg!(feature = "pdf"));
    assert_eq!(f.iter().any(|s| s == "c2pa"), cfg!(feature = "c2pa"));
    let empty = owned(asset_io_registry_new(0));
    let f = owned(asset_io_registry_formats(empty.0));
    assert_eq!(bytes(f.0), b"[]");
    assert!(asset_io_registry_new(3).is_null());
    assert!(error().starts_with("InvalidArgument:"));
    assert!(asset_io_parse_memory(ptr::null_mut(), ptr::null(), ptr::null(), 0).is_null());
    assert!(asset_io_registry_formats(f.0.cast()).is_null());
    assert!(asset_io_parse_memory(r.0, ptr::null(), ptr::null(), 1).is_null());
    assert!(asset_io_parse_memory(r.0, ptr::null(), ptr::null(), 0).is_null());
    let invalid = [255u8, 0];
    assert!(asset_io_parse_memory(r.0, invalid.as_ptr().cast(), ptr::null(), 0).is_null());
    assert!(asset_io_parse_memory(r.0, ptr::null(), ptr::dangling(), usize::MAX).is_null());
    let unsupported = CString::new("not-a-format").unwrap();
    assert!(asset_io_parse_memory(r.0, unsupported.as_ptr(), ptr::null(), 0).is_null());
    assert!(error().starts_with("UnsupportedFormat:"));
    let p = asset_io_updates_new();
    assert_eq!(asset_io_updates_metadata(p, 99, 1, ptr::null(), 0), -1);
    assert_eq!(asset_io_updates_metadata(p, 1, 99, ptr::null(), 0), -1);
    assert_eq!(asset_io_updates_metadata(p, 1, 1, ptr::null(), 1), -1);
    assert_eq!(asset_io_updates_as_update(p), -1);
    assert_eq!(asset_io_free(p.cast()), 0);
    assert_eq!(asset_io_free(p.cast()), -1);
    assert_eq!(asset_io_updates_remove_all(p), -1);
    assert_eq!(asset_io_free(ptr::null_mut()), 0);
    for input in fixtures() {
        let a = parse(&r, input);
        let all = owned(asset_io_read_range(a.0, 0, input.len() as u64));
        assert_eq!(bytes(all.0), input);
        let empty_range = owned(asset_io_read_range(a.0, input.len() as u64, 0));
        assert!(bytes(empty_range.0).is_empty());
        assert!(asset_io_read_range(a.0, 0, input.len() as u64 + 1).is_null());
        assert!(asset_io_read_range(a.0, u64::MAX, 1).is_null());
        let s = owned(asset_io_asset_structure(a.0));
        assert!(asset_io_item_bytes(a.0, usize::MAX, 1).is_null());
        assert!(asset_io_metadata_bytes(a.0, 1).is_null());
        assert!(error().starts_with("NotFound:"));
        drop(a);
        let b = owned(asset_io_structure_json(s.0));
        assert!(!bytes(b.0).is_empty());
    }
}

#[cfg(feature = "c2pa")]
#[test]
fn sidecars_can_be_replaced_and_removed_through_the_c_api() {
    let r = registry();
    let format = CString::new("c2pa").unwrap();
    let input = b"raw sidecar";
    let asset = owned(asset_io_parse_memory(
        r.0,
        format.as_ptr(),
        input.as_ptr(),
        input.len(),
    ));
    let metadata = owned(asset_io_metadata_bytes(asset.0, 2));
    assert_eq!(bytes(metadata.0), input);
    let updates = owned(asset_io_updates_new());
    let replacement = c2pa_store(&[]);
    assert_eq!(
        asset_io_updates_metadata(updates.0, 2, 1, replacement.as_ptr(), replacement.len()),
        0
    );
    let output = owned(asset_io_write_memory(asset.0, updates.0));
    assert_eq!(bytes(output.0), replacement);
    assert_eq!(asset_io_updates_remove_all(updates.0), 0);
    let output = owned(asset_io_write_memory(asset.0, updates.0));
    assert!(bytes(output.0).is_empty());
    let empty = owned(asset_io_parse_memory(r.0, format.as_ptr(), ptr::null(), 0));
    assert!(inspect(empty.0)["items"].as_array().unwrap().is_empty());
}

struct Context {
    input: Vec<u8>,
    output: Vec<u8>,
    fail: bool,
    overread: bool,
    asset: *mut AssetIoAsset,
    reenter: bool,
    reads: usize,
}
extern "C" fn read(ctx: *mut c_void, offset: u64, out: *mut u8, len: usize) -> i64 {
    let c = unsafe { &mut *ctx.cast::<Context>() };
    c.reads += 1;
    if c.fail {
        return -1;
    }
    if c.overread {
        return len as i64 + 1;
    }
    let data = c.input.get(offset as usize..).unwrap_or(&[]);
    let n = len.min(data.len()).min(3);
    unsafe {
        ptr::copy_nonoverlapping(data.as_ptr(), out, n);
    }
    n as i64
}
extern "C" fn chunk(
    ctx: *mut c_void,
    _segment: usize,
    role: u32,
    offset: u64,
    data: *const u8,
    len: usize,
) -> i32 {
    let c = unsafe { &mut *ctx.cast::<Context>() };
    if c.fail {
        return 1;
    }
    if c.reenter {
        // Exclusive borrow on asset must reject reentry rather than aliasing it.
        let p = asset_io_metadata_bytes(c.asset, 1);
        if !p.is_null() {
            return 2;
        }
    }
    if role > 2 || offset != c.output.len() as u64 {
        return 4;
    }
    c.output
        .extend_from_slice(unsafe { std::slice::from_raw_parts(data, len) });
    0
}
#[test]
fn callbacks_short_reads_failures_stream_and_reentry() {
    let r = registry();
    for input in fixtures() {
        let mut c = Context {
            input: input.to_vec(),
            output: vec![],
            fail: false,
            overread: false,
            asset: ptr::null_mut(),
            reenter: false,
            reads: 0,
        };
        let ctx = (&mut c as *mut Context).cast();
        let format = format_for(input);
        let a = owned(asset_io_parse_source(
            r.0,
            format
                .as_ref()
                .map_or(ptr::null(), |format| format.as_ptr()),
            input.len() as u64,
            Some(read),
            ctx,
        ));
        c.asset = a.0;
        assert!(c.reads > 1);
        let u = owned(asset_io_updates_new());
        c.reenter = true;
        assert_eq!(
            asset_io_read_stream(a.0, Some(chunk), ctx),
            0,
            "{}",
            error()
        );
        assert_eq!(c.output, input);
        c.output.clear();
        assert_eq!(
            asset_io_write_stream(a.0, u.0, Some(chunk), ctx),
            0,
            "{}",
            error()
        );
        assert_eq!(c.output, input);
        c.output.clear();
        c.reenter = false;
        assert_eq!(
            asset_io_updates_metadata(u.0, 1, 1, b"<xmp/>".as_ptr(), 6),
            0
        );
        let expected = owned(asset_io_write_memory(a.0, u.0));
        assert_eq!(asset_io_write_stream(a.0, u.0, Some(chunk), ctx), 0);
        assert_eq!(c.output, bytes(expected.0));
        let memory_asset = parse(&r, input);
        c.fail = true;
        assert_eq!(asset_io_read_stream(a.0, Some(chunk), ctx), -1);
        // Reject the output callback independently of failures reading the source.
        assert_eq!(
            asset_io_write_stream(memory_asset.0, u.0, Some(chunk), ctx),
            -1
        );
        assert_eq!(asset_io_write_stream(a.0, u.0, Some(chunk), ctx), -1);
        assert!(asset_io_parse_source(
            r.0,
            format
                .as_ref()
                .map_or(ptr::null(), |format| format.as_ptr()),
            input.len() as u64,
            Some(read),
            ctx
        )
        .is_null());
        c.fail = false;
        c.overread = true;
        assert!(asset_io_parse_source(
            r.0,
            format
                .as_ref()
                .map_or(ptr::null(), |format| format.as_ptr()),
            input.len() as u64,
            Some(read),
            ctx
        )
        .is_null());
        assert!(asset_io_parse_source(r.0, ptr::null(), 0, None, ctx).is_null());
        assert_eq!(asset_io_write_stream(a.0, u.0, None, ctx), -1);
        assert_eq!(asset_io_read_stream(a.0, None, ctx), -1);
        c.overread = false;
        c.input.clear();
        assert!(
            asset_io_parse_source(r.0, ptr::null(), input.len() as u64, Some(read), ctx).is_null()
        );
        assert!(error().contains("ended before known size"));
    }
}

#[test]
fn enabled_container_fixtures_parse() {
    let r = registry();
    let fixtures: &[(&[u8], &str)] = &[
        #[cfg(feature = "jpeg")]
        (
            include_bytes!("../../tests/fixtures/Designer.jpeg"),
            "image/jpeg",
        ),
        #[cfg(feature = "png")]
        (
            include_bytes!("../../tests/fixtures/sample1.png"),
            "image/png",
        ),
        #[cfg(feature = "bmff")]
        (
            include_bytes!("../../tests/fixtures/sample1.heic"),
            "image/heif",
        ),
        #[cfg(feature = "riff")]
        (
            include_bytes!("../../tests/fixtures/sample1.webp"),
            "image/webp",
        ),
        #[cfg(feature = "svg")]
        (
            include_bytes!("../../tests/fixtures/sample1.svg"),
            "image/svg+xml",
        ),
        #[cfg(feature = "pdf")]
        (
            include_bytes!("../../tests/fixtures/pdf_metadata.pdf"),
            "application/pdf",
        ),
    ];
    for (input, media_type) in fixtures {
        let format = CString::new(*media_type).unwrap();
        let asset = asset_io_parse_memory(r.0, format.as_ptr(), input.as_ptr(), input.len());
        assert!(!asset.is_null(), "{media_type}: {}", error());
        let a = owned(asset);
        let geometry = inspect(a.0);
        assert_eq!(geometry["media_type"], *media_type);
        assert_eq!(geometry["size"], input.len() as u64);
        assert!(geometry["segments"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| { s.get("box_name").is_some() }));
    }
}

#[test]
#[cfg(feature = "jpeg")]
fn other_jumbf_is_kept() {
    let r = registry();
    // A JPEG holding JUMBF of another type in one JPEG XT APP11 segment.
    let other = jumbf([2; 16], &[]);
    let mut app11 = b"JP".to_vec();
    app11.extend(7u16.to_be_bytes());
    app11.extend(1u32.to_be_bytes());
    app11.extend(&other);
    let mut jpeg = b"\xff\xd8\xff\xeb".to_vec();
    jpeg.extend(u16::try_from(app11.len() + 2).unwrap().to_be_bytes());
    jpeg.extend(app11);
    jpeg.extend(b"\xff\xd9");
    let a = parse(&r, &jpeg);
    assert!(asset_io_metadata_bytes(a.0, 2).is_null());
    assert!(error().starts_with("NotFound:"));

    let u = owned(asset_io_updates_new());
    let store = c2pa_store(&[]);
    asset_io_updates_metadata(u.0, 2, 1, store.as_ptr(), store.len());
    let b = owned(asset_io_write_memory(a.0, u.0));
    let a = parse(&r, &bytes(b.0));
    let mut kinds: Vec<_> = inspect(a.0)["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap().to_owned())
        .collect();
    kinds.sort();
    assert_eq!(kinds, ["c2pa", "other"]);
    assert_eq!(bytes(owned(asset_io_metadata_bytes(a.0, 2)).0), store);

    let u = owned(asset_io_updates_new());
    asset_io_updates_metadata(u.0, 2, 2, ptr::null(), 0);
    let b = owned(asset_io_write_memory(a.0, u.0));
    let a = parse(&r, &bytes(b.0));
    let items = inspect(a.0)["items"].as_array().unwrap().clone();
    assert_eq!(items.len(), 1);
    assert_eq!(
        (&items[0]["kind"], &items[0]["encoding"]),
        (&"other".into(), &"jumbf".into())
    );
    assert_eq!(bytes(owned(asset_io_item_jumbf_type(a.0, 0)).0), [2; 16]);
    assert_eq!(bytes(owned(asset_io_item_bytes(a.0, 0, 0)).0), other);
}

#[cfg(feature = "svg")]
#[test]
fn item_bytes_are_stored_or_content() {
    let r = registry();
    let format = CString::new("svg").unwrap();
    let input = include_bytes!("../../tests/fixtures/sample1.svg");
    let a = owned(asset_io_parse_memory(
        r.0,
        format.as_ptr(),
        input.as_ptr(),
        input.len(),
    ));
    let u = owned(asset_io_updates_new());
    let store = c2pa_store(&[]);
    assert_eq!(
        asset_io_updates_metadata(u.0, 2, 1, store.as_ptr(), store.len()),
        0
    );
    let out = owned(asset_io_write_memory(a.0, u.0));
    let written = bytes(out.0);
    let b = owned(asset_io_parse_memory(
        r.0,
        format.as_ptr(),
        written.as_ptr(),
        written.len(),
    ));
    let items = inspect(b.0)["items"].as_array().unwrap().clone();
    let i = items.iter().position(|e| e["kind"] == "c2pa").unwrap();
    assert_eq!(items[i]["transfer"], serde_json::json!({"type": "base64"}));
    let stored = owned(asset_io_item_bytes(b.0, i, 0));
    let content = owned(asset_io_item_bytes(b.0, i, 1));
    assert_ne!(bytes(stored.0), store, "stored as base64 text");
    assert_eq!(bytes(content.0), store);
}

/// A write event: absolute offset, segment, role and bytes.
type Event = (u64, usize, u32, Vec<u8>);

/// Drive `op` as a foreign caller would: answer reads from `source`, alternating
/// between filling the borrowed buffer and copying in, and record writes.
/// Returns the final event (DONE, or -1) and the writes.
fn drive(op: *mut AssetIoOp, source: &[u8]) -> (i32, Vec<Event>) {
    let mut writes = Vec::new();
    let mut borrow = true;
    loop {
        match asset_io_op_step(op) {
            ASSET_IO_EVENT_READ => {
                let (mut offset, mut min, mut max) = (0u64, 0usize, 0usize);
                assert_eq!(
                    asset_io_op_read_request(op, &mut offset, &mut min, &mut max),
                    0
                );
                assert!(min <= max);
                let start = (offset as usize).min(source.len());
                let data = &source[start..(start + max).min(source.len())];
                if borrow {
                    let mut capacity = 0;
                    let buf = asset_io_op_read_buffer(op, &mut capacity);
                    assert!(!buf.is_null(), "{}", error());
                    assert_eq!(capacity, max);
                    unsafe { ptr::copy_nonoverlapping(data.as_ptr(), buf, data.len()) };
                    assert_eq!(asset_io_op_read_commit(op, data.len()), 0, "{}", error());
                } else {
                    assert_eq!(
                        asset_io_op_read_supply(op, data.as_ptr(), data.len()),
                        0,
                        "{}",
                        error()
                    );
                }
                borrow = !borrow;
            }
            ASSET_IO_EVENT_WRITE => {
                let (mut len, mut offset, mut segment, mut role) = (0, 0, 0, 0);
                let data =
                    asset_io_op_write_data(op, &mut len, &mut offset, &mut segment, &mut role);
                assert!(!data.is_null(), "{}", error());
                let data = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
                writes.push((offset, segment, role, data));
            }
            ASSET_IO_EVENT_YIELD => {}
            event => return (event, writes),
        }
    }
}

fn finished(op: &Handle<AssetIoOp>, source: &[u8]) -> Vec<Event> {
    let (event, writes) = drive(op.0, source);
    assert_eq!(event, ASSET_IO_EVENT_DONE, "{}", error());
    writes
}

fn structure_json(s: *mut AssetIoStructure) -> serde_json::Value {
    let json = owned(asset_io_structure_json(s));
    serde_json::from_slice(&bytes(json.0)).unwrap()
}

extern "C" fn record(
    ctx: *mut c_void,
    segment: usize,
    role: u32,
    offset: u64,
    data: *const u8,
    len: usize,
) -> i32 {
    let events = unsafe { &mut *ctx.cast::<Vec<Event>>() };
    let data = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
    events.push((offset, segment, role, data));
    0
}

/// Concatenate sequential writes, checking they start at zero with no gaps.
fn sequential(writes: &[Event]) -> Vec<u8> {
    let mut out = Vec::new();
    for (offset, _, _, data) in writes {
        assert_eq!(*offset, out.len() as u64);
        out.extend_from_slice(data);
    }
    out
}

#[test]
fn caller_driven_operations_match_the_callback_api() {
    let r = registry();
    for input in fixtures() {
        let format = format_for(input);
        let format_ptr = format.as_ref().map_or(ptr::null(), |f| f.as_ptr());
        let a = parse(&r, input);

        let parse_op = owned(asset_io_op_parse(r.0, format_ptr, input.len() as u64));
        assert!(finished(&parse_op, input).is_empty());
        let s = owned(asset_io_op_take_structure(parse_op.0));
        assert_eq!(structure_json(s.0), inspect(a.0));
        // A result is taken once.
        assert!(asset_io_op_take_structure(parse_op.0).is_null());

        let u = owned(asset_io_updates_new());
        assert_eq!(
            asset_io_updates_metadata(u.0, 1, 1, b"<xmp/>".as_ptr(), 6),
            0
        );
        let store = c2pa_store(&[&[1; 32]]);
        assert_eq!(
            asset_io_updates_metadata(u.0, 2, 1, store.as_ptr(), store.len()),
            0
        );

        let plan_op = owned(asset_io_op_plan(s.0, u.0));
        assert!(finished(&plan_op, input).is_empty());
        let planned = owned(asset_io_op_take_structure(plan_op.0));
        let callback_plan = owned(asset_io_plan(a.0, u.0));
        assert_eq!(structure_json(planned.0), structure_json(callback_plan.0));

        let write_op = owned(asset_io_op_write(s.0, u.0));
        let writes = finished(&write_op, input);
        let mut expected: Vec<Event> = Vec::new();
        let ctx = (&mut expected as *mut Vec<Event>).cast();
        assert_eq!(asset_io_write_stream(a.0, u.0, Some(record), ctx), 0);
        // The same bytes, split and tagged as the callback sees them.
        assert_eq!(writes, expected);
        let output = sequential(&writes);
        let written = owned(asset_io_op_take_structure(write_op.0));
        let reparsed = parse(&r, &output);
        assert_eq!(structure_json(written.0), inspect(reparsed.0));

        let store_op = owned(asset_io_op_c2pa_store(written.0));
        assert!(finished(&store_op, &output).is_empty());
        assert_eq!(bytes(owned(asset_io_op_take_buffer(store_op.0)).0), store);

        let items = inspect(reparsed.0)["items"].as_array().unwrap().clone();
        let xmp = items.iter().position(|i| i["kind"] == "xmp").unwrap();
        let item_op = owned(asset_io_op_item_bytes(written.0, xmp, 1));
        finished(&item_op, &output);
        assert_eq!(
            bytes(owned(asset_io_op_take_buffer(item_op.0)).0),
            bytes(owned(asset_io_item_bytes(reparsed.0, xmp, 1)).0)
        );

        // The source parse has no C2PA store.
        let none_op = owned(asset_io_op_c2pa_store(s.0));
        finished(&none_op, input);
        assert!(asset_io_op_take_buffer(none_op.0).is_null());
        assert!(error().starts_with("NotFound"), "{}", error());
    }
}

#[cfg(feature = "png")]
#[test]
fn a_placeholder_is_patched_in_place_from_caller_driven_writes() {
    let r = registry();
    let input = &b"\x89PNG\r\n\x1a\n\0\0\0\0IEND\xaeB`\x82"[..];
    let s = {
        let op = owned(asset_io_op_parse(r.0, ptr::null(), input.len() as u64));
        finished(&op, input);
        owned(asset_io_op_take_structure(op.0))
    };
    let placeholder = c2pa_store(&[&[0; 64]]);
    let signed = c2pa_store(&[&[7; 64]]);
    let u = owned(asset_io_updates_new());
    assert_eq!(
        asset_io_updates_metadata(u.0, 2, 1, placeholder.as_ptr(), placeholder.len()),
        0
    );
    let write = owned(asset_io_op_write(s.0, u.0));
    let output = sequential(&finished(&write, input));
    let written = owned(asset_io_op_take_structure(write.0));

    // A store of the wrong size fails before any write.
    let short = owned(asset_io_op_patch_c2pa(
        written.0,
        signed.as_ptr(),
        signed.len() - 1,
    ));
    let (event, writes) = drive(short.0, &output);
    assert_eq!(event, -1);
    assert!(writes.is_empty());
    assert!(error().starts_with("InvalidFormat"), "{}", error());

    let patch = owned(asset_io_op_patch_c2pa(
        written.0,
        signed.as_ptr(),
        signed.len(),
    ));
    let writes = finished(&patch, &output);
    // The store, then the chunk's CRC: both inside the store's chunk.
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0].2, 1);
    assert_eq!(writes[1].2, 2);
    assert_eq!(writes[0].1, writes[1].1);
    let mut patched_output = output.clone();
    for (offset, _, _, data) in &writes {
        let at = *offset as usize;
        patched_output[at..at + data.len()].copy_from_slice(data);
    }
    let patched = parse(&r, &patched_output);
    assert_eq!(
        bytes(owned(asset_io_metadata_bytes(patched.0, 2)).0),
        signed
    );
    // Byte for byte what the core's blocking patch writes, CRC included.
    let mut expected = std::io::Cursor::new(output.clone());
    asset_io::Asset::open(std::io::Cursor::new(&output), Some("png"))
        .unwrap()
        .structure()
        .patch_c2pa_store(&mut expected, &signed)
        .unwrap();
    assert_eq!(patched_output, expected.into_inner());
    assert_ne!(patched_output, output);
}

#[cfg(feature = "png")]
#[test]
fn operations_enforce_their_protocol() {
    let r = registry();
    let input = &b"\x89PNG\r\n\x1a\n\0\0\0\0IEND\xaeB`\x82"[..];
    let op = owned(asset_io_op_parse(r.0, ptr::null(), input.len() as u64));
    // Nothing to read or write yet, and no result.
    assert_eq!(asset_io_op_read_commit(op.0, 0), -1);
    let mut len = 0;
    assert!(asset_io_op_write_data(
        op.0,
        &mut len,
        ptr::null_mut(),
        ptr::null_mut(),
        ptr::null_mut()
    )
    .is_null());
    assert!(asset_io_op_take_structure(op.0).is_null());
    assert!(error().contains("not finished"), "{}", error());

    assert_eq!(asset_io_op_step(op.0), ASSET_IO_EVENT_READ);
    // Stepping with a read pending is refused, and the read stays pending.
    assert_eq!(asset_io_op_step(op.0), -1);
    assert!(error().contains("pending read"), "{}", error());
    let mut max = 0;
    assert_eq!(
        asset_io_op_read_request(op.0, ptr::null_mut(), ptr::null_mut(), &mut max),
        0
    );
    // Committing without borrowing the buffer, or more than was asked, fails.
    assert_eq!(asset_io_op_read_commit(op.0, 0), -1);
    let too_much = vec![0u8; max + 1];
    assert_eq!(
        asset_io_op_read_supply(op.0, too_much.as_ptr(), too_much.len()),
        -1
    );
    // A source that ends early fails the operation, for good.
    assert_eq!(asset_io_op_read_supply(op.0, input.as_ptr(), 4), 0);
    assert_eq!(asset_io_op_step(op.0), -1);
    assert!(error().starts_with("Io"), "{}", error());
    assert_eq!(asset_io_op_step(op.0), -1);
    assert!(error().contains("already failed"), "{}", error());

    // Updates shared by an operation cannot change until it has planned.
    let s = {
        let op = owned(asset_io_op_parse(r.0, ptr::null(), input.len() as u64));
        finished(&op, input);
        owned(asset_io_op_take_structure(op.0))
    };
    let u = owned(asset_io_updates_new());
    let write = owned(asset_io_op_write(s.0, u.0));
    assert_eq!(asset_io_updates_remove_all(u.0), -1);
    assert!(error().starts_with("InUse"), "{}", error());
    // Answer reads until planning has released the updates: the read pending
    // then is the execution's, which must be filled exactly.
    loop {
        assert_eq!(
            asset_io_op_step(write.0),
            ASSET_IO_EVENT_READ,
            "{}",
            error()
        );
        if asset_io_updates_remove_all(u.0) == 0 {
            break;
        }
        let (mut offset, mut max) = (0u64, 0usize);
        asset_io_op_read_request(write.0, &mut offset, ptr::null_mut(), &mut max);
        let start = offset as usize;
        let data = &input[start..(start + max).min(input.len())];
        assert_eq!(
            asset_io_op_read_supply(write.0, data.as_ptr(), data.len()),
            0
        );
    }
    let (mut min, mut wanted) = (0, 0);
    asset_io_op_read_request(write.0, ptr::null_mut(), &mut min, &mut wanted);
    assert_eq!(min, wanted);
    let mut capacity = 0;
    assert!(!asset_io_op_read_buffer(write.0, &mut capacity).is_null());
    assert_eq!(capacity, wanted);
    assert_eq!(asset_io_op_read_commit(write.0, wanted - 1), -1);
    assert!(error().starts_with("Io"), "{}", error());
    assert_eq!(asset_io_op_step(write.0), -1);
}

#[test]
fn a_host_failure_ends_an_operation_with_its_message() {
    let r = registry();
    let op = owned(asset_io_op_parse(r.0, ptr::null(), 4));
    assert_eq!(asset_io_op_step(op.0), ASSET_IO_EVENT_READ);
    let message = CString::new("disk unplugged").unwrap();
    assert_eq!(asset_io_op_fail(op.0, message.as_ptr()), 0, "{}", error());
    // The read is gone, and every later call reports the host's error.
    assert_eq!(
        asset_io_op_read_request(op.0, ptr::null_mut(), ptr::null_mut(), ptr::null_mut()),
        -1
    );
    for _ in 0..2 {
        assert_eq!(asset_io_op_step(op.0), -1);
        let e = error();
        assert!(e.starts_with("Io") && e.contains("disk unplugged"), "{e}");
    }
    assert!(asset_io_op_take_structure(op.0).is_null());
    assert!(error().contains("disk unplugged"), "{}", error());
    // Reporting a failure twice, or without a message, is misuse.
    assert_eq!(asset_io_op_fail(op.0, message.as_ptr()), -1);
    assert!(error().contains("already failed"), "{}", error());
    assert_eq!(asset_io_op_fail(op.0, ptr::null()), -1);
}

#[test]
fn operations_outlive_the_handles_and_inputs_they_were_made_from() {
    let placeholder = c2pa_store(&[&[0; 64]]);
    let signed = c2pa_store(&[&[7; 64]]);
    for input in fixtures() {
        // The registry and format string are released before parsing runs.
        let format = format_for(input);
        let r = asset_io_registry_new(1);
        let parse_op = owned(asset_io_op_parse(
            r,
            format.as_ref().map_or(ptr::null(), |f| f.as_ptr()),
            input.len() as u64,
        ));
        drop(format);
        assert_eq!(asset_io_free(r.cast()), 0);
        finished(&parse_op, input);
        let s = asset_io_op_take_structure(parse_op.0);
        assert!(!s.is_null(), "{}", error());

        // So are the structure and the updates, before the write runs.
        let u = asset_io_updates_new();
        assert_eq!(
            asset_io_updates_metadata(u, 2, 1, placeholder.as_ptr(), placeholder.len()),
            0
        );
        let write_op = owned(asset_io_op_write(s, u));
        assert_eq!(asset_io_free(u.cast()), 0);
        assert_eq!(asset_io_free(s.cast()), 0);
        let mut output = sequential(&finished(&write_op, input));
        let written = owned(asset_io_op_take_structure(write_op.0));

        // And the store a patch was given.
        let store = signed.clone();
        let patch_op = owned(asset_io_op_patch_c2pa(
            written.0,
            store.as_ptr(),
            store.len(),
        ));
        drop(store);
        for (offset, _, _, data) in finished(&patch_op, &output) {
            let at = offset as usize;
            output[at..at + data.len()].copy_from_slice(&data);
        }
        let patched = parse(&registry(), &output);
        assert_eq!(
            bytes(owned(asset_io_metadata_bytes(patched.0, 2)).0),
            signed
        );
    }
}
