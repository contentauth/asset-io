// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

//! ZIP32/ZIP64 and ZIP-based formats, with C2PA collection-hash geometry.
//!
//! Entry contents are opaque: parsing and rewriting never decompress or decrypt
//! them. Unchanged local records copy through byte-for-byte, including data
//! descriptors. The manifest is stored, unencrypted, at [`MANIFEST_PATH`].
//!
//! Use [`entry_ranges`] for the collection's members and
//! [`central_directory_ranges`] for `zip_central_directory_hash`. Ordinary data
//! and box hashes are not the C2PA binding for ZIP. Hash the ranges in their
//! returned order, without separators, and URL-encode entry paths as needed when
//! building collection URIs. Directory entries are included.
//!
//! Write a zero-filled manifest of the final size, hash the planned geometry,
//! complete the manifest, then use [`Structure::patch_exact`] to fill it.
//! Patching repairs both ZIP CRCs without changing collection-hashed bytes.
//!
//! # Scope
//!
//! Supports single-disk archives with UTF-8/ASCII paths. Duplicate or unsafe
//! paths, overlapping entries, inconsistent local/central headers, split
//! archives and encrypted/signed central directories are rejected. Compression
//! and encryption of ordinary members do not require decoder dependencies.
//!
//! Like c2pa-rs, this handler does **not** edit OPC `[Content_Types].xml`.
//! Before embedding in Office/OpenXPS packages, the caller must declare
//! `application/c2pa` for `/META-INF/content_credential.c2pa` (or the `c2pa`
//! extension), before computing the collection hash. Apply native EPUB/Office
//! signatures before embedding C2PA.

use std::{borrow::Cow, io::SeekFrom, sync::Arc};

use crate::{
    container_api::{
        attachment, BoxFuture, ContainerHandler, FormatSpec, Io, ReadWriteSeek, WritePlan,
    },
    ByteRange, Error, Item, Result, Segment, SegmentId, Structure, Updates,
};

mod parse;
#[cfg(test)]
mod tests;
mod write;

/// The C2PA manifest store's exact, case-sensitive ZIP entry path.
pub const MANIFEST_PATH: &str = "META-INF/content_credential.c2pa";
/// The ZIP container's [`ContainerHandler::id`].
pub const ID: &str = "zip";

const LOCAL: u32 = 0x0403_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const END: u32 = 0x0605_4b50;
const END64: u32 = 0x0606_4b50;
const LOCATOR: u32 = 0x0706_4b50;
const DESCRIPTOR: u32 = 0x0807_4b50;

#[derive(Debug, Clone)]
struct Entry {
    // The path: `name_len` bytes at `name` in the owning `Directory::names`. One
    // shared string instead of an allocation per entry.
    name: u32,
    name_len: u16,
    local: ByteRange,
    central: ByteRange,
    local_id: SegmentId,
    central_id: SegmentId,
    // Relative to the central header; points into ZIP64 extra data when needed.
    offset_field: u32,
    offset64: bool,
    compressed: u64,
    uncompressed: u64,
    crc: u32,
    flags: u16,
    method: u16,
    large_sizes: bool,
}

#[derive(Debug, Clone)]
struct Directory {
    entries: Vec<Entry>,
    names: String,
    start: u64,
    end64: Option<SegmentId>,
    locator: Option<SegmentId>,
    end: SegmentId,
}

impl Directory {
    fn path(&self, e: &Entry) -> &str {
        e.path_in(&self.names)
    }

    fn is_manifest(&self, e: &Entry) -> bool {
        self.path(e) == MANIFEST_PATH
    }
}

impl Entry {
    fn path_in<'a>(&self, names: &'a str) -> &'a str {
        let at = self.name as usize;
        names.get(at..at + self.name_len as usize).unwrap_or("")
    }
}

/// Appends `path` to `names` and returns where it is.
fn intern(names: &mut String, path: &str) -> Result<(u32, u16)> {
    let at = u32::try_from(names.len()).map_err(|_| invalid("entry paths too large"))?;
    let len = u16::try_from(path.len()).map_err(|_| invalid("entry path too long"))?;
    names.push_str(path);
    Ok((at, len))
}

fn directory(structure: &Structure) -> Result<&Directory> {
    attachment::<Arc<Directory>>(structure)
        .map(AsRef::as_ref)
        .ok_or(Error::NotFound {
            what: "ZIP directory",
        })
}

/// Paths and byte ranges of every non-manifest member, in central-directory
/// order. Each range covers the local header, raw content and data descriptor.
/// Borrows retained parsing state; performs no I/O or allocation.
pub fn entry_ranges(structure: &Structure) -> Result<impl Iterator<Item = (&str, ByteRange)>> {
    let d = directory(structure)?;
    Ok(d.entries
        .iter()
        .map(|e| (d.path(e), e.local))
        .filter(|&(path, _)| path != MANIFEST_PATH))
}

/// Ranges to hash sequentially for `zip_central_directory_hash`: the entire
/// central directory and end records/comment, excluding only the manifest's
/// four-byte central-directory CRC. Performs no I/O.
pub fn central_directory_ranges(structure: &Structure) -> Result<Vec<ByteRange>> {
    let d = directory(structure)?;
    let end = structure.total_size();
    match d.entries.iter().find(|e| d.is_manifest(e)) {
        Some(entry) => {
            let crc = entry.central.offset() + 16;
            Ok(vec![
                ByteRange::new(d.start, crc - d.start)?,
                ByteRange::new(crc + 4, end - crc - 4)?,
            ])
        }
        None => Ok(vec![ByteRange::new(d.start, end - d.start)?]),
    }
}

