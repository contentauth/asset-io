// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

//! Compare ZIP framing/manifest operations with the public `zip` crate.
//!
//! Run: `cargo bench --no-default-features --features zip --bench zip`
//!
//! All inputs and outputs are in memory except `zip_file_geometry`, which uses
//! warm filesystem-cache reads. No entry is decompressed or recompressed.
//! Fixtures/output allocation are outside timing only where explicitly named.
//! `zip_cd_only` parses only the central directory, NOT equivalent validation.
//! `zip_geometry` also locates raw local records and probes data descriptors, but
//! does not implement all asset-io hostile-input checks or build its Structure.
//! `zip_checked_geometry` additionally runs zip's header-consistency validator
//! and enclosed-name checks. Neither zip baseline builds an asset-io Structure.
//! Writes include fresh parsing and output allocation for every implementation.
//! `zip_append` matches c2pa-rs: copy input, then append/replace the manifest.
//! `zip_raw_rebuild` reconstructs headers; unlike append/asset-io, it need not
//! preserve the local bytes covered by existing collection hashes.
//! Preflight checks compare hash ranges, raw member contents and manifest bytes.

use std::{
    cell::Cell,
    hint::black_box,
    io::{self, BufReader, Cursor, Read, Seek, SeekFrom, Write},
    rc::Rc,
    time::{Duration, Instant},
};

use asset_io::{
    container_api::ReadSeek,
    containers::zip::{self as asset_zip, MANIFEST_PATH},
    task::{Progress, Task},
    testing::c2pa_store_of_len,
    ByteRange, NullSink, Structure, Updates,
};
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use zip::{write::SimpleFileOptions, CompressionMethod, HasZipMetadata, ZipArchive, ZipWriter};

struct Case {
    name: &'static str,
    bytes: Vec<u8>,
}

fn stored() -> SimpleFileOptions {
    SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .last_modified_time(zip::DateTime::default())
}

fn synthetic(entries: usize, payload: usize) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let data: Vec<_> = (0..payload)
        .map(|i| (i.wrapping_mul(31) % 251) as u8)
        .collect();
    for i in 0..entries {
        writer
            .start_file(format!("content/member_{i:05}.bin"), stored())
            .unwrap();
        writer.write_all(&data).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "reference_7_1K",
            bytes: include_bytes!("../tests/fixtures/zip_reference.zip").to_vec(),
        },
        Case {
            name: "package_256_1M",
            bytes: synthetic(256, 4096),
        },
        Case {
            name: "many_10000_1M",
            bytes: synthetic(10_000, 128),
        },
        Case {
            name: "media_8_32M",
            bytes: synthetic(8, 4 << 20),
        },
        Case {
            name: "zip64_descriptor",
            bytes: include_bytes!("../fuzz/seeds/fuzz_parse/zip64-descriptor").to_vec(),
        },
    ]
}

#[derive(Debug, PartialEq, Eq)]
struct Geometry {
    entries: Vec<(String, ByteRange)>,
    central: Vec<ByteRange>,
}

fn asset_parse(source: &mut dyn ReadSeek) -> Structure {
    asset_zip::handler().parse(source).unwrap()
}

fn asset_geometry(source: &mut dyn ReadSeek) -> Geometry {
    let structure = asset_parse(source);
    Geometry {
        entries: asset_zip::entry_ranges(&structure)
            .unwrap()
            .map(|(name, range)| (name.to_owned(), range))
            .collect(),
        central: asset_zip::central_directory_ranges(&structure).unwrap(),
    }
}

fn zip_geometry<R: Read + Seek>(mut source: R) -> Geometry {
    zip_geometry_with_validation(&mut source, false)
}

