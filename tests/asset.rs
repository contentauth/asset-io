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

//! `Asset`: a parsed structure together with the blocking stream it describes.
#![cfg(all(feature = "jpeg", feature = "png", feature = "svg"))]

use std::{io::Cursor, rc::Rc, sync::Arc};

use asset_io::{
    execute::Action,
    task::{Progress, Task},
    testing::c2pa_store,
    Asset, Chunk, Error, HandlerRegistry, ItemKind, NullSink, Result, Structure, Updates,
};

const JPEG: &[u8] = &[0xff, 0xd8, 0xff, 0xd9];
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\0IEND\xae\x42\x60\x82";
const SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg"></svg>"#;

fn drive<T>(mut task: Task<'_, T>, source: &[u8]) -> Result<T> {
    loop {
        match task.resume()? {
            Progress::Read(mut req) => {
                let start = (req.offset() as usize).min(source.len());
                let end = (start + req.window_len()).min(source.len());
                let buf = req.buffer();
                buf.clear();
                buf.extend_from_slice(&source[start..end]);
            }
            Progress::Yield => {}
            Progress::Done(value) => return Ok(value),
            _ => unreachable!("unknown task progress"),
        }
    }
}

#[test]
fn source_free_and_opaque_assets_support_caller_driven_reads_and_writes() {
    fn assert_send<T: Send>(_: &T) {}

    for (format, input) in [("jpg", JPEG), ("png", PNG), ("svg", SVG)] {
        let registry = HandlerRegistry::builtin();
        let source_free = drive(
            Asset::open_with_task(&registry, input.len() as u64, Some(format)),
            input,
        )
        .unwrap();
        let updates = Updates::new().set_c2pa(c2pa_store(&[&[7; 64]]));
        let plan = drive(source_free.write_plan_task(&updates), input).unwrap();
        let mut execution = plan.start();
        let mut bytes = Vec::new();
        loop {
            match execution.step(&mut NullSink).unwrap() {
                Action::Read { offset, buf } => {
                    let start = offset as usize;
                    buf.copy_from_slice(&input[start..start + buf.len()]);
                }
                Action::Write(data) => bytes.extend_from_slice(data),
                Action::Done => break,
                _ => unreachable!("unknown execution action"),
            }
        }
        drop(execution);
        let output = Asset::from_structure(plan.into_structure());
        let reparsed = drive(Asset::open_task(bytes.len() as u64, Some(format)), &bytes).unwrap();
        assert_eq!(output.segments(), reparsed.segments());

        // A foreign source identifier need not be Send, Sync, or implement I/O.
        let identity = Rc::new(String::from("foreign source"));
        let mut opaque = output.with_source(Rc::clone(&identity));
        let item = opaque.c2pa_item().unwrap().unwrap();
        let content = opaque.read_content_task(item);
        assert_send(&content);
        assert_eq!(drive(content, &bytes).unwrap(), c2pa_store(&[&[7; 64]]));
        assert_eq!(
            drive(opaque.read_item_task(item), &bytes).unwrap(),
            opaque
                .structure()
                .slice_item(&bytes, item)
                .unwrap()
                .as_ref()
        );
        assert_eq!(
            drive(opaque.c2pa_store_task(), &bytes).unwrap(),
            reparsed
                .c2pa_store_task()
                .run(&mut Cursor::new(&bytes))
                .unwrap()
        );
        let (structure, source) = opaque.split_mut();
        assert!(Rc::ptr_eq(source, &identity));
        assert_eq!(structure.total_size(), bytes.len() as u64);
    }
}

#[test]
fn caller_driven_assets_report_registry_and_short_source_errors() {
    let registry = HandlerRegistry::new();
    assert!(matches!(
        drive(
            Asset::open_with_task(&registry, JPEG.len() as u64, None),
            JPEG
        ),
        Err(Error::UnsupportedFormat)
    ));
    assert!(matches!(
        drive(Asset::open_task(JPEG.len() as u64, None), &JPEG[..2]),
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof
    ));

    let source_free = drive(Asset::open_task(JPEG.len() as u64, None), JPEG).unwrap();
    let mut blocking = source_free.with_source(Cursor::new(JPEG));
    let (structure, source) = blocking.split_mut();
    assert_eq!(structure.c2pa_store(source).unwrap(), None);
    assert_eq!(blocking.c2pa_store().unwrap(), None);
}

