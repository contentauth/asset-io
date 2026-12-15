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

//! PDF on the structure model: bounded discovery of the catalog's XMP and C2PA
//! stores, without loading the document.
//!
//! This is not a general PDF parser, renderer, sanitizer or C2PA validator. It follows
//! classic tables, cross-reference streams and `/Prev` chains from the final
//! `startxref`, and resolves the current catalog's `/Metadata` and document-level
//! `/AF` C2PA association (compressed object streams are decoded on demand). A stream
//! is a segment holding its payload as it is in the file; the segments between are
//! [`Other`](crate::SegmentKind::Other) bytes, so the structure tiles the file and a
//! hash can skip exactly a store.
//!
//! The XMP metadata stream is an [`ItemKind::Xmp`] item and
//! the C2PA store an [`ItemKind::C2pa`] item, each in its own
//! [`Metadata`](crate::SegmentKind::Metadata) segment. A Flate-compressed store is an
//! item whose bytes are the encoded ones, with a
//! [`Zlib`](crate::TransferEncoding::Zlib) transfer encoding;
//! [`Structure::xmp`](crate::Structure::xmp),
//! [`Structure::c2pa_store`](crate::Structure::c2pa_store) and
//! [`Structure::read_content`](crate::Structure::read_content) decode them. See
//! below for the rules and the limits.
#![doc = include_str!("README.md")]

mod crypt;
mod flate;
mod lexer;
mod write;

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use crypt::{Cipher, Content, Security};
use flate::Decode;
use lexer::{
    invalid, required, unsigned, whitespace, Dictionary, Lex, Lexer, Reference, Stop, Value,
    MAX_DEPTH, MAX_SYNTAX_BYTES,
};

use crate::{
    container_api,
    container_api::{
        BoxFuture, ContainerHandler, FormatSpec, Io, ItemInfo, MetadataUpdate, PlanBuilder,
        StructureBuilder, WritePlan, MAX_SEGMENT_SIZE,
    },
    labels,
    transfer::inflate,
    ByteRange, Error, Item, ItemKind, Name, Result, Role, SegmentId, SegmentKind, Structure,
    TransferEncoding, Updates,
};

const MAX_ENTRIES: usize = 1_000_000;
const MAX_CLASSIC_ENTRIES: usize = 100_000;
const MAX_REVISIONS: usize = 128;
const MAX_OBJECTS: usize = 4096;
const MAX_STRUCTURAL_STREAM: usize = 8 * 1024 * 1024;
const MAX_DECODE_WORK: usize = 32 * 1024 * 1024;
const MAX_XREF_STORAGE: usize = 16 * 1024 * 1024;
const MAX_OBJECT_STREAM_ENTRIES: u64 = 100_000;
/// The final `startxref` and `%%EOF` must be this close to the end.
const TAIL: u64 = 1024;
/// `%PDF-1.x` and a line end.
const HEADER_LEN: u64 = 9;

/// The PDF container handler.
#[derive(Debug, Clone, Copy, Default)]
pub struct PdfHandler;

/// The PDF handler.
pub fn handler() -> Arc<dyn ContainerHandler> {
    Arc::new(PdfHandler)
}

/// The PDF container's [`ContainerHandler::id`].
pub const ID: &str = "pdf";

/// PDF-specific options for [`Updates`].
pub trait PdfUpdates: Sized {
    /// Write the document as a single revision, without the C2PA stores of any
    /// earlier revision, instead of appending one. For an update that must take
    /// earlier manifests out of the file, such as a redaction: `set_c2pa` then
    /// writes its store whole, and `remove_c2pa` leaves no store at all.
    ///
    /// Every object the document has is copied as it is, except the earlier C2PA
    /// stores and their file specifications (and the XMP stream, when XMP is set
    /// or removed). Earlier revisions are gone, so any PDF signature, and
    /// linearization, no longer apply to the output. Requires setting or removing
    /// the C2PA store.
    fn consolidate(self) -> Self;

    /// Whether [`consolidate`](Self::consolidate) was asked for.
    fn consolidates(&self) -> bool;
}

/// Marks [`Updates`] that consolidate a PDF.
#[derive(Debug, Clone, Copy)]
struct Consolidate;

impl PdfUpdates for Updates {
    fn consolidate(self) -> Self {
        self.set_extension(Consolidate)
    }

    fn consolidates(&self) -> bool {
        self.extension::<Consolidate>().is_some()
    }
}

/// What a consolidating write needs of a parsed document's cross-reference data.
struct Index {
    /// The cross-reference sections, newest first.
    xrefs: Vec<Xrefs>,
    /// Where each section starts.
    sections: Vec<u64>,
    /// The C2PA stores and file specifications of every revision.
    stores: Vec<(u32, Entry)>,
    /// The catalog's XMP stream.
    metadata: Option<(u32, Entry)>,
}

impl Index {
    /// Read the document's cross-reference data, and find the C2PA stores of
    /// every revision. Unlike a parse, which stops going back at a revision
    /// without a store, this reads every revision, and fails if one cannot be
    /// read: a store it missed would stay in the output.
    async fn read(io: &mut Io) -> Result<Self> {
        let size = io.len();
        let offset = startxref(io, size).await?;
        let mut parser = Parser::new(io, size);
        let root = parser.xrefs(offset).await?;
        parser.open_security().await?;
        parser.metadata(root).await?;
        for revision in 1..parser.xrefs.len() {
            let Some(root) = parser.roots[revision] else {
                continue;
            };
            parser.skip = revision;
            parser.object_stream = None;
            let result = parser.revision_stores(root).await;
            parser.skip = 0;
            parser.object_stream = None;
            result?;
        }
        Ok(Self {
            xrefs: parser.xrefs,
            sections: parser.sections,
            stores: parser.store_objects,
            metadata: parser.metadata_object,
        })
    }
}

/// What a structure keeps for this handler.
#[derive(Clone, Debug)]
struct PdfState {
    /// Whether the document can be edited, and what an edit needs to know.
    edit: write::State,
    /// Whether the document is encrypted. It is then read, not written.
    encrypted: bool,
    /// The encrypted metadata streams, by where their payload starts: how to
    /// decrypt and decode each.
    encrypted_streams: Arc<BTreeMap<u64, (Cipher, Option<Decode>)>>,
}

impl PdfState {
    fn of(structure: &Structure) -> Result<&PdfState> {
        container_api::attachment::<PdfState>(structure)
            .ok_or_else(|| invalid("structure was not parsed by the PDF handler"))
    }
}

impl ContainerHandler for PdfHandler {
    /// The payload of the active revision's store stream. The stores of earlier
    /// revisions are part of the document as it was signed then, so they stay
    /// hashed, and only the active store can be excluded.
    fn c2pa_data_hash_exclusions(
        &self,
        structure: &Structure,
        item: &crate::Item,
    ) -> Result<Vec<crate::ByteRange>> {
        if item.label() == Some(labels::SUPERSEDED) {
            return Err(invalid(
                "only the active PDF revision's C2PA store is excluded from a data hash",
            ));
        }
        item.extents()
            .map(|extent| Ok(structure.segment(extent.segment())?.range()))
            .collect()
    }