fn zip_geometry_with_validation<R: Read + Seek>(mut source: R, validate: bool) -> Geometry {
    let total = source.seek(SeekFrom::End(0)).unwrap();
    let mut archive = ZipArchive::new(source).unwrap();
    if validate {
        archive.validate_header_consistency().unwrap();
    }
    let start = archive.central_directory_start();
    let metadata = archive.metadata();
    let mut source = archive.into_inner();
    let mut manifest_crc = None;
    let mut entries = Vec::with_capacity(metadata.len());
    let mut descriptors = Vec::new();
    for i in 0..metadata.len() {
        let file = metadata.entry(i).unwrap();
        let name = file.name().unwrap().into_owned();
        if validate {
            assert!(
                file.enclosed_name().is_some(),
                "unsafe benchmark fixture path"
            );
        }
        if name == MANIFEST_PATH {
            manifest_crc = Some(file.central_header_start() + 16);
            continue;
        }
        let at = file.header_start();
        let end = file.get_metadata().data_start(&mut source).unwrap() + file.compressed_size();
        if file.flags().is_using_data_descriptor() {
            descriptors.push((
                entries.len(),
                end,
                file.crc32(),
                file.compressed_size(),
                file.size(),
                file.get_metadata().large_file,
            ));
        }
        entries.push((name, ByteRange::new(at, end - at).unwrap()));
    }
    // Same signature/width convention as c2pa-rs. Probe framing, never content.
    for (index, end, crc, compressed, uncompressed, large) in descriptors {
        source.seek(SeekFrom::Start(end)).unwrap();
        let mut h = [0; 24];
        source.read_exact(&mut h[..4]).unwrap();
        let signature = u32::from_le_bytes(h[..4].try_into().unwrap());
        if entries[index].0.ends_with('/')
            && compressed == 0
            && matches!(signature, 0x0403_4b50 | 0x0201_4b50)
        {
            continue;
        }
        let skip = usize::from(signature == 0x0807_4b50) * 4;
        let width64 = large || compressed >= u32::MAX as u64 || uncompressed >= u32::MAX as u64;
        let len = skip + if width64 { 20 } else { 12 };
        source.read_exact(&mut h[4..len]).unwrap();
        assert_eq!(
            u32::from_le_bytes(h[skip..skip + 4].try_into().unwrap()),
            crc
        );
        if width64 {
            assert_eq!(
                u64::from_le_bytes(h[skip + 4..skip + 12].try_into().unwrap()),
                compressed
            );
            assert_eq!(
                u64::from_le_bytes(h[skip + 12..skip + 20].try_into().unwrap()),
                uncompressed
            );
        } else {
            assert_eq!(
                u32::from_le_bytes(h[skip + 4..skip + 8].try_into().unwrap()) as u64,
                compressed
            );
            assert_eq!(
                u32::from_le_bytes(h[skip + 8..skip + 12].try_into().unwrap()) as u64,
                uncompressed
            );
        }
        let old = entries[index].1;
        entries[index].1 = ByteRange::new(old.offset(), old.len() + len as u64).unwrap();
    }
    let central = match manifest_crc {
        Some(crc) => vec![
            ByteRange::new(start, crc - start).unwrap(),
            ByteRange::new(crc + 4, total - crc - 4).unwrap(),
        ],
        None => vec![ByteRange::new(start, total - start).unwrap()],
    };
    Geometry { entries, central }
}

fn asset_write(bytes: &[u8], updates: &Updates) -> Vec<u8> {
    let mut source = Cursor::new(bytes);
    let structure = asset_parse(&mut source);
    let mut output = Vec::with_capacity(bytes.len() + (64 << 10) + 1024);
    structure
        .write(&mut source, &mut output, updates, &mut NullSink)
        .unwrap();
    output
}

fn zip_append(bytes: &[u8], manifest: &[u8]) -> Vec<u8> {
    let mut output = Cursor::new(Vec::with_capacity(bytes.len() + manifest.len() + 1024));
    io::copy(&mut Cursor::new(bytes), &mut output).unwrap();
    let mut writer = ZipWriter::new_append(output).unwrap();
    // zip removes the old directory entry before reporting a duplicate. This
    // is the same replace sequence used by c2pa-rs, without adding META-INF/.
    if let Err(error) = writer.start_file(MANIFEST_PATH, stored()) {
        match error {
            zip::result::ZipError::InvalidArchive(message)
                if message.starts_with("Duplicate filename") =>
            {
                writer.abort_file().unwrap();
                writer.start_file(MANIFEST_PATH, stored()).unwrap();
            }
            other => panic!("cannot start manifest: {other}"),
        }
    }
    writer.write_all(manifest).unwrap();
    let output = writer.finish().unwrap();
    // A replacement may shorten the archive; Vec's length does not follow seek.
    let len = output.position() as usize;
    let mut bytes = output.into_inner();
    bytes.truncate(len);
    bytes
}

fn zip_raw_rebuild(bytes: &[u8], manifest: &[u8]) -> Vec<u8> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut writer = ZipWriter::new(Cursor::new(Vec::with_capacity(
        bytes.len() + manifest.len() + 1024,
    )));
    writer
        .set_raw_comment(archive.comment().to_vec().into_boxed_slice())
        .unwrap();
    for i in 0..archive.len() {
        let file = archive.by_index_raw(i).unwrap();
        if file.name_raw() != MANIFEST_PATH.as_bytes() {
            writer.raw_copy_file(file).unwrap();
        }
    }
    writer.start_file(MANIFEST_PATH, stored()).unwrap();
    writer.write_all(manifest).unwrap();
    writer.finish().unwrap().into_inner()
}

fn raw_members(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut members = Vec::new();
    for i in 0..archive.len() {
        let mut file = archive.by_index_raw(i).unwrap();
        if file.name_raw() == MANIFEST_PATH.as_bytes() {
            continue;
        }
        let name = file.name().unwrap().into_owned();
        let mut content = Vec::new();
        file.read_to_end(&mut content).unwrap();
        members.push((name, content));
    }
    members
}

