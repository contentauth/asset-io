// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

#![cfg(feature = "bmff")]

use std::io::Cursor;

use asset_io::{
    containers::bmff::{self, sample_tables, sample_tables_async, BmffUpdates, SampleTables},
    task::{Progress, Task},
    ByteRange, Error, HandlerRegistry, NullSink, Result, Structure, Updates,
};

const MEDIA: u64 = 28;

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    out.extend(kind);
    out.extend(body);
    out
}

fn full(kind: &[u8; 4], version: u8, body: &[u8]) -> Vec<u8> {
    boxed(kind, &[&[version, 0, 0, 0], body].concat())
}

fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_be_bytes()).collect()
}

fn track(
    id: u32,
    runs: &[[u32; 3]],
    offsets: &[u64],
    sizes: &[u32],
    fixed: Option<u32>,
    wide: bool,
    version: u8,
) -> Vec<u8> {
    let mut tkhd = vec![0; if version == 1 { 92 } else { 80 }];
    let id_at = if version == 1 { 16 } else { 8 };
    tkhd[id_at..id_at + 4].copy_from_slice(&id.to_be_bytes());
    let mut stsc = words(&[runs.len() as u32]);
    for run in runs {
        stsc.extend(words(run));
    }
    let mut offsets_body = words(&[offsets.len() as u32]);
    for &offset in offsets {
        if wide {
            offsets_body.extend(offset.to_be_bytes());
        } else {
            offsets_body.extend((offset as u32).to_be_bytes());
        }
    }
    let mut stsz = words(&[fixed.unwrap_or(0), sizes.len() as u32]);
    if fixed.is_none() {
        stsz.extend(words(sizes));
    }
    let tables = [
        full(b"stsc", 0, &stsc),
        full(if wide { b"co64" } else { b"stco" }, 0, &offsets_body),
        full(b"stsz", 0, &stsz),
    ]
    .concat();
    boxed(
        b"trak",
        &[
            full(b"tkhd", version, &tkhd),
            boxed(b"mdia", &boxed(b"minf", &boxed(b"stbl", &tables))),
        ]
        .concat(),
    )
}

fn movie(tracks: &[Vec<u8>]) -> Vec<u8> {
    [
        boxed(b"ftyp", b"isom\0\0\0\0isom"),
        boxed(b"mdat", &[7; 64]),
        boxed(b"moov", &tracks.concat()),
    ]
    .concat()
}

fn parse(data: &[u8]) -> Result<Structure> {
    Structure::parse(&HandlerRegistry::builtin(), &mut Cursor::new(data), None)
}

fn tables(data: &[u8]) -> Result<SampleTables> {
    sample_tables(&parse(data)?, &mut Cursor::new(data))
}

fn sample_track(runs: &[[u32; 3]], offsets: &[u64], sizes: &[u32]) -> Vec<u8> {
    track(7, runs, offsets, sizes, None, false, 0)
}

fn field<'a>(data: &'a mut [u8], kind: &[u8; 4], offset: usize) -> &'a mut [u8] {
    let at = data.windows(4).position(|w| w == kind).unwrap() + 8 + offset;
    &mut data[at..at + 4]
}