    fn id(&self) -> &'static str {
        ID
    }

    fn formats(&self) -> &[FormatSpec] {
        const F: &[FormatSpec] = &[FormatSpec::new("application/pdf", "pdf")];
        F
    }

    fn detect(&self, header: &[u8]) -> bool {
        header.len() >= HEADER_LEN as usize
            && &header[..5] == b"%PDF-"
            && ((header[5] == b'1' && header[6] == b'.' && matches!(header[7], b'0'..=b'7'))
                || &header[5..8] == b"2.0")
            && matches!(header[8], b'\r' | b'\n')
    }

    fn parse_async(self: Arc<Self>, io: Io) -> BoxFuture<'static, Result<Structure>> {
        Box::pin(parse_with(self, io))
    }

    fn write_plan_async<'f, 'a: 'f>(
        &'f self,
        src_structure: &'f Structure,
        io: Io,
        updates: &'a Updates,
    ) -> BoxFuture<'f, Result<WritePlan<'a>>> {
        Box::pin(async move {
            let mut io = io;
            let c2pa = c2pa_write(src_structure, &mut io, updates).await?;
            let index = if updates.consolidates() {
                Some(Index::read(&mut io).await?)
            } else {
                None
            };
            plan(src_structure, io.len(), updates, c2pa, index.as_ref())
        })
    }

    fn decode_content(
        &self,
        structure: &Structure,
        item: &Item,
        stored: Vec<u8>,
    ) -> Result<Vec<u8>> {
        let encrypted = PdfState::of(structure)?
            .encrypted_streams
            .get(&first_offset(item));
        match encrypted {
            Some((cipher, decode)) => {
                let plain = cipher.decrypt(&stored)?;
                decode
                    .map_or(TransferEncoding::Identity, Decode::transfer)
                    .decode(plain)
            }
            None => item.transfer().decode(stored),
        }
    }

    fn check_patch(&self, structure: &Structure, item: &Item, len: usize) -> Result<()> {
        let state = PdfState::of(structure)?;
        if let Some(refusal) = state.edit.refusal() {
            return Err(refusal);
        }
        if state.encrypted_streams.contains_key(&first_offset(item)) {
            return Err(Error::UnsupportedFeature(
                "cannot patch encrypted PDF metadata in place",
            ));
        }
        if *item.transfer() != TransferEncoding::Identity {
            return Err(Error::UnsupportedFeature(
                "cannot patch compressed PDF metadata in place",
            ));
        }
        if len as u64 != item.len() {
            return Err(invalid(
                "PDF in-place updates require exact-length payloads",
            ));
        }
        Ok(())
    }
}

/// Where an item's payload starts: a PDF metadata item is one stream's payload.
fn first_offset(item: &Item) -> u64 {
    item.extents()
        .next()
        .map_or(0, |extent| extent.range().offset())
}

/// What a PDF metadata stream is.
fn item_info(kind: ItemKind) -> ItemInfo {
    match kind {
        ItemKind::Xmp => ItemInfo::xmp(),
        _ => ItemInfo::c2pa(),
    }
}

/// Parse a PDF into a validated structure.
#[cfg(test)]
fn parse<R: std::io::Read + std::io::Seek>(src: &mut R) -> Result<Structure> {
    handler().parse(src)
}

// ---------------------------------------------------------------------------
// Cross-reference data
// ---------------------------------------------------------------------------

struct Object {
    value: Value,
    /// Where the stream data starts, if the object is a stream.
    stream: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Entry {
    Free,
    Normal { offset: u64, generation: u16 },
    Compressed { container: u32, index: u32 },
}

enum Xrefs {
    Classic(BTreeMap<u32, Entry>),
    /// A classic table and the cross-reference stream its trailer's `XRefStm` names
    /// (ISO 32000-2, 7.5.8.4). An object the table has in use is there; otherwise
    /// the stream, which lists the objects in object streams, comes first. The table
    /// usually lists those as free, so that older readers pass them over.
    Hybrid {
        table: BTreeMap<u32, Entry>,
        stream: Box<Xrefs>,
    },
    Stream {
        ranges: Vec<(u32, u32)>,
        widths: [usize; 3],
        data: Vec<u8>,
    },
}

impl Xrefs {
    /// Every entry the section lists, as [`entry`](Self::entry) resolves it.
    fn entries(&self) -> Result<Vec<(u32, Entry)>> {
        match self {
            Self::Classic(entries) => Ok(entries.iter().map(|(&id, &e)| (id, e)).collect()),
            Self::Stream { ranges, .. } => {
                let mut out = Vec::new();
                for &(start, count) in ranges {
                    for id in start..start.saturating_add(count) {
                        if let Some(entry) = self.entry(id)? {
                            out.push((id, entry));
                        }
                    }
                }
                Ok(out)
            }
            Self::Hybrid { table, stream } => {
                let mut ids: BTreeSet<u32> = table.keys().copied().collect();
                ids.extend(stream.entries()?.into_iter().map(|(id, _)| id));
                let mut out = Vec::with_capacity(ids.len());
                for id in ids {
                    if let Some(entry) = self.entry(id)? {
                        out.push((id, entry));
                    }
                }
                Ok(out)
            }
        }
    }

    fn entry(&self, id: u32) -> Result<Option<Entry>> {
        match self {
            Self::Classic(entries) => Ok(entries.get(&id).copied()),
            Self::Hybrid { table, stream } => match table.get(&id) {
                Some(entry @ Entry::Normal { .. }) => Ok(Some(*entry)),
                entry => Ok(stream.entry(id)?.or(entry.copied())),
            },
            Self::Stream {
                ranges,
                widths,
                data,
            } => {
                let mut index = 0usize;
                for &(start, count) in ranges {
                    if id >= start && id - start < count {
                        index += (id - start) as usize;
                        let row = &data[index * widths.iter().sum::<usize>()..];
                        let mut position = 0;
                        let mut fields = [0u64; 3];
                        for (i, &width) in widths.iter().enumerate() {
                            fields[i] = if i == 0 && width == 0 { 1 } else { 0 };
                            for &byte in &row[position..position + width] {
                                fields[i] = (fields[i] << 8) | u64::from(byte);
                            }
                            position += width;
                        }
                        return Ok(Some(match fields[0] {
                            0 => Entry::Free,
                            1 => Entry::Normal {
                                offset: fields[1],
                                generation: u16::try_from(fields[2])
                                    .map_err(|_| invalid("generation overflow"))?,
                            },
                            2 => Entry::Compressed {
                                container: u32::try_from(fields[1])
                                    .map_err(|_| invalid("object stream number overflow"))?,
                                index: u32::try_from(fields[2])
                                    .map_err(|_| invalid("object stream index overflow"))?,
                            },
                            _ => return Err(invalid("unknown cross-reference entry type")),
                        }));
                    }
                    index += count as usize;
                }
                Ok(None)
            }
        }
    }
}

struct ObjectStream {
    id: u32,
    data: Vec<u8>,
    objects: Vec<(u32, usize)>,
    first: usize,
}

/// What the catalog's metadata entries say.
struct CatalogMetadata {
    catalog: Dictionary,
    associated: Vec<Value>,
    active: Option<BTreeSet<Reference>>,
    ranges: Vec<(ByteRange, ItemKind, Option<Decode>, Option<Cipher>)>,
}

/// A metadata stream: where its payload is, how it is encoded, and how it is
/// encrypted.
type StreamData = (ByteRange, Option<Decode>, Option<Cipher>);

// ---------------------------------------------------------------------------
// The parser
// ---------------------------------------------------------------------------

/// Reads objects through an [`Io`], a window at a time. The syntax itself is parsed by
/// [`Lexer`] over bytes in memory; this holds the budgets and the cross-reference
/// chain and decides which bytes to read.
struct Parser<'io> {
    io: &'io mut Io,
    size: u64,
    budget: u64,
    nodes: usize,
    objects: usize,
    xrefs: Vec<Xrefs>,
    /// The `Root` each revision's trailer names, parallel to `xrefs` (newest first).
    roots: Vec<Option<Reference>>,
    /// How many of the newest revisions to look past: objects are found as the
    /// document was at the revision `skip` back.
    skip: usize,
    decoding_left: usize,
    resolving: BTreeSet<Reference>,
    object_stream: Option<ObjectStream>,
    trailer: Dictionary,
    next_id: u32,
    /// The document's encryption, once opened.
    security: Option<Security>,
    /// The encryption dictionary, whose strings are not encrypted.
    encrypt: Option<Reference>,
    /// Where each cross-reference section starts, including the streams that
    /// hybrid sections name.
    sections: Vec<u64>,
    /// The C2PA store streams and file specifications of every revision, with
    /// the entries they had, which a consolidating write leaves out.
    store_objects: Vec<(u32, Entry)>,
    /// The catalog's XMP stream, with its entry.
    metadata_object: Option<(u32, Entry)>,
}