fn verify(source: &[u8], output: &[u8], manifest: &[u8], preserve_local: bool) {
    let structure = asset_parse(&mut Cursor::new(output));
    assert_eq!(
        structure
            .c2pa_store(&mut Cursor::new(output))
            .unwrap()
            .as_deref(),
        Some(manifest)
    );
    assert_eq!(
        asset_geometry(&mut Cursor::new(output)),
        zip_geometry(Cursor::new(output))
    );
    assert_eq!(raw_members(source), raw_members(output));
    if preserve_local {
        let before = asset_geometry(&mut Cursor::new(source));
        let after = asset_geometry(&mut Cursor::new(output));
        for ((name, old), (new_name, new)) in before.entries.iter().zip(&after.entries) {
            assert_eq!(name, new_name);
            assert_eq!(
                &source[old.offset() as usize..old.end() as usize],
                &output[new.offset() as usize..new.end() as usize]
            );
        }
    }
    let mut archive = ZipArchive::new(Cursor::new(output)).unwrap();
    let mut found = Vec::new();
    archive
        .by_name(MANIFEST_PATH)
        .unwrap()
        .read_to_end(&mut found)
        .unwrap();
    assert_eq!(found, manifest);
}

#[derive(Default)]
struct Counts {
    reads: Cell<u64>,
    bytes: Cell<u64>,
    seeks: Cell<u64>,
}

struct Counted<R> {
    inner: R,
    counts: Rc<Counts>,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(data)?;
        self.counts.reads.set(self.counts.reads.get() + 1);
        self.counts.bytes.set(self.counts.bytes.get() + n as u64);
        Ok(n)
    }
}

impl<R: Seek> Seek for Counted<R> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.counts.seeks.set(self.counts.seeks.get() + 1);
        self.inner.seek(from)
    }
}

fn counted<R>(inner: R) -> (Counted<R>, Rc<Counts>) {
    let counts = Rc::new(Counts::default());
    (
        Counted {
            inner,
            counts: counts.clone(),
        },
        counts,
    )
}

fn count_reads(case: &Case) {
    let (mut source, counts) = counted(Cursor::new(&case.bytes));
    black_box(asset_geometry(&mut source));
    eprintln!(
        "IO {} asset_io: {} reads, {} bytes, {} seeks",
        case.name,
        counts.reads.get(),
        counts.bytes.get(),
        counts.seeks.get()
    );
    let (source, counts) = counted(Cursor::new(&case.bytes));
    black_box(zip_geometry(source));
    eprintln!(
        "IO {} zip_geometry: {} reads, {} bytes, {} seeks",
        case.name,
        counts.reads.get(),
        counts.bytes.get(),
        counts.seeks.get()
    );
}

fn profile<T>(mut task: Task<'_, T>, bytes: &[u8]) -> (T, Duration, usize) {
    let mut longest = Duration::ZERO;
    let mut yields = 0;
    loop {
        let started = Instant::now();
        let progress = task.resume().unwrap();
        longest = longest.max(started.elapsed());
        match progress {
            Progress::Yield => yields += 1,
            Progress::Read(mut request) => {
                let start = request.offset() as usize;
                let end = start + request.window_len();
                request.buffer().extend_from_slice(&bytes[start..end]);
            }
            Progress::Done(value) => return (value, longest, yields),
            _ => unreachable!(),
        }
    }
}