#[test]
fn reads_match_the_structure_api_and_geometry_is_available_directly() {
    let registry = HandlerRegistry::builtin();
    let xmp = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"/>"#.to_vec();
    let mut bytes = Vec::new();
    Asset::open(Cursor::new(PNG), Some("png"))
        .unwrap()
        .write(
            &mut bytes,
            &Updates::new().set_xmp(xmp.clone()),
            &mut NullSink,
        )
        .unwrap();

    let asset = Asset::open(Cursor::new(&bytes), None).unwrap();
    let mut src = Cursor::new(&bytes);
    let structure = Structure::parse(&registry, &mut src, None).unwrap();

    // Geometry comes from the structure through Deref.
    assert_eq!(asset.container_id(), "png");
    assert_eq!(asset.total_size(), bytes.len() as u64);
    assert_eq!(asset.segments(), structure.segments());
    let item = asset.require_item(ItemKind::Xmp).unwrap();

    assert_eq!(asset.xmp().unwrap(), Some(xmp.clone()));
    assert_eq!(asset.read_content(item).unwrap(), xmp);
    assert_eq!(
        asset.read_item(item).unwrap(),
        structure
            .read_item(&mut src, structure.require_item(ItemKind::Xmp).unwrap())
            .unwrap()
    );
    let first = item.extents().next().unwrap().range();
    assert_eq!(
        asset.read_range(first).unwrap(),
        &bytes[first.offset() as usize..first.end() as usize]
    );
    let mut seen = Vec::new();
    asset
        .read(&mut |chunk: Chunk<'_>| {
            seen.extend_from_slice(chunk.data);
            Ok(())
        })
        .unwrap();
    assert_eq!(seen, bytes);
    let mut nodes = 0;
    asset
        .walk(|_| {
            nodes += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(nodes, asset.segments().len());
    assert_eq!(
        asset.plan(&Updates::new()).unwrap().total_size(),
        bytes.len() as u64
    );
}

/// The C2PA embedding flow: write a placeholder store, find it in the output's
/// structure without parsing the output again, and fill it in place.
#[test]
fn a_placeholder_is_found_and_filled_in_the_written_output() {
    for (format, input) in [("jpg", JPEG), ("png", PNG), ("svg", SVG)] {
        let placeholder = c2pa_store(&[&[0; 64]]);
        let signed = c2pa_store(&[&[7; 64]]);
        assert_eq!(placeholder.len(), signed.len());

        let asset = Asset::open(Cursor::new(input), Some(format)).unwrap();
        let mut out = Cursor::new(Vec::new());
        let written = asset
            .write(
                &mut out,
                &Updates::new().set_c2pa(placeholder.clone()),
                &mut NullSink,
            )
            .unwrap();

        let output = Asset::from_parts(written, out);
        let item = output.c2pa_item().unwrap().unwrap();
        assert!(!output.c2pa_data_hash_exclusions(item).unwrap().is_empty());
        assert_eq!(output.read_content(item).unwrap(), placeholder);
        // Three bytes short changes the stored length even through SVG's base64.
        assert!(
            matches!(
                output.patch_exact(item, &signed[3..]),
                Err(Error::InvalidFormat(_))
            ),
            "{format}"
        );
        output.patch_exact(item, &signed).unwrap();

        let bytes = output.into_source().into_inner();
        let reparsed = Asset::open(Cursor::new(&bytes), Some(format)).unwrap();
        assert_eq!(reparsed.c2pa_store().unwrap(), Some(signed), "{format}");
    }
}

#[test]
fn borrowed_and_owned_sources_behave_the_same() {
    let mut file = Cursor::new(JPEG.to_vec());
    {
        let mut borrowed = Asset::open(&mut file, None).unwrap();
        assert_eq!(borrowed.container_id(), "jpeg");
        assert_eq!(borrowed.c2pa_store().unwrap(), None);
        borrowed.source_mut().set_position(0);
    }
    // The borrow has ended; the caller still owns the stream.
    file.set_position(2);
    let owned = Asset::open(file, None).unwrap();
    assert_eq!(owned.total_size(), JPEG.len() as u64);
    let (structure, source) = owned.into_parts();
    assert_eq!(structure.total_size(), source.get_ref().len() as u64);
}

#[test]
fn opening_reports_format_selection_and_parse_errors() {
    assert_eq!(
        Asset::open(Cursor::new(JPEG), Some("unknown"))
            .unwrap()
            .container_id(),
        "jpeg"
    );
    assert_eq!(
        Asset::open(Cursor::new(JPEG), Some("png"))
            .unwrap()
            .container_id(),
        "jpeg"
    );
    // SVG has no detector: it needs an explicit format.
    assert!(matches!(
        Asset::open(Cursor::new(SVG), None),
        Err(Error::UnsupportedFormat)
    ));
    assert!(Asset::open(Cursor::new(SVG), Some("svg")).is_ok());
    assert!(Asset::open(Cursor::new(&JPEG[..2]), Some("jpg")).is_err());
}

/// `open` uses the built-in handlers; `open_with` uses exactly the registry given.
#[test]
fn open_uses_the_builtins_and_open_with_the_given_registry() {
    let builtin = HandlerRegistry::builtin();
    let opened = Asset::open(Cursor::new(PNG), None).unwrap();
    let with = Asset::open_with(&builtin, Cursor::new(PNG), None).unwrap();
    assert_eq!(opened.segments(), with.segments());
    assert_eq!(opened.container_id(), "png");

    let empty = HandlerRegistry::new();
    assert!(matches!(
        Asset::open_with(&empty, Cursor::new(PNG), None),
        Err(Error::UnsupportedFormat)
    ));
    let only_jpeg =
        HandlerRegistry::new().with_handlers([Arc::clone(builtin.handler("jpg").unwrap())]);
    assert!(Asset::open_with(&only_jpeg, Cursor::new(JPEG), None).is_ok());
    assert!(matches!(
        Asset::open_with(&only_jpeg, Cursor::new(PNG), Some("png")),
        Err(Error::UnsupportedFormat)
    ));
}

#[test]
fn shared_assets_drive_tasks_in_parallel_and_reject_concurrent_blocking_calls() {
    fn assert_sync<T: Sync>() {}
    assert_sync::<Asset>();
    assert_sync::<Asset<std::fs::File>>();

    let store = c2pa_store(&[&[7; 64]]);
    let mut bytes = Vec::new();
    Asset::open(Cursor::new(PNG), None)
        .unwrap()
        .write(
            &mut bytes,
            &Updates::new().set_c2pa(store.clone()),
            &mut NullSink,
        )
        .unwrap();

    // One source-free asset shared by several threads, each with its own source.
    let shared = Arc::new(drive(Asset::open_task(bytes.len() as u64, None), &bytes).unwrap());
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let (asset, bytes) = (Arc::clone(&shared), &bytes);
                scope.spawn(move || drive(asset.c2pa_store_task(), bytes).unwrap())
            })
            .collect();
        for worker in workers {
            assert_eq!(worker.join().unwrap(), Some(store.clone()));
        }
    });

    // A blocking call from another thread while one runs fails instead of waiting.
    let blocking = Asset::open(Cursor::new(&bytes), None).unwrap();
    let mut other = None;
    blocking
        .read(&mut |_: Chunk<'_>| {
            other.get_or_insert_with(|| {
                std::thread::scope(|scope| {
                    scope
                        .spawn(|| blocking.c2pa_store().map(|_| ()))
                        .join()
                        .unwrap()
                })
            });
            Ok(())
        })
        .unwrap();
    assert!(matches!(other, Some(Err(Error::Io(_)))));
    assert_eq!(blocking.c2pa_store().unwrap(), Some(store));
}

#[test]
fn an_asset_stays_usable_after_a_sink_panics() {
    let asset = Asset::open(Cursor::new(JPEG), None).unwrap();
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        asset.read(&mut |_: Chunk<'_>| std::panic::resume_unwind(Box::new(())))
    }));
    assert!(unwound.is_err());
    assert_eq!(asset.c2pa_store().unwrap(), None);
    assert_eq!(asset.into_source().into_inner(), JPEG);
}

#[test]
fn calling_back_into_the_asset_from_a_sink_is_an_error_not_a_panic() {
    let asset = Asset::open(Cursor::new(JPEG), None).unwrap();
    let mut inner = None;
    let result = asset.read(&mut |_: Chunk<'_>| {
        inner.get_or_insert_with(|| asset.c2pa_store().map(|_| ()));
        Ok(())
    });
    result.unwrap();
    assert!(matches!(inner, Some(Err(Error::Io(_)))));
    // The outer call has finished, so the asset is usable again.
    assert_eq!(asset.c2pa_store().unwrap(), None);
}