impl<'io> Parser<'io> {
    fn new(io: &'io mut Io, size: u64) -> Self {
        Self {
            io,
            size,
            budget: MAX_SYNTAX_BYTES,
            nodes: 0,
            objects: 0,
            xrefs: Vec::new(),
            roots: Vec::new(),
            skip: 0,
            decoding_left: MAX_DECODE_WORK,
            resolving: BTreeSet::new(),
            object_stream: None,
            trailer: Dictionary::new(),
            next_id: 0,
            security: None,
            encrypt: None,
            sections: Vec::new(),
            store_objects: Vec::new(),
            metadata_object: None,
        }
    }

    /// Run `f` over the file from `offset`, with a window that grows until `f` has all
    /// the bytes it needs. `f` may run more than once, so it must not keep state.
    async fn lex<T>(&mut self, offset: u64, f: impl Fn(&mut Lexer<'_>) -> Lex<T>) -> Result<T> {
        if offset > self.size {
            return Err(invalid("offset outside file"));
        }
        let remaining = self.size - offset;
        let mut want = 4096u64;
        loop {
            let len = remaining.min(want);
            let data = self.io.read_vec(offset, len as usize).await?;
            let mut lexer = Lexer::new(&data, offset, len == remaining, self.budget, self.nodes);
            match f(&mut lexer) {
                Ok(value) => {
                    self.budget = lexer.budget;
                    self.nodes = lexer.nodes;
                    return Ok(value);
                }
                Err(Stop::Fail(e)) => return Err(e),
                Err(Stop::More) => {
                    if want >= MAX_SYNTAX_BYTES {
                        return Err(invalid("syntax work limit exceeded"));
                    }
                    want = (want * 4).min(MAX_SYNTAX_BYTES);
                }
            }
        }
    }

    /// Read the cross-reference chain from `offset`, returning the document's root.
    async fn xrefs(&mut self, mut offset: u64) -> Result<Reference> {
        let mut root = None;
        let mut entry_count = 0usize;
        let mut classic_count = 0usize;
        let mut storage = 0usize;
        let mut visited = BTreeSet::new();
        for _ in 0..MAX_REVISIONS {
            if !visited.insert(offset) {
                return Err(invalid("cyclic Prev chain"));
            }
            self.sections.push(offset);
            let file_size = self.size;
            let (entries_so_far, classic_so_far) = (entry_count, classic_count);
            let classic = self
                .lex(offset, |lx| {
                    if lx.token()? != b"xref" {
                        return Ok(None);
                    }
                    let (mut entry_count, mut classic_count) = (entries_so_far, classic_so_far);
                    let mut entries = BTreeMap::new();
                    loop {
                        lx.skip_space()?;
                        if lx.peek()? == Some(b't') {
                            break;
                        }
                        let first = lx.number()?;
                        let count = lx.number()?;
                        let count = usize::try_from(count)
                            .map_err(|_| Stop::Fail(invalid("xref count overflow")))?;
                        entry_count = entry_count
                            .checked_add(count)
                            .filter(|n| *n <= MAX_ENTRIES)
                            .ok_or_else(|| {
                                Stop::Fail(invalid("cross-reference entry limit exceeded"))
                            })?;
                        // Classic tables have much higher per-entry overhead than
                        // compact streams.
                        classic_count = classic_count
                            .checked_add(count)
                            .filter(|n| *n <= MAX_CLASSIC_ENTRIES)
                            .ok_or_else(|| {
                                Stop::Fail(invalid("classic cross-reference entry limit exceeded"))
                            })?;
                        let end = first
                            .checked_add(count as u64)
                            .filter(|end| *end <= u64::from(u32::MAX))
                            .ok_or_else(|| Stop::Fail(invalid("xref object number overflow")))?;
                        for id in first..end {
                            let object_offset = lx.number()?;
                            let generation = u16::try_from(lx.number()?)
                                .map_err(|_| Stop::Fail(invalid("generation overflow")))?;
                            let entry = match lx.token()?.as_slice() {
                                b"n" if object_offset < file_size => Entry::Normal {
                                    offset: object_offset,
                                    generation,
                                },
                                b"f" => Entry::Free,
                                _ => {
                                    return Err(Stop::Fail(invalid("invalid xref entry or offset")))
                                }
                            };
                            if entries.insert(id as u32, entry).is_some() {
                                return Err(Stop::Fail(invalid("overlapping xref subsections")));
                            }
                        }
                    }
                    lx.expect(b"trailer")?;
                    let highest = entries.last_key_value().map(|(&id, _)| id);
                    let trailer = lx.value(0)?.dictionary()?;
                    Ok(Some((
                        trailer,
                        Xrefs::Classic(entries),
                        highest,
                        entry_count,
                        classic_count,
                    )))
                })
                .await?;
            let (mut trailer, mut section, mut highest) = match classic {
                Some((trailer, section, highest, entries, classic_entries)) => {
                    entry_count = entries;
                    classic_count = classic_entries;
                    (trailer, section, highest)
                }
                None => {
                    self.xref_stream(offset, &mut entry_count, &mut storage)
                        .await?
                }
            };
            let mut size = required(&mut trailer, b"Size")?.integer()?;
            // A hybrid-reference section (PDF 1.5): the classic table, then the
            // cross-reference stream for what only newer readers see.
            if let Some(value) = trailer.remove(b"XRefStm".as_slice()) {
                let Xrefs::Classic(table) = section else {
                    return Err(invalid("XRefStm outside a classic trailer"));
                };
                let at = value.integer()?;
                if !visited.insert(at) {
                    return Err(invalid("cyclic cross-reference chain"));
                }
                self.sections.push(at);
                let (mut dict, stream, stream_highest) =
                    self.xref_stream(at, &mut entry_count, &mut storage).await?;
                size = size.max(required(&mut dict, b"Size")?.integer()?);
                highest = highest.max(stream_highest);
                section = Xrefs::Hybrid {
                    table,
                    stream: Box::new(stream),
                };
            }
            if size > u64::from(u32::MAX) || highest.is_some_and(|id| u64::from(id) >= size) {
                return Err(invalid("invalid trailer Size"));
            }
            self.next_id = self.next_id.max(size as u32);
            if self.xrefs.is_empty() {
                self.trailer = trailer.clone();
            } else {
                for key in [b"Info".as_slice(), b"ID"] {
                    if let Some(value) = trailer.get(key) {
                        self.trailer
                            .entry(key.to_vec())
                            .or_insert_with(|| value.clone());
                    }
                }
            }
            let mut this_root = None;
            if let Some(value) = trailer.remove(b"Root".as_slice()) {
                let Value::Reference(reference) = value else {
                    return Err(invalid("Root must be indirect"));
                };
                this_root = Some(reference);
                if root.is_none() {
                    root = Some(reference);
                }
            }
            self.xrefs.push(section);
            self.roots.push(this_root);
            match trailer.remove(b"Prev".as_slice()) {
                None => return root.ok_or_else(|| invalid("missing document Root")),
                Some(value) => {
                    offset = value.integer()?;
                }
            }
        }
        Err(invalid("revision limit exceeded"))
    }

    /// Open the document's encryption, if the latest trailer names one. Run after
    /// the cross-reference chain is read and before any object is decrypted:
    /// cross-reference streams and the encryption dictionary are not encrypted.
    async fn open_security(&mut self) -> Result<()> {
        let encrypt = match self.trailer.get(b"Encrypt".as_slice()).cloned() {
            None | Some(Value::Null) => return Ok(()),
            Some(Value::Reference(reference)) => {
                self.encrypt = Some(reference);
                self.resolve(Value::Reference(reference)).await?
            }
            Some(value) => value,
        };
        let dict = encrypt.dictionary()?;
        let id = match self.trailer.get(b"ID".as_slice()) {
            Some(Value::Array(ids)) => match ids.first() {
                Some(Value::Bytes(id)) => id.clone(),
                _ => return Err(invalid("invalid trailer ID")),
            },
            _ => Vec::new(),
        };
        self.security = Some(Security::open(&dict, &id)?);
        Ok(())
    }

    /// How a stream of `content` in object `reference` is encrypted, or `None` if
    /// it is not. A stream with a crypt filter of its own is not: only the
    /// Identity filter is supported.
    fn stream_cipher(
        &self,
        dict: &Dictionary,
        content: Content,
        reference: Reference,
    ) -> Option<Cipher> {
        let security = self.security.as_ref()?;
        let crypt = match dict.get(b"Filter".as_slice()) {
            Some(Value::Name(name)) => name == b"Crypt",
            Some(Value::Array(filters)) => filters.iter().any(|f| f.is_name(b"Crypt")),
            _ => false,
        };
        if crypt {
            return None;
        }
        security.stream(content, reference)
    }

    /// The cross-reference stream at `offset`: its dictionary, entries and highest
    /// object number. Counts its entries and storage against the parse budgets.
    async fn xref_stream(
        &mut self,
        offset: u64,
        entry_count: &mut usize,
        storage: &mut usize,
    ) -> Result<(Dictionary, Xrefs, Option<u32>)> {
        let object = self.raw_object(offset, None).await?;
        let mut dict = object.value.dictionary()?;
        if !required(&mut dict, b"Type")?.is_name(b"XRef") {
            return Err(invalid(
                "startxref does not reference a cross-reference table",
            ));
        }
        let size = required(&mut dict, b"Size")?.integer()?;
        if size > u64::from(u32::MAX) {
            return Err(invalid("invalid trailer Size"));
        }
        let Value::Array(w) = required(&mut dict, b"W")? else {
            return Err(invalid("invalid xref widths"));
        };
        if w.len() != 3 {
            return Err(invalid("xref requires three field widths"));
        }
        let mut widths = [0usize; 3];
        for (target, value) in widths.iter_mut().zip(w) {
            let width = value.integer()?;
            if width > 8 {
                return Err(invalid("xref field width exceeds 8 bytes"));
            }
            *target = width as usize;
        }
        let row_size: usize = widths.iter().sum();
        if row_size == 0 {
            return Err(invalid("empty xref rows"));
        }
        let indices = match dict.remove(b"Index".as_slice()) {
            Some(Value::Array(indices)) => indices,
            None => vec![Value::Integer(0), Value::Integer(size)],
            _ => return Err(invalid("invalid xref Index")),
        };
        if indices.len() % 2 != 0 {
            return Err(invalid("odd xref Index length"));
        }
        let mut ranges = Vec::new();
        let mut end = 0;
        let mut rows = 0usize;
        let mut indices = indices.into_iter();
        while let Some(first) = indices.next() {
            let first = first.integer()?;
            let count = indices
                .next()
                .ok_or_else(|| invalid("missing xref count"))?
                .integer()?;
            let next = first
                .checked_add(count)
                .filter(|n| *n <= size)
                .ok_or_else(|| invalid("xref Index outside Size"))?;
            if first < end {
                return Err(invalid("unordered or overlapping xref Index"));
            }
            end = next;
            rows = rows
                .checked_add(usize::try_from(count).map_err(|_| invalid("xref count overflow"))?)
                .filter(|n| *n <= MAX_ENTRIES)
                .ok_or_else(|| invalid("cross-reference entry limit exceeded"))?;
            ranges.push((first as u32, count as u32));
        }
        *entry_count = entry_count
            .checked_add(rows)
            .filter(|n| *n <= MAX_ENTRIES)
            .ok_or_else(|| invalid("cross-reference entry limit exceeded"))?;
        let decoded_size = rows
            .checked_mul(row_size)
            .filter(|n| *n <= MAX_STRUCTURAL_STREAM)
            .ok_or_else(|| invalid("xref decoded size limit exceeded"))?;
        let decode = Decode::from_dictionary(&mut dict)?;
        let expected = if let Some(config) = decode.filter(|c| c.predictor != 1) {
            if decoded_size % config.columns as usize != 0 {
                return Err(invalid("xref predictor row mismatch"));
            }
            decoded_size
                .checked_add(decoded_size / config.columns as usize)
                .ok_or_else(|| invalid("xref predictor size overflow"))?
        } else {
            decoded_size
        };
        let data = self
            .structural_stream(object.stream, &mut dict, decode, Some(expected), None)
            .await?;
        if data.len() != decoded_size {
            return Err(invalid("xref decoded length mismatch"));
        }
        *storage = storage
            .checked_add(data.len())
            .filter(|n| *n <= MAX_XREF_STORAGE)
            .ok_or_else(|| invalid("xref storage limit exceeded"))?;
        dict.insert(b"Size".to_vec(), Value::Integer(size));
        let highest = ranges
            .last()
            .and_then(|&(first, count)| count.checked_sub(1).map(|n| first + n));
        Ok((
            dict,
            Xrefs::Stream {
                ranges,
                widths,
                data,
            },
            highest,
        ))
    }

    /// Resolve an indirect reference to its object. Boxed because an object stream is
    /// itself an object (the recursion is bounded by [`MAX_DEPTH`]).
    fn object(&mut self, reference: Reference) -> BoxFuture<'_, Result<Object>> {
        Box::pin(async move {
            self.objects += 1;
            if self.objects > MAX_OBJECTS {
                return Err(invalid("object resolution limit exceeded"));
            }
            if self.resolving.len() >= MAX_DEPTH || !self.resolving.insert(reference) {
                return Err(invalid("cyclic or excessively nested object resolution"));
            }
            let result = match self.entry(reference.0) {
                Ok(Entry::Normal { offset, generation }) if generation == reference.1 => {
                    let object = self.raw_object(offset, Some(reference)).await;
                    match &self.security {
                        Some(security) if self.encrypt != Some(reference) => {
                            object.and_then(|mut object| {
                                security
                                    .strings(reference)
                                    .decrypt_strings(&mut object.value)?;
                                Ok(object)
                            })
                        }
                        _ => object,
                    }
                }
                Ok(Entry::Compressed { container, index }) if reference.1 == 0 => {
                    self.compressed_object(reference.0, container, index).await
                }
                Ok(_) => Err(invalid("stale or free object reference")),
                Err(e) => Err(e),
            };
            self.resolving.remove(&reference);
            result
        })
    }