fn bench_zip(c: &mut Criterion) {
    let cases = cases();
    let manifest = c2pa_store_of_len(64 << 10);
    let updates = Updates::new().set_c2pa(manifest.clone());
    let placeholder = vec![0; manifest.len()];
    let mut replacements = Vec::new();
    for case in &cases {
        eprintln!("CASE {}: {} input bytes", case.name, case.bytes.len());
        assert_eq!(
            asset_geometry(&mut Cursor::new(&case.bytes)),
            zip_geometry(Cursor::new(&case.bytes))
        );
        count_reads(case);
        let (structure, parse_poll, parse_yields) = profile(
            Task::new(case.bytes.len() as u64, |io| {
                asset_zip::handler().parse_async(io)
            }),
            &case.bytes,
        );
        let (_, plan_poll, plan_yields) = profile(
            Task::new(case.bytes.len() as u64, |io| {
                asset_io::container_api::handler(&structure)
                    .write_plan_async(&structure, io, &updates)
            }),
            &case.bytes,
        );
        eprintln!("POLL {}: parse max {parse_poll:?} ({parse_yields} yields), plan max {plan_poll:?} ({plan_yields} yields); excludes request filling, not a latency guarantee", case.name);
        assert_eq!(
            asset_geometry(&mut Cursor::new(&case.bytes)),
            zip_geometry_with_validation(Cursor::new(&case.bytes), true)
        );
        for output in [
            asset_write(&case.bytes, &updates),
            zip_append(&case.bytes, &manifest),
        ] {
            verify(&case.bytes, &output, &manifest, true);
        }
        verify(
            &case.bytes,
            &zip_raw_rebuild(&case.bytes, &manifest),
            &manifest,
            false,
        );
        let bytes = zip_append(&case.bytes, &placeholder);
        let appended = zip_append(&bytes, &manifest);
        eprintln!(
            "REPLACE {} zip_append: {} -> {} bytes",
            case.name,
            bytes.len(),
            appended.len()
        );
        verify(&bytes, &appended, &manifest, true);
        verify(&bytes, &asset_write(&bytes, &updates), &manifest, true);
        verify(
            &bytes,
            &zip_raw_rebuild(&bytes, &manifest),
            &manifest,
            false,
        );
        replacements.push(bytes);
    }

    let mut group = c.benchmark_group("zip_parse");
    for case in &cases {
        group.bench_function(BenchmarkId::new("asset_io_structure", case.name), |b| {
            b.iter(|| black_box(asset_parse(&mut Cursor::new(black_box(&case.bytes)))));
        });
        group.bench_function(BenchmarkId::new("asset_io_geometry", case.name), |b| {
            b.iter(|| black_box(asset_geometry(&mut Cursor::new(black_box(&case.bytes)))));
        });
        group.bench_function(BenchmarkId::new("zip_geometry", case.name), |b| {
            b.iter(|| black_box(zip_geometry(Cursor::new(black_box(&case.bytes)))));
        });
        group.bench_function(BenchmarkId::new("zip_checked_geometry", case.name), |b| {
            b.iter(|| {
                black_box(zip_geometry_with_validation(
                    Cursor::new(black_box(&case.bytes)),
                    true,
                ))
            });
        });
        group.bench_function(BenchmarkId::new("zip_cd_only", case.name), |b| {
            b.iter(|| black_box(ZipArchive::new(Cursor::new(black_box(&case.bytes))).unwrap()));
        });
    }
    group.finish();

    let mut group = c.benchmark_group("zip_file_geometry");
    for case in cases.iter().filter(|case| {
        matches!(
            case.name,
            "package_256_1M" | "many_10000_1M" | "media_8_32M"
        )
    }) {
        let mut temp = tempfile::tempfile().unwrap();
        temp.write_all(&case.bytes).unwrap();
        let mut source = temp.try_clone().unwrap();
        group.bench_function(BenchmarkId::new("asset_io_file", case.name), |b| {
            b.iter(|| black_box(asset_geometry(&mut source)));
        });
        let mut source = BufReader::new(temp.try_clone().unwrap());
        group.bench_function(BenchmarkId::new("zip_buffered_file", case.name), |b| {
            b.iter(|| black_box(zip_geometry(&mut source)));
        });
        let mut source = temp.try_clone().unwrap();
        group.bench_function(BenchmarkId::new("zip_file", case.name), |b| {
            b.iter(|| black_box(zip_geometry(&mut source)));
        });
    }
    group.finish();

    for (name, sources) in [
        (
            "zip_add_end_to_end",
            cases.iter().map(|case| &case.bytes).collect::<Vec<_>>(),
        ),
        ("zip_replace_end_to_end", replacements.iter().collect()),
    ] {
        let mut group = c.benchmark_group(name);
        for (case, source) in cases.iter().zip(sources) {
            group.throughput(Throughput::Bytes(source.len() as u64));
            group.bench_function(BenchmarkId::new("asset_io", case.name), |b| {
                b.iter(|| black_box(asset_write(black_box(source), &updates)));
            });
            group.bench_function(BenchmarkId::new("zip_append", case.name), |b| {
                b.iter(|| black_box(zip_append(black_box(source), &manifest)));
            });
            group.bench_function(BenchmarkId::new("zip_raw_rebuild", case.name), |b| {
                b.iter(|| black_box(zip_raw_rebuild(black_box(source), &manifest)));
            });
        }
        group.finish();
    }

    let mut group = c.benchmark_group("zip_crc_cost");
    group.throughput(Throughput::Bytes(manifest.len() as u64));
    group.bench_function("crc32fast_64K", |b| {
        b.iter(|| black_box(crc32fast::hash(black_box(&manifest))));
    });
    group.bench_function("zip_store_archive_64K", |b| {
        b.iter(|| {
            let mut writer = ZipWriter::new(Cursor::new(Vec::with_capacity(manifest.len() + 1024)));
            writer.start_file(MANIFEST_PATH, stored()).unwrap();
            writer.write_all(black_box(&manifest)).unwrap();
            black_box(writer.finish().unwrap().into_inner())
        });
    });
    group.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .sample_size(30)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(2));
    targets = bench_zip
}
criterion_main!(benches);