/// Bytes that may change when filling a manifest placeholder: its local record
/// and its central-directory CRC. Useful for signing/conformance checks; these
/// are not ordinary C2PA data-hash exclusions.
pub fn manifest_mutable_ranges(structure: &Structure) -> Result<Vec<ByteRange>> {
    let d = directory(structure)?;
    let e = d
        .entries
        .iter()
        .find(|e| d.is_manifest(e))
        .ok_or(Error::NotFound {
            what: "ZIP manifest",
        })?;
    Ok(vec![e.local, ByteRange::new(e.central.offset() + 16, 4)?])
}

/// The ZIP container handler.
#[derive(Debug, Clone, Copy, Default)]
pub struct ZipHandler;

/// The shared ZIP handler.
pub fn handler() -> Arc<dyn ContainerHandler> {
    Arc::new(ZipHandler)
}

impl ContainerHandler for ZipHandler {
    fn id(&self) -> &'static str {
        ID
    }

    fn formats(&self) -> &[FormatSpec] {
        const FORMATS: &[FormatSpec] = &[
            FormatSpec::new("application/zip", "zip")
                .media_type_aliases(&["application/x-zip", "application/x-zip-compressed"]),
            FormatSpec::new("application/epub+zip", "epub"),
            FormatSpec::new(
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "docx",
            ),
            FormatSpec::new(
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                "xlsx",
            ),
            FormatSpec::new(
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
                "pptx",
            ),
            FormatSpec::new("application/vnd.ms-word.document.macroenabled.12", "docm"),
            FormatSpec::new("application/vnd.ms-excel.sheet.macroenabled.12", "xlsm"),
            FormatSpec::new(
                "application/vnd.ms-powerpoint.presentation.macroenabled.12",
                "pptm",
            ),
            FormatSpec::new("application/vnd.oasis.opendocument.text", "odt"),
            FormatSpec::new("application/vnd.oasis.opendocument.spreadsheet", "ods"),
            FormatSpec::new("application/vnd.oasis.opendocument.presentation", "odp"),
            FormatSpec::new("application/vnd.oasis.opendocument.graphics", "odg"),
            FormatSpec::new("application/vnd.oasis.opendocument.text-template", "ott"),
            FormatSpec::new(
                "application/vnd.oasis.opendocument.spreadsheet-template",
                "ots",
            ),
            FormatSpec::new(
                "application/vnd.oasis.opendocument.presentation-template",
                "otp",
            ),
            FormatSpec::new(
                "application/vnd.oasis.opendocument.graphics-template",
                "otg",
            ),
            FormatSpec::new("application/oxps", "oxps"),
        ];
        FORMATS
    }

    fn detect(&self, header: &[u8]) -> bool {
        header.starts_with(&LOCAL.to_le_bytes())
            || header.starts_with(&END.to_le_bytes())
            || header.starts_with(&END64.to_le_bytes())
    }

    fn box_name(&self, _: &Structure, _: SegmentId, _: &Segment) -> Option<Cow<'static, str>> {
        // ZIP uses a collection binding, not a flat list of C2PA boxes.
        None
    }

    fn c2pa_data_hash_exclusions(&self, _: &Structure, _: &Item) -> Result<Vec<ByteRange>> {
        Err(Error::UnsupportedFeature(
            "ZIP requires a C2PA collection hash",
        ))
    }

    fn parse_async(self: Arc<Self>, io: Io) -> BoxFuture<'static, Result<Structure>> {
        Box::pin(parse::parse(self, io))
    }

    fn write_plan_async<'f, 'a: 'f>(
        &'f self,
        src: &'f Structure,
        io: Io,
        updates: &'a Updates,
    ) -> BoxFuture<'f, Result<WritePlan<'a>>> {
        Box::pin(write::plan(src, io, updates))
    }

    fn check_patch(&self, _: &Structure, item: &Item, _: usize) -> Result<()> {
        if item.kind() != crate::ItemKind::C2pa {
            return Err(Error::UnsupportedFeature(
                "only ZIP manifests may be patched",
            ));
        }
        Ok(())
    }

    fn fix_trailer(
        &self,
        out: &mut dyn ReadWriteSeek,
        structure: &Structure,
        segment: SegmentId,
    ) -> Result<()> {
        let d = directory(structure)?;
        let e = d
            .entries
            .iter()
            .find(|e| e.local_id == segment && d.is_manifest(e))
            .ok_or(Error::NotFound {
                what: "ZIP manifest entry",
            })?;
        let payload = structure.segment(segment)?.payload();
        out.seek(SeekFrom::Start(payload.offset()))?;
        let mut crc = crc32fast::Hasher::new();
        let mut left = payload.len();
        let mut buf = [0; 8192];
        while left > 0 {
            let n = left.min(buf.len() as u64) as usize;
            out.read_exact(&mut buf[..n])?;
            crc.update(&buf[..n]);
            left -= n as u64;
        }
        let crc = crc.finalize().to_le_bytes();
        out.seek(SeekFrom::Start(e.local.offset() + 14))?;
        out.write_all(&crc)?;
        out.seek(SeekFrom::Start(e.central.offset() + 16))?;
        out.write_all(&crc)?;
        Ok(())
    }
}

/// Rejects an entry path that is empty, absolute, contains a separator other than `/`,
/// `:` or NUL, or has an empty, `.` or `..` component. Directory paths end in `/`.
fn check_path(path: &str) -> Result<()> {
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
    Ok(())
}

fn invalid(message: &str) -> Error {
    Error::InvalidFormat(format!("ZIP: {message}"))
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}
fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}
fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes([
        bytes[at],
        bytes[at + 1],
        bytes[at + 2],
        bytes[at + 3],
        bytes[at + 4],
        bytes[at + 5],
        bytes[at + 6],
        bytes[at + 7],
    ])
}