    fn entry(&self, id: u32) -> Result<Entry> {
        for section in &self.xrefs[self.skip..] {
            if let Some(entry) = section.entry(id)? {
                return Ok(entry);
            }
        }
        Err(invalid("unresolved object"))
    }

    async fn raw_object(&mut self, offset: u64, reference: Option<Reference>) -> Result<Object> {
        self.lex(offset, |lx| {
            let number = lx.number()?;
            let generation = lx.number()?;
            if reference.is_some_and(|r| number != u64::from(r.0) || generation != u64::from(r.1)) {
                return Err(Stop::Fail(invalid("xref/object identity mismatch")));
            }
            lx.expect(b"obj")?;
            let value = lx.value(0)?;
            let ending = lx.token()?;
            let stream = if ending == b"stream" {
                if !matches!(value, Value::Dictionary(_)) {
                    return Err(Stop::Fail(invalid("stream without dictionary")));
                }
                match lx.byte()? {
                    b'\n' => {}
                    b'\r' => {
                        if lx.peek()? == Some(b'\n') {
                            lx.byte()?;
                        }
                    }
                    _ => {
                        return Err(Stop::Fail(invalid("stream keyword requires newline")));
                    }
                }
                Some(lx.offset())
            } else if ending == b"endobj" {
                None
            } else {
                return Err(Stop::Fail(invalid("missing endobj")));
            };
            Ok(Object { value, stream })
        })
        .await
    }

    /// Where the stream's data is, checked against the file and its `endstream`.
    async fn stream_range(
        &mut self,
        offset: Option<u64>,
        dict: &mut Dictionary,
        direct_length: bool,
    ) -> Result<ByteRange> {
        let offset = offset.ok_or_else(|| invalid("expected stream"))?;
        let value = required(dict, b"Length")?;
        let length = if direct_length {
            value.integer()?
        } else {
            self.resolve(value).await?.integer()?
        };
        let end = offset
            .checked_add(length)
            .filter(|end| *end < self.size)
            .ok_or_else(|| invalid("stream length outside file"))?;
        self.lex(end, |lx| {
            lx.expect(b"endstream")?;
            lx.expect(b"endobj")
        })
        .await?;
        ByteRange::new(offset, length)
    }