#[test]
fn variable_and_fixed_samples_across_runs_and_offset_widths() {
    for wide in [false, true] {
        for version in [0, 1] {
            for fixed in [None, Some(2)] {
                let sizes = [2, 3, 4, 5, 6];
                let bytes = movie(&[track(
                    7,
                    &[[1, 2, 1], [3, 1, 1]],
                    &[MEDIA, MEDIA + 16, MEDIA + 32],
                    &sizes,
                    fixed,
                    wide,
                    version,
                )]);
                let tables = tables(&bytes).unwrap();
                assert_eq!(tables.tracks().len(), 1);
                assert!(tables.track(8).is_none());
                let track = tables.track(7).unwrap();
                assert_eq!(track.id(), 7);
                assert_eq!(track.sample_count(), 5);
                let offsets = [MEDIA, MEDIA + 16, MEDIA + 32];
                let mut expected = Vec::new();
                let mut sample = 0;
                let mut chunks = Vec::new();
                for (i, &offset) in offsets.iter().enumerate() {
                    let mut at = offset;
                    for _ in 0..if i == 2 { 1 } else { 2 } {
                        let len = u64::from(fixed.unwrap_or(sizes[sample]));
                        sample += 1;
                        assert_eq!(track.chunk_of(sample as u32).unwrap(), Some(i as u32 + 1));
                        expected.push(ByteRange::new(at, len).unwrap());
                        at += len;
                    }
                    chunks.push((i as u32 + 1, ByteRange::new(offset, at - offset).unwrap()));
                }
                for (i, range) in expected.iter().enumerate() {
                    assert_eq!(track.sample_range(i as u32 + 1).unwrap(), Some(*range));
                }
                assert_eq!(
                    track
                        .chunk_ranges(3)
                        .unwrap()
                        .into_iter()
                        .collect::<Vec<_>>(),
                    chunks
                );
                assert!(matches!(
                    track.chunk_ranges(2),
                    Err(Error::LimitExceeded {
                        what: "BMFF chunks",
                        limit: 2
                    })
                ));
                for sample in [0, 6] {
                    assert_eq!(track.chunk_of(sample).unwrap(), None);
                    assert_eq!(track.sample_range(sample).unwrap(), None);
                }
            }
        }
    }
}

#[test]
fn async_tables_span_multiple_read_windows() {
    let sizes = vec![0; (64 << 10) / 4 + 1];
    let bytes = movie(&[sample_track(
        &[[1, sizes.len() as u32, 1]],
        &[MEDIA],
        &sizes,
    )]);
    let structure = parse(&bytes).unwrap();
    let mut task = Task::new(bytes.len() as u64, |mut io| async move {
        sample_tables_async(&structure, &mut io).await
    });
    let tables = loop {
        match task.resume().unwrap() {
            Progress::Read(mut request) => {
                let at = request.offset() as usize;
                let len = request.min_len();
                let buffer = request.buffer();
                buffer.clear();
                buffer.extend_from_slice(&bytes[at..at + len]);
            }
            Progress::Done(tables) => break tables,
            Progress::Yield => {}
            _ => unreachable!(),
        }
    };
    let track = tables.track(7).unwrap();
    assert_eq!(track.sample_count(), sizes.len() as u32);
    assert_eq!(
        track.sample_range(sizes.len() as u32).unwrap(),
        Some(ByteRange::new(MEDIA, 0).unwrap())
    );
    assert_eq!(track.chunk_ranges(1).unwrap()[&1].len(), 0);
}

#[test]
fn malformed_stsc_entries_are_rejected() {
    for runs in [
        vec![[0, 1, 1]],
        vec![[2, 1, 1]],
        vec![[1, 0, 1]],
        vec![[1, 1, 0]],
        vec![[1, 1, 1], [1, 1, 1]],
        vec![[1, 1, 1], [3, 1, 1], [2, 1, 1]],
        vec![[1, u32::MAX, 1], [3, 1, 1]],
    ] {
        let bytes = movie(&[sample_track(&runs, &[MEDIA; 3], &[1; 3])]);
        assert!(
            matches!(tables(&bytes), Err(Error::InvalidFormat(_))),
            "{runs:?}"
        );
    }
}