    /// A stream the parser itself needs (cross-reference or object stream), decoded
    /// within the structural budgets.
    async fn structural_stream(
        &mut self,
        offset: Option<u64>,
        dict: &mut Dictionary,
        decode: Option<Decode>,
        expected: Option<usize>,
        cipher: Option<Cipher>,
    ) -> Result<Vec<u8>> {
        let range = self.stream_range(offset, dict, expected.is_some()).await?;
        let encoded =
            usize::try_from(range.len()).map_err(|_| invalid("stream length overflow"))?;
        if encoded > MAX_STRUCTURAL_STREAM || encoded > self.decoding_left {
            return Err(invalid(
                "encoded structural stream size/work limit exceeded",
            ));
        }
        self.decoding_left -= encoded;
        let limit = MAX_STRUCTURAL_STREAM.min(self.decoding_left);
        let limit = expected.map_or(limit, |size| size.min(limit));
        let mut raw = self.io.read_vec(range.offset(), encoded).await?;
        if let Some(cipher) = cipher {
            raw = cipher.decrypt(&raw)?;
        }
        if let Some(config) = decode {
            let data = inflate(&raw, limit, expected)?;
            self.decoding_left -= data.len();
            config.undo_predictor(data)
        } else {
            if encoded > limit {
                return Err(invalid("decoded structural stream work limit exceeded"));
            }
            self.decoding_left -= raw.len();
            Ok(raw)
        }
    }

    async fn compressed_object(&mut self, id: u32, container: u32, index: u32) -> Result<Object> {
        if self
            .object_stream
            .as_ref()
            .is_none_or(|stream| stream.id != container)
        {
            if !matches!(self.entry(container)?, Entry::Normal { .. }) {
                return Err(invalid("object stream container is not an ordinary object"));
            }
            let object = self.object((container, 0)).await?;
            let mut dict = object.value.dictionary()?;
            if !required(&mut dict, b"Type")?.is_name(b"ObjStm") {
                return Err(invalid("compressed object container is not ObjStm"));
            }
            let count = required(&mut dict, b"N")?.integer()?;
            let first = required(&mut dict, b"First")?.integer()?;
            if count > MAX_OBJECT_STREAM_ENTRIES {
                return Err(invalid("object stream entry limit exceeded"));
            }
            let cipher = self.stream_cipher(&dict, Content::Other, (container, 0));
            let decode = Decode::from_dictionary(&mut dict)?;
            let data = self
                .structural_stream(object.stream, &mut dict, decode, None, cipher)
                .await?;
            let first = usize::try_from(first)
                .ok()
                .filter(|n| *n <= data.len())
                .ok_or_else(|| invalid("object stream First outside payload"))?;
            let mut lexer = Lexer::new(&data[..first], 0, true, self.budget, self.nodes);
            let mut objects = Vec::new();
            let mut ids = BTreeSet::new();
            let header = (|| -> Lex<()> {
                for _ in 0..count {
                    let object_id = u32::try_from(lexer.number()?)
                        .map_err(|_| Stop::Fail(invalid("object number overflow")))?;
                    let offset = usize::try_from(lexer.number()?)
                        .map_err(|_| Stop::Fail(invalid("object offset overflow")))?;
                    if offset >= data.len() - first
                        || objects
                            .last()
                            .is_some_and(|&(_, previous)| offset <= previous)
                        || !ids.insert(object_id)
                    {
                        return Err(Stop::Fail(invalid(
                            "invalid object stream offsets or duplicate objects",
                        )));
                    }
                    objects.push((object_id, offset));
                }
                lexer.skip_space()
            })();
            finish(header)?;
            if lexer.at != first {
                return Err(invalid("object stream header length mismatch"));
            }
            self.budget = lexer.budget;
            self.object_stream = Some(ObjectStream {
                id: container,
                data,
                objects,
                first,
            });
        }
        let stream = self
            .object_stream
            .as_ref()
            .ok_or_else(|| invalid("missing object stream"))?;
        let &(object_id, start) = stream
            .objects
            .get(index as usize)
            .ok_or_else(|| invalid("compressed object index outside stream"))?;
        if id != object_id {
            return Err(invalid("compressed object identity mismatch"));
        }
        let end = stream
            .objects
            .get(index as usize + 1)
            .map(|&(_, offset)| offset)
            .unwrap_or(stream.data.len() - stream.first);
        let slice = &stream.data[stream.first + start..stream.first + end];
        let mut lexer = Lexer::new(slice, 0, true, self.budget, self.nodes);
        let value = finish(lexer.value(0).and_then(|value| {
            lexer.skip_space()?;
            Ok(value)
        }))?;
        if lexer.at != slice.len() {
            return Err(invalid("trailing syntax in compressed object"));
        }
        self.budget = lexer.budget;
        self.nodes = lexer.nodes;
        Ok(Object {
            value,
            stream: None,
        })
    }

    async fn resolve(&mut self, mut value: Value) -> Result<Value> {
        let mut seen = BTreeSet::new();
        loop {
            let Value::Reference(reference) = value else {
                return Ok(value);
            };
            if seen.len() == MAX_DEPTH {
                return Err(invalid("indirect reference depth limit exceeded"));
            }
            if !seen.insert(reference) {
                return Err(invalid("cyclic indirect reference"));
            }
            let object = self.object(reference).await?;
            if object.stream.is_some() {
                return Err(invalid("unexpected stream reference"));
            }
            value = object.value;
        }
    }

    /// A metadata stream of the catalog: where its data is and how it is encoded.
    async fn stream(&mut self, value: Value, kind: ItemKind) -> Result<StreamData> {
        let Value::Reference(reference) = value else {
            return Err(invalid("stream must be indirect"));
        };
        let object = self.object(reference).await?;
        let mut dict = object.value.dictionary()?;
        let expected_type: &[u8] = if kind == ItemKind::Xmp {
            b"Metadata"
        } else {
            b"EmbeddedFile"
        };
        match dict.remove(b"Type".as_slice()) {
            Some(value) if !value.is_name(expected_type) => {
                return Err(invalid("unexpected metadata stream type"));
            }
            None if kind == ItemKind::Xmp => {
                return Err(invalid("missing metadata stream type"));
            }
            _ => {}
        }
        if kind == ItemKind::Xmp && !required(&mut dict, b"Subtype")?.is_name(b"XML") {
            return Err(invalid("XMP stream must have XML subtype"));
        }
        let content = if kind == ItemKind::Xmp {
            Content::Metadata
        } else {
            Content::EmbeddedFile
        };
        let cipher = self.stream_cipher(&dict, content, reference);
        let decode = Decode::from_dictionary(&mut dict)?;
        let range = self.stream_range(object.stream, &mut dict, false).await?;
        if range.len() > MAX_SEGMENT_SIZE {
            return Err(invalid("metadata stream exceeds 256 MiB limit"));
        }
        Ok((range, decode, cipher))
    }

    /// The current catalog's XMP stream and document-level C2PA store.
    async fn metadata(&mut self, root: Reference) -> Result<CatalogMetadata> {
        let catalog_value = self.resolve(Value::Reference(root)).await?;
        let catalog = catalog_value.dictionary()?;
        if !catalog
            .get(b"Type".as_slice())
            .is_some_and(|value| value.is_name(b"Catalog"))
        {
            return Err(invalid("Root is not a Catalog"));
        }
        let mut ranges = Vec::new();
        let mut active = Some(BTreeSet::new());
        if let Some(value) = catalog.get(b"Metadata".as_slice()).cloned() {
            if let Value::Reference(reference) = value {
                self.metadata_object = self.entry(reference.0).ok().map(|e| (reference.0, e));
            }
            if !matches!(value, Value::Null) {
                let (range, decode, cipher) = self.stream(value, ItemKind::Xmp).await?;
                ranges.push((range, ItemKind::Xmp, decode, cipher));
            }
        }
        let associated = self.associated(&catalog).await?;
        let stores = self.stores(&associated, &mut active).await?;
        if stores.len() > 1 {
            return Err(invalid("multiple document-level C2PA manifests"));
        }
        ranges.extend(
            stores
                .into_iter()
                .map(|(range, decode, cipher)| (range, ItemKind::C2pa, decode, cipher)),
        );
        Ok(CatalogMetadata {
            catalog,
            associated,
            active,
            ranges,
        })
    }

    /// The catalog's `/AF` entries.
    async fn associated(&mut self, catalog: &Dictionary) -> Result<Vec<Value>> {
        let Some(value) = catalog.get(b"AF".as_slice()).cloned() else {
            return Ok(Vec::new());
        };
        Ok(match self.resolve(value.clone()).await? {
            Value::Array(values) => values,
            Value::Null => Vec::new(),
            Value::Dictionary(_) => vec![value],
            _ => return Err(invalid("invalid Catalog AF")),
        })
    }

    /// The C2PA stores among associated files, in order. `active` collects the file
    /// specifications, or is `None` once one is not an indirect reference.
    async fn stores(
        &mut self,
        values: &[Value],
        active: &mut Option<BTreeSet<Reference>>,
    ) -> Result<Vec<StreamData>> {
        let mut stores = Vec::new();
        for value in values {
            let mut spec = self.resolve(value.clone()).await?.dictionary()?;
            let Some(relationship) = spec.remove(b"AFRelationship".as_slice()) else {
                continue;
            };
            let relationship = self.resolve(relationship).await?;
            if !matches!(relationship, Value::Name(_)) {
                return Err(invalid("AFRelationship must be a name"));
            }
            if !relationship.is_name(b"C2PA_Manifest") {
                continue;
            }
            match value {
                Value::Reference(reference) => {
                    if let Some(active) = active {
                        active.insert(*reference);
                    }
                    self.record_store_object(*reference);
                }
                _ => *active = None,
            }
            if let Some(subtype) = spec.remove(b"Subtype".as_slice()) {
                if !subtype.is_name(b"application/c2pa") {
                    return Err(invalid("C2PA file specification has wrong subtype"));
                }
            }
            let ef_value = required(&mut spec, b"EF")?;
            let mut ef = self.resolve(ef_value).await?.dictionary()?;
            let stream = match (ef.remove(b"F".as_slice()), ef.remove(b"UF".as_slice())) {
                (Some(Value::Reference(f)), Some(Value::Reference(uf))) if f == uf => {
                    Value::Reference(f)
                }
                (Some(_), Some(_)) => return Err(invalid("conflicting embedded file references")),
                (Some(value), None) | (None, Some(value)) => value,
                (None, None) => return Err(invalid("missing C2PA embedded file")),
            };
            if let Value::Reference(reference) = &stream {
                self.record_store_object(*reference);
            }
            stores.push(self.stream(stream, ItemKind::C2pa).await?);
        }
        Ok(stores)
    }

    /// Note that `reference` holds a C2PA store or its file specification, as the
    /// revision being read has it.
    fn record_store_object(&mut self, reference: Reference) {
        if let Ok(entry) = self.entry(reference.0) {
            if !self.store_objects.contains(&(reference.0, entry)) {
                self.store_objects.push((reference.0, entry));
            }
        }
    }

    /// The C2PA stores of the revisions before the latest, other than the one at
    /// `active`. C2PA reads the stores of all revisions as one, so these come before
    /// the latest revision's store.
    ///
    /// The walk goes back from the latest revision and ends at one whose catalog
    /// lists no store: the store was removed there, and what came before is not
    /// part of what follows. A revision that adds more than one store has none of
    /// them counted, and a revision that cannot be read is passed over; neither
    /// fails the document.
    async fn earlier_stores(&mut self, active: u64) -> Result<Vec<StreamData>> {
        let mut found = Vec::new();
        let mut seen = BTreeSet::from([active]);
        for index in 1..self.xrefs.len() {
            let Some(root) = self.roots[index] else {
                continue;
            };
            self.skip = index;
            self.object_stream = None;
            let result = self.revision_stores(root).await;
            self.skip = 0;
            self.object_stream = None;
            let mut stores = match result {
                Ok(stores) => stores,
                Err(Error::InvalidFormat(_) | Error::UnsupportedFeature(_)) => continue,
                Err(error) => return Err(error),
            };
            // An empty stream holds nothing.
            stores.retain(|(range, _, _)| !range.is_empty());
            if stores.is_empty() {
                break;
            }
            let mut added = stores
                .into_iter()
                .filter(|(range, _, _)| !seen.contains(&range.offset()));
            if let (Some(store), None) = (added.next(), added.next()) {
                seen.insert(store.0.offset());
                found.push(store);
            }
        }
        Ok(found)
    }

    /// The C2PA stores the catalog `root` lists, as the document was at the revision
    /// `skip` back.
    async fn revision_stores(&mut self, root: Reference) -> Result<Vec<StreamData>> {
        let catalog = self.resolve(Value::Reference(root)).await?.dictionary()?;
        if !catalog
            .get(b"Type".as_slice())
            .is_some_and(|value| value.is_name(b"Catalog"))
        {
            return Err(invalid("Root is not a Catalog"));
        }
        let values = self.associated(&catalog).await?;
        self.stores(&values, &mut None).await
    }
}