#[test]
fn chunk_and_sample_counts_must_agree() {
    for (runs, offsets, sizes) in [
        (vec![], vec![MEDIA], vec![1]),
        (vec![[1, 1, 1]], vec![], vec![1]),
        (vec![[1, 1, 1], [3, 1, 1]], vec![MEDIA; 2], vec![1; 2]),
        (vec![[1, 2, 1]], vec![MEDIA], vec![1]),
        (vec![[1, 1, 1]], vec![MEDIA], vec![1; 2]),
    ] {
        let bytes = movie(&[sample_track(&runs, &offsets, &sizes)]);
        assert!(matches!(tables(&bytes), Err(Error::InvalidFormat(_))));
    }
    let bytes = movie(&[sample_track(&[], &[], &[])]);
    let tables = tables(&bytes).unwrap();
    let track = tables.track(7).unwrap();
    assert_eq!(track.sample_count(), 0);
    assert_eq!(track.sample_range(1).unwrap(), None);
    assert!(track.chunk_ranges(0).unwrap().is_empty());
}

#[test]
fn truncated_tables_and_unknown_versions_are_rejected() {
    let bytes = movie(&[sample_track(&[[1, 1, 1]], &[MEDIA], &[1])]);
    for kind in [b"stsc", b"stco", b"stsz"] {
        let mut bad = bytes.clone();
        field(&mut bad, kind, if kind == b"stsz" { 4 } else { 0 })
            .copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(matches!(tables(&bad), Err(Error::InvalidFormat(_))));
    }
    for (wide, kind, version) in [
        (false, b"stsc", 1),
        (false, b"stco", 1),
        (false, b"stsz", 1),
        (false, b"tkhd", 2),
        (true, b"co64", 1),
    ] {
        let mut bad = movie(&[track(7, &[[1, 1, 1]], &[MEDIA], &[1], None, wide, 0)]);
        let at = bad.windows(4).position(|w| w == kind).unwrap() + 4;
        bad[at] = version;
        assert!(matches!(tables(&bad), Err(Error::InvalidFormat(_))));
    }
    for end in 0..bytes.len() {
        let _ = tables(&bytes[..end]);
    }
}

#[test]
fn duplicate_tracks_and_table_boxes_are_rejected() {
    let track = sample_track(&[[1, 1, 1]], &[MEDIA], &[1]);
    assert!(matches!(
        tables(&movie(&[track.clone(), track])),
        Err(Error::InvalidFormat(_))
    ));
    for replacement in [b"stsc", b"stco", b"tkhd", b"mdia", b"minf", b"stbl"] {
        let original = match replacement {
            b"tkhd" => full(b"tkhd", 0, &[0; 80]),
            b"mdia" | b"minf" | b"stbl" => boxed(replacement, &[]),
            _ => full(replacement, 0, &words(&[0])),
        };
        let content = [
            full(b"tkhd", 0, &[0; 80]),
            boxed(
                b"mdia",
                &boxed(
                    b"minf",
                    &boxed(
                        b"stbl",
                        &[
                            full(b"stsc", 0, &words(&[0])),
                            full(b"stco", 0, &words(&[0])),
                            full(b"stsz", 0, &words(&[0, 0])),
                            if matches!(replacement, b"stsc" | b"stco") {
                                original.clone()
                            } else {
                                Vec::new()
                            },
                        ]
                        .concat(),
                    ),
                ),
            ),
            if matches!(replacement, b"tkhd" | b"mdia") {
                original
            } else if replacement == b"minf" {
                boxed(b"mdia", &original)
            } else if replacement == b"stbl" {
                boxed(b"mdia", &boxed(b"minf", &original))
            } else {
                Vec::new()
            },
        ]
        .concat();
        assert!(
            matches!(
                tables(&movie(&[boxed(b"trak", &content)])),
                Err(Error::InvalidFormat(_))
            ),
            "{replacement:?}"
        );
    }
}