/// A result from a lexer over bytes that are all there: running out is an error.
fn finish<T>(result: Lex<T>) -> Result<T> {
    match result {
        Ok(v) => Ok(v),
        Err(Stop::Fail(e)) => Err(e),
        Err(Stop::More) => Err(invalid("unexpected end of data")),
    }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

async fn parse_with(handler: Arc<dyn ContainerHandler>, mut io: Io) -> Result<Structure> {
    let size = io.len();
    if size < HEADER_LEN {
        return Err(invalid("invalid header"));
    }
    let mut header = [0u8; HEADER_LEN as usize];
    io.read_at(0, &mut header).await?;
    if !PdfHandler.detect(&header) {
        return Err(invalid("invalid header"));
    }
    let offset = startxref(&mut io, size).await?;

    let mut parser = Parser::new(&mut io, size);
    let root = parser.xrefs(offset).await?;
    parser.open_security().await?;
    let encrypted = parser.security.is_some();
    let found = parser.metadata(root).await?;
    let edit = write::context(
        &mut parser,
        root,
        offset,
        found.catalog,
        found.associated,
        found.active,
    )
    .await?;
    let mut ranges: Vec<_> = found
        .ranges
        .into_iter()
        .map(|(range, kind, decode, cipher)| (range, kind, decode, cipher, false))
        .collect();
    // A removed store stays removed: earlier ones count only beside a current one,
    // and an empty stream holds nothing.
    let current = ranges
        .iter()
        .find(|r| r.1 == ItemKind::C2pa && !r.0.is_empty())
        .map(|r| r.0);
    if let Some(active) = current {
        for (range, decode, cipher) in parser.earlier_stores(active.offset()).await? {
            ranges.push((range, ItemKind::C2pa, decode, cipher, true));
        }
    }
    ranges.sort_by_key(|(range, ..)| range.offset());

    let mut b = StructureBuilder::new(handler, "application/pdf", size);
    b.push_span(SegmentKind::Preamble, Name::None, HEADER_LEN as u32, 0, 0)?;
    let mut end = HEADER_LEN;
    let mut encrypted_streams = BTreeMap::new();
    for (range, kind, decode, cipher, superseded) in ranges {
        // An empty stream holds nothing to expose.
        if range.is_empty() {
            continue;
        }
        if range.offset() < end {
            return Err(invalid("overlapping metadata streams"));
        }
        if range.offset() > end {
            b.push_span(SegmentKind::Other, Name::None, 0, range.offset() - end, 0)?;
        }
        // The bytes of an encrypted stream are the encrypted ones, which is what a
        // hash covers; reading its content decrypts and then decodes them.
        let transfer = match &cipher {
            Some(cipher) => TransferEncoding::unknown(cipher.method().label())
                .ok_or_else(|| invalid("invalid crypt method label"))?,
            None => decode.map_or(TransferEncoding::Identity, Decode::transfer),
        };
        if let Some(cipher) = cipher {
            encrypted_streams.insert(range.offset(), (cipher, decode));
        }
        let mut info = item_info(kind).transfer(transfer);
        // The bytes of an earlier revision are ordinary data to a hash of the file.
        let mut segment = SegmentKind::Metadata;
        if superseded {
            info = info.label(labels::SUPERSEDED);
            segment = SegmentKind::Other;
        }
        b.push_item(segment, Name::None, 0, range.len(), 0, info)?;
        end = range.end();
    }
    if end < size {
        b.push_span(SegmentKind::Other, Name::None, 0, size - end, 0)?;
    }
    b.attach(PdfState {
        edit,
        encrypted,
        encrypted_streams: Arc::new(encrypted_streams),
    });
    b.finish()
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// Part of a run of text between the segments: kept source bytes or new ones.
enum Text<'a> {
    Copy(ByteRange),
    Put(Cow<'a, [u8]>),
}

/// Emit the run as one segment of other bytes, which is how parsing the output sees
/// them: whatever lies between the metadata streams.
fn flush<'a>(b: &mut PlanBuilder<'_, 'a>, run: &mut Vec<Text<'a>>) -> Result<()> {
    let len: u64 = run
        .iter()
        .map(|t| match t {
            Text::Copy(r) => r.len(),
            Text::Put(d) => d.len() as u64,
        })
        .sum();
    if len == 0 {
        run.clear();
        return Ok(());
    }
    let id = b.shape(SegmentKind::Other, Name::None, 0, len, 0)?;
    for piece in run.drain(..) {
        match piece {
            Text::Copy(r) if !r.is_empty() => {
                b.copy(id, Role::Payload, r);
            }
            Text::Put(d) if !d.is_empty() => {
                b.put(id, Role::Payload, d);
            }
            _ => {}
        }
    }
    Ok(())
}

/// What a revision holds of the C2PA store `updates` asks for.
///
/// C2PA reads the stores of a PDF's revisions as one, so a revision holds only the
/// manifests it adds, never the earlier ones again. A new store is therefore the
/// store the file already has, extended: its addition is written. One that adds
/// nothing, does not extend the existing store, or is not JUMBF so cannot be
/// compared with it, is refused, since the only way to write it would be to repeat
/// the earlier manifests. An existing store that is not JUMBF has no manifests to
/// repeat, so the new store is written as it is.
async fn c2pa_write<'a>(
    src: &Structure,
    io: &mut Io,
    updates: &'a Updates,
) -> Result<write::C2pa<'a>> {
    let full = match updates.c2pa() {
        MetadataUpdate::Keep => return Ok(write::C2pa::Keep),
        MetadataUpdate::Remove => return Ok(write::C2pa::Remove),
        MetadataUpdate::Set(full) => full,
    };
    // A consolidated document has no earlier stores: its store is the whole one.
    if updates.consolidates() {
        return Ok(write::C2pa::Set(Cow::Borrowed(full.as_slice())));
    }
    let Some(existing) = src.c2pa_store_async(io).await? else {
        return Ok(write::C2pa::Set(Cow::Borrowed(full.as_slice())));
    };
    if *full == existing {
        return Err(Error::UnsupportedFeature(
            "the PDF C2PA store has no manifests the file does not already have",
        ));
    }
    // Comparing the store with itself fails exactly when its manifests cannot be
    // told apart, and then there is nothing earlier to repeat.
    if crate::jumbf::addition_to(&existing, &existing).is_err() {
        return Ok(write::C2pa::Set(Cow::Borrowed(full.as_slice())));
    }
    match crate::jumbf::addition_to(&existing, full) {
        Ok(Some(delta)) => Ok(write::C2pa::Set(Cow::Owned(delta))),
        _ => Err(Error::UnsupportedFeature(
            "a new PDF C2PA store must extend the existing store: earlier manifests cannot be rewritten or repeated",
        )),
    }
}

/// A write is the whole source, unchanged, then an appended revision. In the output,
/// a metadata stream the catalog no longer points at is just bytes, so those are
/// merged into the text around them, as parsing the output sees it. The exception
/// is a C2PA store, when the revision gives another: earlier stores are still
/// read, as `superseded` items.
fn plan<'a>(
    src: &Structure,
    source_len: u64,
    updates: &'a Updates,
    c2pa: write::C2pa<'a>,
    index: Option<&Index>,
) -> Result<WritePlan<'a>> {
    if source_len != src.total_size() {
        return Err(invalid("source size changed since parsing"));
    }
    let state = PdfState::of(src)?;
    let segments = src.segments();
    let mut b = PlanBuilder::new(src);
    if index.is_some() && matches!(c2pa, write::C2pa::Keep) {
        return Err(Error::UnsupportedFeature(
            "consolidating a PDF requires setting or removing its C2PA store",
        ));
    }
    let noop = matches!(updates.xmp(), MetadataUpdate::Keep) && matches!(c2pa, write::C2pa::Keep);
    if noop {
        for i in 0..segments.len() {
            b.copy_segment(SegmentId::from_index(i)?)?;
        }
        b.carry_items(|_| true);
        b.attach(state.clone());
        return b.finish();
    }
    if let Some(refusal) = state.edit.refusal() {
        return Err(refusal);
    }
    let write::State::Ready(context) = &state.edit else {
        return Err(invalid("missing editable PDF context"));
    };
    if let Some(index) = index {
        return consolidated(src, b, state, context, index, updates, c2pa);
    }
    let revision = write::revision(
        context,
        src.total_size(),
        updates,
        &c2pa,
        &write::Tail::Incremental,
    )?;

    let keeps = |kind: ItemKind| {
        if kind == ItemKind::Xmp {
            matches!(updates.xmp(), MetadataUpdate::Keep)
        } else {
            matches!(c2pa, write::C2pa::Keep)
        }
    };
    // With a new store, the earlier ones are read before it. An empty one is nothing.
    let supersedes = matches!(&c2pa, write::C2pa::Set(data) if !data.is_empty());
    // Encrypted streams keep their offsets in the output, which begins with the
    // source unchanged; new ones are added where they land.
    let mut encrypted_streams = (*state.encrypted_streams).clone();
    let mut run: Vec<Text<'a>> = Vec::new();
    for (i, seg) in segments.iter().enumerate() {
        let id = SegmentId::from_index(i)?;
        if seg.kind() == SegmentKind::Preamble {
            b.copy_segment(id)?;
            continue;
        }
        match src.items_in(id).next() {
            Some(item) if item.kind() == ItemKind::C2pa && supersedes => {
                flush(&mut b, &mut run)?;
                let earlier = b.shape(SegmentKind::Other, Name::None, 0, seg.range().len(), 0)?;
                b.copy(earlier, Role::Payload, seg.range());
                b.item(item.info().clone().label(labels::SUPERSEDED), &[earlier])?;
            }
            Some(item)
                if matches!(item.kind(), ItemKind::Xmp | ItemKind::C2pa) && keeps(item.kind()) =>
            {
                flush(&mut b, &mut run)?;
                b.copy_segment(id)?;
            }
            _ => run.push(Text::Copy(seg.range())),
        }
    }
    append_revision(
        &mut b,
        &mut run,
        revision.pieces,
        updates,
        &c2pa,
        &mut encrypted_streams,
    )?;
    b.carry_items(|item| !(supersedes && item.kind() == ItemKind::C2pa));
    b.attach(PdfState {
        edit: write::State::Ready(Arc::new(revision.context)),
        encrypted: state.encrypted,
        encrypted_streams: Arc::new(encrypted_streams),
    });
    b.finish()
}

/// Add a revision's pieces to the plan: its syntax as bytes between the metadata
/// segments, and its new streams as metadata segments with their items.
fn append_revision<'a>(
    b: &mut PlanBuilder<'_, 'a>,
    run: &mut Vec<Text<'a>>,
    pieces: Vec<write::Piece>,
    updates: &'a Updates,
    c2pa: &write::C2pa<'a>,
    encrypted_streams: &mut BTreeMap<u64, (Cipher, Option<Decode>)>,
) -> Result<()> {
    for piece in pieces {
        match piece {
            write::Piece::Syntax(bytes) => run.push(Text::Put(Cow::Owned(bytes))),
            write::Piece::Stream(kind, encrypted) => {
                let plain: Cow<'a, [u8]> = match (kind, c2pa) {
                    (ItemKind::C2pa, write::C2pa::Set(data)) => data.clone(),
                    (ItemKind::Xmp, _) => match updates.xmp() {
                        MetadataUpdate::Set(data) => Cow::Borrowed(data.as_slice()),
                        _ => return Err(invalid("write plan payload missing")),
                    },
                    _ => return Err(invalid("write plan payload missing")),
                };
                // An empty stream holds nothing to expose.
                if plain.is_empty() {
                    continue;
                }
                let (data, info) = match encrypted {
                    Some((offset, bytes, cipher)) => {
                        let transfer = TransferEncoding::unknown(cipher.method().label())
                            .ok_or_else(|| invalid("invalid crypt method label"))?;
                        encrypted_streams.insert(offset, (cipher, None));
                        (Cow::Owned(bytes), item_info(kind).transfer(transfer))
                    }
                    None => (plain, item_info(kind)),
                };
                flush(b, run)?;
                let id =
                    b.put_segment(SegmentKind::Metadata, Name::None, &[][..], data, &[][..])?;
                b.item(info, &[id])?;
            }
        }
    }
    flush(b, run)
}

/// A write as one revision: the header, the document's objects copied as they are
/// except those it leaves out (every revision's C2PA stores and file
/// specifications, the catalog it rewrites, the XMP stream it replaces, and the
/// old cross-reference streams), then the new objects and one cross-reference
/// section for all of them.
///
/// An object's bytes run from where its entry says to the next place an object or
/// cross-reference section starts, so no object is parsed again; bytes between
/// objects that no entry accounts for go with the object before them.
fn consolidated<'a>(
    src: &Structure,
    mut b: PlanBuilder<'_, 'a>,
    state: &PdfState,
    context: &write::Context,
    index: &Index,
    updates: &'a Updates,
    c2pa: write::C2pa<'a>,
) -> Result<WritePlan<'a>> {
    let size = src.total_size();
    let sections: BTreeSet<u64> = index.sections.iter().copied().collect();
    let mut boundaries = sections.clone();
    boundaries.insert(size);
    // The latest entry for each object: sections are newest first.
    let mut live = BTreeMap::new();
    for section in index.xrefs.iter().rev() {
        for (id, entry) in section.entries()? {
            if let Entry::Normal { offset, .. } = entry {
                boundaries.insert(offset);
            }
            live.insert(id, entry);
        }
    }
    live.retain(|&id, entry| {
        id != 0
            && !matches!(entry, Entry::Free)
            && !matches!(entry, Entry::Normal { offset, .. } if sections.contains(offset))
    });
    for (id, entry) in &index.stores {
        if live.get(id) == Some(entry) {
            live.remove(id);
        }
    }
    let keep_xmp = matches!(updates.xmp(), MetadataUpdate::Keep);
    if let Some((id, entry)) = &index.metadata {
        if !keep_xmp && live.get(id) == Some(entry) {
            live.remove(id);
        }
    }
    live.remove(&context.root().0);

    // The kept XMP stream's payload, which stays an item where it lands.
    let xmp = if keep_xmp {
        src.item(ItemKind::Xmp)?
            .map(|item| (item.clone(), first_offset(item)))
    } else {
        None
    };
    let mut placed_xmp = xmp.is_none();
    let mut encrypted_streams = BTreeMap::new();
    let mut objects: Vec<(u64, u32, u16)> = live
        .iter()
        .filter_map(|(&id, entry)| match *entry {
            Entry::Normal { offset, generation } => Some((offset, id, generation)),
            _ => None,
        })
        .collect();
    objects.sort_unstable();

    b.copy_segment(SegmentId::from_index(0)?)?;
    let mut position = HEADER_LEN;
    let mut entries = BTreeMap::new();
    let mut run: Vec<Text<'a>> = Vec::new();
    for (offset, id, generation) in objects {
        let end = boundaries
            .range(offset + 1..)
            .next()
            .copied()
            .ok_or_else(|| invalid("object outside the file"))?;
        if offset < HEADER_LEN {
            return Err(invalid("object inside the PDF header"));
        }
        entries.insert(
            id,
            Entry::Normal {
                offset: position,
                generation,
            },
        );
        let mut from = offset;
        if let Some((item, payload)) = &xmp {
            let len = item.len();
            if !placed_xmp && *payload >= offset && payload + len <= end {
                run.push(Text::Copy(ByteRange::new(from, payload - from)?));
                flush(&mut b, &mut run)?;
                let segment = b.shape(SegmentKind::Metadata, Name::None, 0, len, 0)?;
                b.copy(segment, Role::Payload, ByteRange::new(*payload, len)?);
                b.item(item.info().clone(), &[segment])?;
                if let Some(encrypted) = state.encrypted_streams.get(payload) {
                    encrypted_streams.insert(position + (payload - offset), encrypted.clone());
                }
                from = payload + len;
                placed_xmp = true;
            }
        }
        run.push(Text::Copy(ByteRange::new(from, end - from)?));
        position = add(position, end - offset)?;
    }
    if !placed_xmp {
        return Err(invalid("the XMP stream is not where its object is"));
    }
    for (&id, entry) in &live {
        if let Entry::Compressed { container, .. } = *entry {
            if !matches!(entries.get(&container), Some(Entry::Normal { .. })) {
                return Err(invalid("compressed object outside a kept object stream"));
            }
            entries.insert(id, *entry);
        }
    }
    let tail = write::Tail::Consolidated {
        start: position,
        entries,
    };
    let revision = write::revision(context, size, updates, &c2pa, &tail)?;
    append_revision(
        &mut b,
        &mut run,
        revision.pieces,
        updates,
        &c2pa,
        &mut encrypted_streams,
    )?;
    b.attach(PdfState {
        edit: write::State::Ready(Arc::new(revision.context)),
        encrypted: state.encrypted,
        encrypted_streams: Arc::new(encrypted_streams),
    });
    b.finish()
}

fn add(a: u64, b: u64) -> Result<u64> {
    a.checked_add(b)
        .ok_or_else(|| invalid("PDF output offset overflow"))
}

/// The offset the final `startxref` gives, which must be in the last [`TAIL`] bytes.
async fn startxref(io: &mut Io, size: u64) -> Result<u64> {
    let tail_size = size.min(TAIL);
    let tail = io.read_vec(size - tail_size, tail_size as usize).await?;
    let tail = tail.trim_ascii_end();
    let tail = tail
        .strip_suffix(b"%%EOF")
        .ok_or_else(|| invalid("missing final EOF marker"))?;
    let start = tail
        .windows(9)
        .rposition(|window| window == b"startxref")
        .ok_or_else(|| invalid("missing startxref in final 1024 bytes"))?;
    let number = &tail[start + 9..];
    if !number.first().is_some_and(|b| whitespace(*b)) {
        return Err(invalid("invalid startxref"));
    }
    unsigned(number.trim_ascii())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn the_fixture_exposes_its_xmp() {
        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/pdf_metadata.pdf"
        ))
        .unwrap();
        let s = parse(&mut Cursor::new(&bytes)).unwrap();
        assert_eq!(s.media_type(), "application/pdf");
        let xmp = s.xmp(&mut Cursor::new(&bytes)).unwrap();
        assert!(xmp.is_some_and(|x| !x.is_empty()));
    }
}