#[test]
fn missing_tables_are_skipped_and_tracks_keep_file_order() {
    let bytes = movie(&[
        boxed(b"trak", &full(b"tkhd", 0, &[0; 80])),
        track(9, &[[1, 1, 1]], &[MEDIA], &[1], None, false, 0),
        track(2, &[[1, 1, 1]], &[MEDIA + 1], &[1], None, true, 1),
    ]);
    assert_eq!(
        tables(&bytes)
            .unwrap()
            .tracks()
            .iter()
            .map(|t| t.id())
            .collect::<Vec<_>>(),
        [9, 2]
    );
    assert!(tables(&movie(&[])).unwrap().tracks().is_empty());
    let no_moov = [boxed(b"ftyp", b"isom\0\0\0\0isom"), boxed(b"mdat", &[0])].concat();
    assert!(tables(&no_moov).unwrap().tracks().is_empty());
}

#[test]
fn ranges_outside_the_stream_return_errors() {
    for offset in [u64::MAX, 1 << 32, 4096] {
        let bytes = movie(&[track(7, &[[1, 2, 1]], &[offset], &[1, 2], None, true, 0)]);
        let tables = tables(&bytes).unwrap();
        let track = tables.track(7).unwrap();
        assert!(track.sample_range(1).is_err());
        assert!(track.chunk_ranges(1).is_err());
    }
    let mut bytes = movie(&[track(7, &[[1, 2, 1]], &[0], &[1, 2], None, true, 0)]);
    let offset = bytes.len() as u64 - 2;
    let at = bytes.windows(4).position(|w| w == b"co64").unwrap() + 12;
    bytes[at..at + 8].copy_from_slice(&offset.to_be_bytes());
    let tables = tables(&bytes).unwrap();
    let track = tables.track(7).unwrap();
    assert_eq!(
        track.sample_range(1).unwrap(),
        Some(ByteRange::new(offset, 1).unwrap())
    );
    assert!(track.sample_range(2).is_err());
    assert!(track.chunk_ranges(1).is_err());
}

#[test]
fn sample_table_movies_conform_and_merkle_framing_matches_writes() {
    for wide in [false, true] {
        let bytes = movie(&[track(7, &[[1, 2, 1]], &[MEDIA], &[1, 2], None, wide, 0)]);
        asset_io::testing::Conformance::new(bmff::handler())
            .c2pa(Some(b"STORE".to_vec()))
            .mutations(false)
            .check("BMFF sample tables", &bytes);
        let structure = parse(&bytes).unwrap();
        for payload in [b"".as_slice(), b"PROOF"] {
            let framed = bmff::merkle_box(payload).unwrap();
            let updates = Updates::new().set_merkle(vec![payload.to_vec()]);
            let mut output = Cursor::new(Vec::new());
            structure
                .write(
                    &mut Cursor::new(&bytes),
                    &mut output,
                    &updates,
                    &mut NullSink,
                )
                .unwrap();
            let output = output.into_inner();
            assert!(output.windows(framed.len()).any(|w| w == framed));
            let reread = tables(&output).unwrap();
            let sample = reread.track(7).unwrap().sample_range(2).unwrap().unwrap();
            assert_eq!(
                &output[sample.offset() as usize..sample.end() as usize],
                &[7, 7]
            );
        }
    }
}

#[test]
#[ignore = "regenerates committed binary BMFF sample-table fuzz seeds"]
fn regenerate_bmff_sample_fuzz_seeds() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds");
    for (name, wide, runs) in [
        ("bmff-samples-stco", false, vec![[1, 2, 1], [2, 1, 1]]),
        ("bmff-samples-co64", true, vec![[1, 2, 1], [2, 1, 1]]),
        (
            "bmff-samples-duplicate-run",
            false,
            vec![[1, 2, 1], [1, 1, 1]],
        ),
        ("bmff-samples-zero-run", false, vec![[1, 0, 1]]),
    ] {
        let bytes = movie(&[track(
            7,
            &runs,
            &[MEDIA, MEDIA + 16],
            &[1, 2, 3],
            None,
            wide,
            0,
        )]);
        for target in ["fuzz_parse", "fuzz_conform"] {
            std::fs::write(root.join(target).join(name), &bytes).unwrap();
        }
    }
}
