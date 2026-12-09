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

//! Application C ABI. Handles are cimpl-tracked opaque identifiers, never Rust addresses.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::{
    ffi::{c_char, c_void},
    io::{self, Cursor, Read, Seek, SeekFrom},
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    sync::Arc,
};

use asset_io::{
    container_api::MetadataUpdate,
    execute::{Action, OwnedExecution},
    patch::{Patch, PatchWrite},
    plan::WritePlan,
    task::{Progress, ReadRequest, Task},
    HandlerRegistry, Name, Relation, Role, SegmentId, Structure, TransferEncoding, Updates,
};
use cimpl::{
    box_tracked, bytes_or_return, cstr_or_return, deref_mut_or_return, deref_or_return,
    ptr_or_return,
};
use serde_json::{json, Value};

macro_rules! ok_or_return {
    ($result:expr, $failure:expr) => {
        cimpl::ok_or_return!($result, |value| value, $failure)
    };
}

/// Opaque registry of formats compiled into this library.
pub struct AssetIoRegistry(Arc<HandlerRegistry>);
/// Opaque parsed asset, retaining its source.
pub struct AssetIoAsset {
    structure: Arc<Structure>,
    source: Source,
}
/// Opaque immutable structure snapshot, independent of its asset/updates.
pub struct AssetIoStructure(Arc<Structure>);
/// Opaque update builder. Defaults to keeping all metadata. Operations share it
/// until they finish planning; changing it meanwhile fails with `InUse`.
pub struct AssetIoUpdates(Arc<Updates>);
/// Opaque owned bytes (also used for UTF-8 JSON, without a terminating NUL).
pub struct AssetIoBuffer(Vec<u8>);

/// Read at absolute offset. Return bytes read, 0 for EOF, or a negative value for failure.
pub type AssetIoReadAt =
    Option<extern "C" fn(context: *mut c_void, offset: u64, data: *mut u8, len: usize) -> i64>;
/// Receive bytes in order, tagged with segment, role and absolute offset.
/// Tags describe the source for reads and the output for writes.
/// Return 0 after consuming the entire chunk, nonzero on failure.
pub type AssetIoChunk = Option<
    extern "C" fn(
        context: *mut c_void,
        segment: usize,
        role: u32,
        offset: u64,
        data: *const u8,
        len: usize,
    ) -> i32,
>;

enum Source {
    Memory(Cursor<Vec<u8>>),
    Callback {
        read: extern "C" fn(*mut c_void, u64, *mut u8, usize) -> i64,
        context: usize,
        size: u64,
        pos: u64,
    },
}

impl Read for Source {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Memory(c) => c.read(buf),
            Self::Callback {
                read,
                context,
                size,
                pos,
            } => {
                let len = (*size - (*pos).min(*size)).min(buf.len() as u64) as usize;
                if len == 0 {
                    return Ok(0);
                }
                let n = read(*context as *mut c_void, *pos, buf.as_mut_ptr(), len);
                if n < 0 || n as u64 > len as u64 {
                    return Err(io::Error::other(
                        "read-at callback failed or returned too many bytes",
                    ));
                }
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "read-at ended before known size",
                    ));
                }
                *pos += n as u64;
                Ok(n as usize)
            }
        }
    }
}

impl Seek for Source {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Memory(c) => c.seek(from),
            Self::Callback { size, pos, .. } => {
                let p = match from {
                    SeekFrom::Start(p) => p as i128,
                    SeekFrom::End(d) => *size as i128 + d as i128,
                    SeekFrom::Current(d) => *pos as i128 + d as i128,
                };
                if !(0..=u64::MAX as i128).contains(&p) {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek overflow"));
                }
                *pos = p as u64;
                Ok(*pos)
            }
        }
    }
}

#[derive(Debug)]
struct CoreError(asset_io::Error);
impl std::fmt::Display for CoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for CoreError {}
impl From<CoreError> for cimpl::Error {
    fn from(e: CoreError) -> Self {
        // Convert the original error to preserve its variant name.
        cimpl::Error::from_error(e.0)
    }
}

fn boundary<T>(failure: T, f: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(result) => result,
        Err(_) => {
            cimpl::Error::new("Panic", "Rust operation panicked").set_last();
            failure
        }
    }
}
fn invalid(message: &str) -> cimpl::Error {
    cimpl::Error::new("InvalidArgument", message)
}
fn buffer(bytes: Vec<u8>) -> *mut AssetIoBuffer {
    box_tracked!(AssetIoBuffer(bytes))
}
fn json_buffer(value: Value) -> *mut AssetIoBuffer {
    buffer(value.to_string().into_bytes())
}
fn range(r: asset_io::ByteRange) -> Value {
    json!({"offset": r.offset(), "length": r.len()})
}
fn role(r: Role) -> u32 {
    match r {
        Role::Header => 0,
        Role::Payload => 1,
        Role::Trailer => 2,
    }
}
fn name(n: Name) -> Value {
    match n {
        Name::None => json!({"type":"none"}),
        Name::Marker(n) => json!({"type":"marker", "value":n}),
        Name::FourCC(n) => json!({"type":"fourcc", "bytes":n}),
        Name::Id(n) => json!({"type":"id", "value":n}),
        _ => json!({"type":"future", "debug":format!("{n:?}")}),
    }
}
fn transfer(t: &TransferEncoding) -> Value {
    match t {
        TransferEncoding::Zlib {
            png_predictor_columns,
        } => json!({"type": t.as_str(), "png_predictor_columns": png_predictor_columns}),
        TransferEncoding::Unknown(name) => json!({"type": t.as_str(), "name": name}),
        t => json!({"type": t.as_str()}),
    }
}
fn relation(r: &Relation) -> Value {
    json!({"kind": r.kind().as_str(), "native": r.native(), "target": r.target()})
}
fn describe(s: &Structure) -> asset_io::Result<Value> {
    let segments = s
        .segments()
        .iter()
        .enumerate()
        .map(|(i, v)| {
            Ok(json!({
                "kind":v.kind().as_str(), "name":name(v.name()), "range":range(v.range()),
                "box_name":s.box_name(SegmentId::from_index(i)?, v),
                "regions":v.regions().map(|(r,b)|json!({"role":role(r),"range":range(b)})).collect::<Vec<_>>(),
                "subdivides":v.subdivides()
            }))
        })
        .collect::<asset_io::Result<Vec<_>>>()?;
    Ok(json!({
        "schema": 1,
        "container": s.container_id(), "media_type": s.media_type(), "size": s.total_size(),
        "trailing": s.trailing().map(range),
        "segments": segments,
        "items": s.items().map(|e|json!({
            "kind":e.kind().as_str(), "category":e.kind().category().as_str(),
            "encoding":e.encoding().as_str(), "transfer":transfer(e.transfer()), "label":e.label(), "media_type":e.media_type(),
            "jumbf_type":e.jumbf_type(), "native_type":e.native_type().map(name),
            "native_id":e.native_id(), "uri":e.uri(),
            "relations":e.relations().iter().map(relation).collect::<Vec<_>>(),
            "size":e.len(),
            "extents":e.extents().map(|p|json!({"segment":p.segment().index(),"range":range(p.range())})).collect::<Vec<_>>()
        })).collect::<Vec<_>>(),
        "subassets":s.subassets().iter().map(|a|json!({
            "range":range(a.range()),"segment_start":a.segments().start,"segment_end":a.segments().end,
            "media_type":a.media_type(),"primary":a.is_primary()
        })).collect::<Vec<_>>(),
        "regions":s.regions().map(|r|json!({"segment":r.segment.index(),"role":role(r.role),"range":range(r.range)})).collect::<Vec<_>>()
    }))
}

fn parse(reg: &HandlerRegistry, format: *const c_char, mut source: Source) -> *mut AssetIoAsset {
    let format = if format.is_null() {
        None
    } else {
        Some(cstr_or_return!(format, ptr::null_mut()))
    };
    let structure = ok_or_return!(
        Structure::parse(reg, &mut source, format.as_deref()).map_err(CoreError),
        ptr::null_mut()
    );
    box_tracked!(AssetIoAsset {
        structure: Arc::new(structure),
        source
    })
}

/// ABI version, independent of enabled format features.
#[no_mangle]
pub extern "C" fn asset_io_abi_version() -> u32 {
    1
}

/// Create a builtin registry (1), or an empty registry (0). Other values fail.
#[no_mangle]
pub extern "C" fn asset_io_registry_new(builtin: u32) -> *mut AssetIoRegistry {
    boundary(ptr::null_mut(), || {
        let r = match builtin {
            0 => Arc::new(HandlerRegistry::new()),
            1 => HandlerRegistry::builtin(),
            _ => {
                invalid("builtin must be 0 or 1").set_last();
                return ptr::null_mut();
            }
        };
        box_tracked!(AssetIoRegistry(r))
    })
}

/// Sorted JSON array of supported format strings (extensions, MIME types, aliases).
#[no_mangle]
pub extern "C" fn asset_io_registry_formats(registry: *mut AssetIoRegistry) -> *mut AssetIoBuffer {
    boundary(ptr::null_mut(), || {
        let r = deref_or_return!(registry, AssetIoRegistry, ptr::null_mut());
        json_buffer(json!(r.0.formats()))
    })
}

/// Copy input bytes and parse. NULL format detects; otherwise UTF-8 extension/MIME.
/// NULL data is allowed only when len is zero.
#[no_mangle]
pub extern "C" fn asset_io_parse_memory(
    registry: *mut AssetIoRegistry,
    format: *const c_char,
    data: *const u8,
    len: usize,
) -> *mut AssetIoAsset {
    boundary(ptr::null_mut(), || {
        let r = deref_or_return!(registry, AssetIoRegistry, ptr::null_mut());
        let bytes = if len == 0 {
            &[]
        } else {
            bytes_or_return!(data, len, "data", ptr::null_mut())
        };
        parse(&r.0, format, Source::Memory(Cursor::new(bytes.to_vec())))
    })
}

/// Parse without copying the whole input. Callback/context must outlive the asset.
#[no_mangle]
pub extern "C" fn asset_io_parse_source(
    registry: *mut AssetIoRegistry,
    format: *const c_char,
    size: u64,
    read: AssetIoReadAt,
    context: *mut c_void,
) -> *mut AssetIoAsset {
    boundary(ptr::null_mut(), || {
        let r = deref_or_return!(registry, AssetIoRegistry, ptr::null_mut());
        let read = ok_or_return!(
            read.ok_or_else(|| invalid("read callback is required")),
            ptr::null_mut()
        );
        parse(
            &r.0,
            format,
            Source::Callback {
                read,
                context: context as usize,
                size,
                pos: 0,
            },
        )
    })
}

/// Obtain an owned structure snapshot. It survives freeing the asset.
#[no_mangle]
pub extern "C" fn asset_io_asset_structure(asset: *mut AssetIoAsset) -> *mut AssetIoStructure {
    boundary(ptr::null_mut(), || {
        let a = deref_or_return!(asset, AssetIoAsset, ptr::null_mut());
        box_tracked!(AssetIoStructure(a.structure.clone()))
    })
}

/// Lossless schema-v1 JSON inspection (see README); binary names/UUIDs are byte arrays.
#[no_mangle]
pub extern "C" fn asset_io_structure_json(structure: *mut AssetIoStructure) -> *mut AssetIoBuffer {
    boundary(ptr::null_mut(), || {
        let s = deref_or_return!(structure, AssetIoStructure, ptr::null_mut());
        let value = ok_or_return!(describe(&s.0).map_err(CoreError), ptr::null_mut());
        json_buffer(value)
    })
}

/// Read a source range into an owned buffer, subject to the core's in-memory read limit.
#[no_mangle]
pub extern "C" fn asset_io_read_range(
    asset: *mut AssetIoAsset,
    offset: u64,
    len: u64,
) -> *mut AssetIoBuffer {
    boundary(ptr::null_mut(), || {
        let mut a = deref_mut_or_return!(asset, AssetIoAsset, ptr::null_mut());
        let range = ok_or_return!(
            asset_io::ByteRange::new(offset, len).map_err(CoreError),
            ptr::null_mut()
        );
        let s = a.structure.clone();
        buffer(ok_or_return!(
            s.read_range(&mut a.source, range).map_err(CoreError),
            ptr::null_mut()
        ))
    })
}

/// Stream every source byte once through the tagged callback, with bounded memory.
/// role: 0=header, 1=payload, 2=trailer. Nonzero callback results stop the read.
#[no_mangle]
pub extern "C" fn asset_io_read_stream(
    asset: *mut AssetIoAsset,
    chunk: AssetIoChunk,
    context: *mut c_void,
) -> i32 {
    boundary(-1, || {
        let mut a = deref_mut_or_return!(asset, AssetIoAsset, -1);
        let callback = ok_or_return!(
            chunk.ok_or_else(|| invalid("chunk callback is required")),
            -1
        );
        let s = a.structure.clone();
        let mut sink = |c: asset_io::Chunk<'_>| deliver(callback, context, c);
        ok_or_return!(s.read(&mut a.source, &mut sink).map_err(CoreError), -1);
        0
    })
}

/// Extract an item by declaration-order index. decoded=0: the stored bytes (extents
/// concatenated, what a hash covers); 1: the content, with the item's transfer
/// encoding (base64, Flate) undone.
#[no_mangle]
pub extern "C" fn asset_io_item_bytes(
    asset: *mut AssetIoAsset,
    index: usize,
    decoded: u32,
) -> *mut AssetIoBuffer {
    boundary(ptr::null_mut(), || {
        let mut a = deref_mut_or_return!(asset, AssetIoAsset, ptr::null_mut());
        let s = a.structure.clone();
        let e = ok_or_return!(
            s.items()
                .nth(index)
                .ok_or_else(|| invalid("item index out of range")),
            ptr::null_mut()
        );
        let result = match decoded {
            0 => s.read_item(&mut a.source, e),
            1 => s.read_content(&mut a.source, e),
            _ => {
                invalid("decoded must be 0 or 1").set_last();
                return ptr::null_mut();
            }
        };
        buffer(ok_or_return!(result.map_err(CoreError), ptr::null_mut()))
    })
}

/// Extract XMP (kind=1) or the logical C2PA manifest store (kind=2).
/// Absence is a NotFound error, not an empty buffer; ambiguity remains an error.
#[no_mangle]
pub extern "C" fn asset_io_metadata_bytes(
    asset: *mut AssetIoAsset,
    kind: u32,
) -> *mut AssetIoBuffer {
    boundary(ptr::null_mut(), || {
        let mut a = deref_mut_or_return!(asset, AssetIoAsset, ptr::null_mut());
        let s = a.structure.clone();
        let result = match kind {
            1 => s.xmp(&mut a.source),
            2 => s.c2pa_store(&mut a.source),
            _ => {
                invalid("metadata kind must be 1 (XMP) or 2 (C2PA)").set_last();
                return ptr::null_mut();
            }
        };
        let bytes = ok_or_return!(result.map_err(CoreError), ptr::null_mut());
        buffer(ok_or_return!(
            bytes.ok_or_else(|| cimpl::Error::new("NotFound", "metadata is absent")),
            ptr::null_mut()
        ))
    })
}

/// A JUMBF item's superbox type as 16 bytes, as the container recorded it while
/// parsing; NotFound if it did not (see `Item::jumbf_type`).
#[no_mangle]
pub extern "C" fn asset_io_item_jumbf_type(
    asset: *mut AssetIoAsset,
    index: usize,
) -> *mut AssetIoBuffer {
    boundary(ptr::null_mut(), || {
        let a = deref_or_return!(asset, AssetIoAsset, ptr::null_mut());
        let s = a.structure.clone();
        let e = ok_or_return!(
            s.items()
                .nth(index)
                .ok_or_else(|| invalid("item index out of range")),
            ptr::null_mut()
        );
        buffer(
            ok_or_return!(
                e.jumbf_type()
                    .ok_or_else(|| cimpl::Error::new("NotFound", "JUMBF type is absent")),
                ptr::null_mut()
            )
            .to_vec(),
        )
    })
}

#[no_mangle]
pub extern "C" fn asset_io_updates_new() -> *mut AssetIoUpdates {
    boundary(ptr::null_mut(), || {
        box_tracked!(AssetIoUpdates(Arc::new(Updates::new())))
    })
}

/// The updates to change, unless an operation still shares them.
fn updates_mut(updates: &mut Arc<Updates>) -> Result<&mut Updates, cimpl::Error> {
    Arc::get_mut(updates).ok_or_else(|| {
        cimpl::Error::new(
            "InUse",
            "the updates are in use by an operation that has not finished planning",
        )
    })
}

/// kind: 1=XMP, 2=C2PA manifest store. action: 0=keep, 1=set, 2=remove.
/// Data is copied for set; ignored otherwise. Other JUMBF is never changed.
#[no_mangle]
pub extern "C" fn asset_io_updates_metadata(
    updates: *mut AssetIoUpdates,
    kind: u32,
    action: u32,
    data: *const u8,
    len: usize,
) -> i32 {
    boundary(-1, || {
        let mut u = deref_mut_or_return!(updates, AssetIoUpdates, -1);
        if !matches!(kind, 1 | 2) || action > 2 {
            invalid("invalid metadata kind/action").set_last();
            return -1;
        }
        let u = ok_or_return!(updates_mut(&mut u.0), -1);
        let data = if action == 1 && len != 0 {
            bytes_or_return!(data, len, "data", -1).to_vec()
        } else {
            Vec::new()
        };
        let old = std::mem::take(u);
        *u = match (kind, action) {
            (1, 0) => old.keep_xmp(),
            (1, 1) => old.set_xmp(data),
            (1, 2) => old.remove_xmp(),
            (2, 0) => old.keep_c2pa(),
            (2, 1) => old.set_c2pa(data),
            (2, 2) => old.remove_c2pa(),
            _ => unreachable!(),
        };
        0
    })
}

/// Apply remove-all semantics including container-specific metadata defaults.
#[no_mangle]
pub extern "C" fn asset_io_updates_remove_all(updates: *mut AssetIoUpdates) -> i32 {
    boundary(-1, || {
        let mut u = deref_mut_or_return!(updates, AssetIoUpdates, -1);
        let u = ok_or_return!(updates_mut(&mut u.0), -1);
        *u = Updates::remove_all();
        0
    })
}

/// Mark the currently set C2PA store as an update manifest (core BMFF semantics).
#[no_mangle]
pub extern "C" fn asset_io_updates_as_update(updates: *mut AssetIoUpdates) -> i32 {
    boundary(-1, || {
        let mut u = deref_mut_or_return!(updates, AssetIoUpdates, -1);
        let u = ok_or_return!(updates_mut(&mut u.0), -1);
        if !matches!(u.c2pa(), MetadataUpdate::Set(_)) {
            invalid("set the C2PA store before as_update").set_last();
            return -1;
        }
        *u = std::mem::take(u).as_update();
        0
    })
}

/// Inspect planned OUTPUT geometry without writing or retaining borrowed plan steps.
#[no_mangle]
pub extern "C" fn asset_io_plan(
    asset: *mut AssetIoAsset,
    updates: *mut AssetIoUpdates,
) -> *mut AssetIoStructure {
    boundary(ptr::null_mut(), || {
        let mut a = deref_mut_or_return!(asset, AssetIoAsset, ptr::null_mut());
        let u = deref_or_return!(updates, AssetIoUpdates, ptr::null_mut());
        let s = a.structure.clone();
        let planned = ok_or_return!(
            s.plan(&mut a.source, &u.0).map_err(CoreError),
            ptr::null_mut()
        );
        box_tracked!(AssetIoStructure(Arc::new(planned)))
    })
}

/// Write the entire updated asset into a new owned buffer.
#[no_mangle]
pub extern "C" fn asset_io_write_memory(
    asset: *mut AssetIoAsset,
    updates: *mut AssetIoUpdates,
) -> *mut AssetIoBuffer {
    boundary(ptr::null_mut(), || {
        let mut a = deref_mut_or_return!(asset, AssetIoAsset, ptr::null_mut());
        let u = deref_or_return!(updates, AssetIoUpdates, ptr::null_mut());
        let s = a.structure.clone();
        let mut bytes = Vec::new();
        ok_or_return!(
            s.write(&mut a.source, &mut bytes, &u.0, &mut asset_io::NullSink)
                .map_err(CoreError),
            ptr::null_mut()
        );
        buffer(bytes)
    })
}

/// Stream output once through the tagged callback. No output-sized allocation.
/// role: 0=header, 1=payload, 2=trailer. On failure output may be partial.
#[no_mangle]
pub extern "C" fn asset_io_write_stream(
    asset: *mut AssetIoAsset,
    updates: *mut AssetIoUpdates,
    chunk: AssetIoChunk,
    context: *mut c_void,
) -> i32 {
    boundary(-1, || {
        let mut a = deref_mut_or_return!(asset, AssetIoAsset, -1);
        let u = deref_or_return!(updates, AssetIoUpdates, -1);
        let callback = ok_or_return!(
            chunk.ok_or_else(|| invalid("chunk callback is required")),
            -1
        );
        let s = a.structure.clone();
        let mut sink = |c: asset_io::Chunk<'_>| deliver(callback, context, c);
        ok_or_return!(
            s.write(&mut a.source, &mut io::sink(), &u.0, &mut sink)
                .map_err(CoreError),
            -1
        );
        0
    })
}

fn deliver(
    callback: extern "C" fn(*mut c_void, usize, u32, u64, *const u8, usize) -> i32,
    context: *mut c_void,
    c: asset_io::Chunk<'_>,
) -> asset_io::Result<()> {
    if callback(
        context,
        c.segment.index(),
        role(c.role),
        c.offset,
        c.data.as_ptr(),
        c.data.len(),
    ) == 0
    {
        Ok(())
    } else {
        Err(asset_io::Error::Io(io::Error::other(
            "chunk callback failed",
        )))
    }
}

// ----------------------------------------------------------------------------
// Caller-driven operations
// ----------------------------------------------------------------------------

/// `asset_io_op_step`: supply source bytes (see `asset_io_op_read_request`).
pub const ASSET_IO_EVENT_READ: i32 = 1;
/// `asset_io_op_step`: consume output bytes (see `asset_io_op_write_data`).
pub const ASSET_IO_EVENT_WRITE: i32 = 2;
/// `asset_io_op_step`: no I/O needed; step again when convenient.
pub const ASSET_IO_EVENT_YIELD: i32 = 3;
/// `asset_io_op_step`: finished; take the result, if any.
pub const ASSET_IO_EVENT_DONE: i32 = 4;

/// Zero bytes for a patch's zero-fill.
static ZEROS: [u8; 64 * 1024] = [0; 64 * 1024];

/// What an operation's task produces.
enum Output {
    Structure(Structure),
    Bytes(Option<Vec<u8>>),
    Patch(Patch<'static>),
}

/// What a finished operation holds for `asset_io_op_take_*`.
enum Finished {
    Structure(Arc<Structure>),
    Bytes(Option<Vec<u8>>),
}

enum Phase {
    Task(Task<'static, Output>),
    /// Planning, then either finishing with the planned structure or executing.
    Plan {
        task: Task<'static, WritePlan<'static>>,
        execute: bool,
    },
    Execute(Box<OwnedExecution<'static>>),
    Patch {
        patch: Patch<'static>,
        /// The next write, and how much of it has been handed out.
        next: usize,
        done: u64,
    },
    Done(Option<Finished>),
    Failed,
}

enum Pending {
    None,
    Task {
        req: ReadRequest<'static>,
        lent: bool,
    },
    Execute {
        offset: u64,
        len: usize,
    },
}

/// One write event: where its bytes land and where they are.
#[derive(Clone, Copy)]
struct Tag {
    segment: usize,
    role: u32,
    offset: u64,
    /// Start within the execution's write data, or the patch write's data.
    start: usize,
    len: usize,
}

enum Current {
    None,
    /// The write of `tags[index]` of the current execution write.
    Execute(usize),
    /// Bytes of the patch write at `write`.
    PatchBytes {
        write: usize,
        tag: Tag,
    },
    PatchZeros(Tag),
}

/// Opaque caller-driven operation: parsing, reading, planning, writing or
/// patching, with every byte of I/O done by the caller (see README).
pub struct AssetIoOp {
    phase: Phase,
    pending: Pending,
    current: Current,
    tags: Vec<Tag>,
    /// The asset a patch is written into, to tag its writes.
    target: Option<Arc<Structure>>,
}

enum Flow<T> {
    Event(i32),
    Done(T),
}

impl AssetIoOp {
    fn new(phase: Phase) -> Self {
        Self {
            phase,
            pending: Pending::None,
            current: Current::None,
            tags: Vec::new(),
            target: None,
        }
    }

    fn fail(&mut self, e: asset_io::Error) -> cimpl::Error {
        self.phase = Phase::Failed;
        self.pending = Pending::None;
        self.current = Current::None;
        CoreError(e).into()
    }

    /// Resume `task`, keeping a read it asks for until the caller completes it.
    fn resume<T>(task: &mut Task<'static, T>, pending: &mut Pending) -> asset_io::Result<Flow<T>> {
        Ok(match task.resume()? {
            Progress::Read(req) => {
                *pending = Pending::Task {
                    req: req.into_owned(),
                    lent: false,
                };
                Flow::Event(ASSET_IO_EVENT_READ)
            }
            Progress::Yield => Flow::Event(ASSET_IO_EVENT_YIELD),
            Progress::Done(value) => Flow::Done(value),
            _ => Flow::Event(ASSET_IO_EVENT_YIELD),
        })
    }

    fn step(&mut self) -> Result<i32, cimpl::Error> {
        if !matches!(self.pending, Pending::None) {
            return Err(invalid("complete the pending read before stepping"));
        }
        if let Current::Execute(index) = self.current {
            if index + 1 < self.tags.len() {
                self.current = Current::Execute(index + 1);
                return Ok(ASSET_IO_EVENT_WRITE);
            }
        }
        self.current = Current::None;
        loop {
            let next = match &mut self.phase {
                Phase::Task(task) => match Self::resume(task, &mut self.pending) {
                    Ok(Flow::Event(event)) => return Ok(event),
                    Ok(Flow::Done(Output::Structure(s))) => {
                        Phase::Done(Some(Finished::Structure(Arc::new(s))))
                    }
                    Ok(Flow::Done(Output::Bytes(b))) => Phase::Done(Some(Finished::Bytes(b))),
                    Ok(Flow::Done(Output::Patch(patch))) => Phase::Patch {
                        patch,
                        next: 0,
                        done: 0,
                    },
                    Err(e) => return Err(self.fail(e)),
                },
                Phase::Plan { task, execute } => match Self::resume(task, &mut self.pending) {
                    Ok(Flow::Event(event)) => return Ok(event),
                    Ok(Flow::Done(plan)) if *execute => {
                        Phase::Execute(Box::new(plan.into_execution()))
                    }
                    Ok(Flow::Done(plan)) => {
                        Phase::Done(Some(Finished::Structure(Arc::new(plan.into_structure()))))
                    }
                    Err(e) => return Err(self.fail(e)),
                },
                Phase::Execute(execution) => {
                    let mut tags = Vec::new();
                    let mut start = 0usize;
                    let mut sink = |c: asset_io::Chunk<'_>| {
                        tags.push(Tag {
                            segment: c.segment.index(),
                            role: role(c.role),
                            offset: c.offset,
                            start,
                            len: c.data.len(),
                        });
                        start += c.data.len();
                        Ok(())
                    };
                    let action = match execution.step(&mut sink) {
                        Ok(Action::Read { offset, buf }) => Some(Some((offset, buf.len()))),
                        Ok(Action::Write(_)) => Some(None),
                        Ok(Action::Done) => None,
                        Ok(_) => return Err(invalid("unsupported execution action")),
                        Err(e) => return Err(self.fail(e)),
                    };
                    drop(sink);
                    match action {
                        Some(Some((offset, len))) => {
                            self.pending = Pending::Execute { offset, len };
                            return Ok(ASSET_IO_EVENT_READ);
                        }
                        Some(None) if tags.is_empty() => continue,
                        Some(None) => {
                            self.tags = tags;
                            self.current = Current::Execute(0);
                            return Ok(ASSET_IO_EVENT_WRITE);
                        }
                        None => {
                            let Phase::Execute(execution) =
                                std::mem::replace(&mut self.phase, Phase::Failed)
                            else {
                                unreachable!("the phase was just matched")
                            };
                            let output = (*execution).into_plan().into_structure();
                            Phase::Done(Some(Finished::Structure(Arc::new(output))))
                        }
                    }
                }
                Phase::Patch { patch, next, done } => {
                    let Some(write) = patch.get(*next) else {
                        self.phase = Phase::Done(None);
                        return Ok(ASSET_IO_EVENT_DONE);
                    };
                    let target = self.target.as_deref();
                    match write {
                        PatchWrite::Bytes { offset, data } => {
                            let (segment, role) = locate(target, offset);
                            self.current = Current::PatchBytes {
                                write: *next,
                                tag: Tag {
                                    segment,
                                    role,
                                    offset,
                                    start: 0,
                                    len: data.len(),
                                },
                            };
                            *next += 1;
                        }
                        PatchWrite::Zeros { offset, len } => {
                            let n = (len - *done).min(ZEROS.len() as u64);
                            let at = offset + *done;
                            let (segment, role) = locate(target, at);
                            self.current = Current::PatchZeros(Tag {
                                segment,
                                role,
                                offset: at,
                                start: 0,
                                len: n as usize,
                            });
                            *done += n;
                            if *done == len {
                                *next += 1;
                                *done = 0;
                            }
                        }
                        _ => return Err(invalid("unsupported patch write")),
                    }
                    return Ok(ASSET_IO_EVENT_WRITE);
                }
                Phase::Done(_) => return Ok(ASSET_IO_EVENT_DONE),
                Phase::Failed => return Err(invalid("the operation has already failed")),
            };
            self.phase = next;
        }
    }

    fn read_request(&self) -> Result<(u64, usize, usize), cimpl::Error> {
        match &self.pending {
            Pending::Task { req, .. } => Ok((req.offset(), req.min_len(), req.window_len())),
            Pending::Execute { offset, len } => Ok((*offset, *len, *len)),
            Pending::None => Err(invalid("no read is pending")),
        }
    }

    fn read_buffer(&mut self) -> Result<&mut [u8], cimpl::Error> {
        match &mut self.pending {
            Pending::Task { req, lent } => {
                let window = req.window_len();
                let buf = req.buffer();
                buf.clear();
                buf.resize(window, 0);
                *lent = true;
                Ok(buf)
            }
            Pending::Execute { .. } => match &mut self.phase {
                Phase::Execute(execution) => execution
                    .read_buffer()
                    .ok_or_else(|| invalid("no read is pending")),
                _ => Err(invalid("no read is pending")),
            },
            Pending::None => Err(invalid("no read is pending")),
        }
    }

    /// Complete the pending read with `len` bytes, already in the buffer
    /// (`data` is `None`) or copied from `data`.
    fn complete(&mut self, len: usize, data: Option<&[u8]>) -> Result<(), cimpl::Error> {
        match &mut self.pending {
            Pending::Task { req, lent } => {
                if len > req.window_len() {
                    return Err(invalid("more bytes than the read asked for"));
                }
                let buf = req.buffer();
                match data {
                    Some(data) => {
                        buf.clear();
                        buf.extend_from_slice(data);
                    }
                    None if *lent => buf.truncate(len),
                    None => return Err(invalid("borrow the read buffer before committing")),
                }
            }
            Pending::Execute { len: wanted, .. } => {
                if len != *wanted {
                    let e = asset_io::Error::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "read supplied fewer or more bytes than requested",
                    ));
                    return Err(self.fail(e));
                }
                if let Some(data) = data {
                    self.read_buffer()?.copy_from_slice(data);
                }
            }
            Pending::None => return Err(invalid("no read is pending")),
        }
        self.pending = Pending::None;
        Ok(())
    }

    fn write_data(&self) -> Result<(&[u8], Tag), cimpl::Error> {
        let none = || invalid("no write is pending");
        match (&self.current, &self.phase) {
            (Current::Execute(index), Phase::Execute(execution)) => {
                let tag = *self.tags.get(*index).ok_or_else(none)?;
                let data = execution.write_data().ok_or_else(none)?;
                Ok((&data[tag.start..tag.start + tag.len], tag))
            }
            (Current::PatchBytes { write, tag }, Phase::Patch { patch, .. }) => {
                match patch.get(*write) {
                    Some(PatchWrite::Bytes { data, .. }) => Ok((data, *tag)),
                    _ => Err(none()),
                }
            }
            (Current::PatchZeros(tag), Phase::Patch { .. }) => Ok((&ZEROS[..tag.len], *tag)),
            _ => Err(none()),
        }
    }

    fn take(&mut self) -> Result<Finished, cimpl::Error> {
        match &mut self.phase {
            Phase::Done(result) => result
                .take()
                .ok_or_else(|| invalid("the operation has no result to take")),
            _ => Err(invalid("the operation has not finished")),
        }
    }
}

/// The segment index and role of `offset` in `structure`, or all ones if unknown.
fn locate(structure: Option<&Structure>, offset: u64) -> (usize, u32) {
    let unknown = (usize::MAX, u32::MAX);
    let Some(s) = structure else { return unknown };
    let index = s
        .segments()
        .partition_point(|seg| seg.range().end() <= offset);
    let Some(seg) = s.segments().get(index) else {
        return unknown;
    };
    seg.regions()
        .find(|(_, r)| r.offset() <= offset && offset < r.end())
        .map_or(unknown, |(r, _)| (index, role(r)))
}

fn op(phase: Phase) -> *mut AssetIoOp {
    box_tracked!(AssetIoOp::new(phase))
}

fn task<F>(total: u64, f: impl FnOnce(asset_io::io::Io) -> F) -> Phase
where
    F: std::future::Future<Output = asset_io::Result<Output>> + Send + 'static,
{
    Phase::Task(Task::new(total, f))
}

/// Parse a source of `size` bytes, with every read done by the caller. NULL
/// format detects. Result: `asset_io_op_take_structure`.
#[no_mangle]
pub extern "C" fn asset_io_op_parse(
    registry: *mut AssetIoRegistry,
    format: *const c_char,
    size: u64,
) -> *mut AssetIoOp {
    boundary(ptr::null_mut(), || {
        let r = deref_or_return!(registry, AssetIoRegistry, ptr::null_mut());
        let format = if format.is_null() {
            None
        } else {
            Some(cstr_or_return!(format, ptr::null_mut()))
        };
        let registry = Arc::clone(&r.0);
        op(task(size, move |mut io| async move {
            Structure::parse_async(&registry, &mut io, format.as_deref())
                .await
                .map(Output::Structure)
        }))
    })
}

/// Read an item by declaration-order index; decoded as for `asset_io_item_bytes`.
/// Result: `asset_io_op_take_buffer`.
#[no_mangle]
pub extern "C" fn asset_io_op_item_bytes(
    structure: *mut AssetIoStructure,
    index: usize,
    decoded: u32,
) -> *mut AssetIoOp {
    boundary(ptr::null_mut(), || {
        let s = deref_or_return!(structure, AssetIoStructure, ptr::null_mut());
        if s.0.items().nth(index).is_none() {
            invalid("item index out of range").set_last();
            return ptr::null_mut();
        }
        if decoded > 1 {
            invalid("decoded must be 0 or 1").set_last();
            return ptr::null_mut();
        }
        let s = Arc::clone(&s.0);
        op(task(s.total_size(), move |mut io| async move {
            let item = s
                .items()
                .nth(index)
                .ok_or(asset_io::Error::NotFound { what: "item" })?;
            let bytes = if decoded == 1 {
                s.read_content_async(&mut io, item).await?
            } else {
                s.read_item_async(&mut io, item).await?
            };
            Ok(Output::Bytes(Some(bytes)))
        }))
    })
}

/// Read the logical C2PA manifest store, as `asset_io_metadata_bytes` kind 2.
/// Result: `asset_io_op_take_buffer` (NotFound when absent).
#[no_mangle]
pub extern "C" fn asset_io_op_c2pa_store(structure: *mut AssetIoStructure) -> *mut AssetIoOp {
    boundary(ptr::null_mut(), || {
        let s = Arc::clone(&deref_or_return!(structure, AssetIoStructure, ptr::null_mut()).0);
        op(task(s.total_size(), move |mut io| async move {
            s.c2pa_store_async(&mut io).await.map(Output::Bytes)
        }))
    })
}

fn plan_op(
    structure: *mut AssetIoStructure,
    updates: *mut AssetIoUpdates,
    execute: bool,
) -> *mut AssetIoOp {
    let s = Arc::clone(&deref_or_return!(structure, AssetIoStructure, ptr::null_mut()).0);
    let u = Arc::clone(&deref_or_return!(updates, AssetIoUpdates, ptr::null_mut()).0);
    op(Phase::Plan {
        task: s.write_plan_task_owned(u),
        execute,
    })
}

/// Plan the output of `updates`, reading the source as needed.
/// Result: `asset_io_op_take_structure` (the planned output).
#[no_mangle]
pub extern "C" fn asset_io_op_plan(
    structure: *mut AssetIoStructure,
    updates: *mut AssetIoUpdates,
) -> *mut AssetIoOp {
    boundary(ptr::null_mut(), || plan_op(structure, updates, false))
}

/// Write the asset with `updates` applied: READ events ask for source bytes,
/// WRITE events give the output in order from offset 0, tagged with its segment
/// and role. Result: `asset_io_op_take_structure` (the output).
#[no_mangle]
pub extern "C" fn asset_io_op_write(
    structure: *mut AssetIoStructure,
    updates: *mut AssetIoUpdates,
) -> *mut AssetIoOp {
    boundary(ptr::null_mut(), || plan_op(structure, updates, true))
}

/// Fill the C2PA store's placeholder in place with the whole `store` (copied):
/// READ events ask for bytes of the asset, WRITE events give bytes to write at
/// absolute offsets of the same asset, tagged with the segment and role of
/// their first byte. Fails, before any WRITE, if the store does not fit
/// exactly. No result.
#[no_mangle]
pub extern "C" fn asset_io_op_patch_c2pa(
    structure: *mut AssetIoStructure,
    store: *const u8,
    len: usize,
) -> *mut AssetIoOp {
    boundary(ptr::null_mut(), || {
        let s = Arc::clone(&deref_or_return!(structure, AssetIoStructure, ptr::null_mut()).0);
        let store = if len == 0 {
            Vec::new()
        } else {
            bytes_or_return!(store, len, "store", ptr::null_mut()).to_vec()
        };
        let target = Arc::clone(&s);
        let mut op = AssetIoOp::new(task(s.total_size(), move |mut io| async move {
            let patch = s.c2pa_store_patch_async(&mut io, &store).await?;
            Ok(Output::Patch(patch.into_owned()))
        }));
        op.target = Some(target);
        box_tracked!(op)
    })
}

/// Advance an operation. Returns an ASSET_IO_EVENT_* value, or -1 on error.
/// Errors are final, except stepping with a read still pending.
#[no_mangle]
pub extern "C" fn asset_io_op_step(op: *mut AssetIoOp) -> i32 {
    boundary(-1, || {
        let mut o = deref_mut_or_return!(op, AssetIoOp, -1);
        ok_or_return!(o.step(), -1)
    })
}

/// The pending read: offset, fewest bytes the operation can go on with, and most
/// it wants. Output pointers may be NULL.
#[no_mangle]
pub extern "C" fn asset_io_op_read_request(
    op: *mut AssetIoOp,
    offset: *mut u64,
    min_len: *mut usize,
    max_len: *mut usize,
) -> i32 {
    boundary(-1, || {
        let o = deref_mut_or_return!(op, AssetIoOp, -1);
        let (at, min, max) = ok_or_return!(o.read_request(), -1);
        unsafe {
            if !offset.is_null() {
                *offset = at;
            }
            if !min_len.is_null() {
                *min_len = min;
            }
            if !max_len.is_null() {
                *max_len = max;
            }
        }
        0
    })
}

/// Borrow the pending read's buffer, `*capacity` bytes, to fill in place, then
/// call `asset_io_op_read_commit`. Valid until the commit or the next step.
#[no_mangle]
pub extern "C" fn asset_io_op_read_buffer(op: *mut AssetIoOp, capacity: *mut usize) -> *mut u8 {
    boundary(ptr::null_mut(), || {
        ptr_or_return!(capacity, ptr::null_mut());
        unsafe {
            *capacity = 0;
        }
        let mut o = deref_mut_or_return!(op, AssetIoOp, ptr::null_mut());
        let buf = ok_or_return!(o.read_buffer(), ptr::null_mut());
        unsafe {
            *capacity = buf.len();
        }
        buf.as_mut_ptr()
    })
}

/// Complete the pending read with the first `len` bytes of its buffer. Fewer
/// than the minimum is an unexpected end of the source.
#[no_mangle]
pub extern "C" fn asset_io_op_read_commit(op: *mut AssetIoOp, len: usize) -> i32 {
    boundary(-1, || {
        let mut o = deref_mut_or_return!(op, AssetIoOp, -1);
        ok_or_return!(o.complete(len, None), -1);
        0
    })
}

/// Complete the pending read by copying `len` bytes from `data`.
#[no_mangle]
pub extern "C" fn asset_io_op_read_supply(op: *mut AssetIoOp, data: *const u8, len: usize) -> i32 {
    boundary(-1, || {
        let mut o = deref_mut_or_return!(op, AssetIoOp, -1);
        let data = if len == 0 {
            &[]
        } else {
            bytes_or_return!(data, len, "data", -1)
        };
        ok_or_return!(o.complete(len, Some(data)), -1);
        0
    })
}

/// The current WRITE event's bytes, borrowed until the next step: `*len` bytes
/// at absolute `*offset`, in segment `*segment` with `*role` (0=header,
/// 1=payload, 2=trailer; all ones if unknown). Output pointers other than
/// `len` may be NULL.
#[no_mangle]
pub extern "C" fn asset_io_op_write_data(
    op: *mut AssetIoOp,
    len: *mut usize,
    offset: *mut u64,
    segment: *mut usize,
    role: *mut u32,
) -> *const u8 {
    boundary(ptr::null(), || {
        ptr_or_return!(len, ptr::null());
        unsafe {
            *len = 0;
        }
        let o = deref_mut_or_return!(op, AssetIoOp, ptr::null());
        let (data, tag) = ok_or_return!(o.write_data(), ptr::null());
        unsafe {
            *len = data.len();
            if !offset.is_null() {
                *offset = tag.offset;
            }
            if !segment.is_null() {
                *segment = tag.segment;
            }
            if !role.is_null() {
                *role = tag.role;
            }
        }
        data.as_ptr()
    })
}

/// Take a finished parse, plan or write's structure, once.
#[no_mangle]
pub extern "C" fn asset_io_op_take_structure(op: *mut AssetIoOp) -> *mut AssetIoStructure {
    boundary(ptr::null_mut(), || {
        let mut o = deref_mut_or_return!(op, AssetIoOp, ptr::null_mut());
        match ok_or_return!(o.take(), ptr::null_mut()) {
            Finished::Structure(s) => box_tracked!(AssetIoStructure(s)),
            Finished::Bytes(b) => {
                o.phase = Phase::Done(Some(Finished::Bytes(b)));
                invalid("the operation's result is bytes").set_last();
                ptr::null_mut()
            }
        }
    })
}

/// Take a finished read's bytes, once. NotFound if the metadata is absent.
#[no_mangle]
pub extern "C" fn asset_io_op_take_buffer(op: *mut AssetIoOp) -> *mut AssetIoBuffer {
    boundary(ptr::null_mut(), || {
        let mut o = deref_mut_or_return!(op, AssetIoOp, ptr::null_mut());
        match ok_or_return!(o.take(), ptr::null_mut()) {
            Finished::Bytes(Some(bytes)) => buffer(bytes),
            Finished::Bytes(None) => {
                cimpl::Error::new("NotFound", "metadata is absent").set_last();
                ptr::null_mut()
            }
            Finished::Structure(s) => {
                o.phase = Phase::Done(Some(Finished::Structure(s)));
                invalid("the operation's result is a structure").set_last();
                ptr::null_mut()
            }
        }
    })
}

/// Borrow buffer storage until free. out_len is required and zeroed on handle failure.
/// A successful empty buffer has a non-NULL pointer and length zero.
#[no_mangle]
pub extern "C" fn asset_io_buffer_data(
    buffer: *mut AssetIoBuffer,
    out_len: *mut usize,
) -> *const u8 {
    boundary(ptr::null(), || {
        ptr_or_return!(out_len, ptr::null());
        unsafe {
            *out_len = 0;
        }
        let b = deref_or_return!(buffer, AssetIoBuffer, ptr::null());
        unsafe {
            *out_len = b.0.len();
        }
        b.0.as_ptr()
    })
}

/// Copy thread-local last error to owned UTF-8 bytes; NULL if none. Does not clear it.
#[no_mangle]
pub extern "C" fn asset_io_last_error() -> *mut AssetIoBuffer {
    boundary(ptr::null_mut(), || {
        cimpl::Error::last_message()
            .map(|e| buffer(e.into_bytes()))
            .unwrap_or(ptr::null_mut())
    })
}

/// Release any handle/buffer created by THIS library. NULL succeeds; invalid/double free fails.
#[no_mangle]
pub extern "C" fn asset_io_free(handle: *mut c_void) -> i32 {
    boundary(-1, || cimpl::cimpl_free(handle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_encodings_have_one_json_shape() {
        assert_eq!(
            transfer(&TransferEncoding::Identity),
            json!({"type": "identity"})
        );
        assert_eq!(
            transfer(&TransferEncoding::Zlib {
                png_predictor_columns: Some(3)
            }),
            json!({"type": "zlib", "png_predictor_columns": 3})
        );
        assert_eq!(
            transfer(&TransferEncoding::Zlib {
                png_predictor_columns: None
            }),
            json!({"type": "zlib", "png_predictor_columns": null})
        );
        assert_eq!(
            transfer(&TransferEncoding::unknown("x-lzma").unwrap()),
            json!({"type": "unknown", "name": "x-lzma"})
        );
        assert_eq!(
            transfer(&TransferEncoding::Brotli),
            json!({"type": "brotli"})
        );
    }

    #[test]
    fn empty_buffer_and_panic_boundary() {
        let p = buffer(Vec::new());
        let mut len = usize::MAX;
        assert!(!asset_io_buffer_data(p, &mut len).is_null());
        assert_eq!(len, 0);
        assert!(asset_io_buffer_data(p, ptr::null_mut()).is_null());
        assert_eq!(asset_io_free(p.cast()), 0);
        assert!(asset_io_buffer_data(p, &mut len).is_null());
        assert_eq!(len, 0);
        assert_eq!(boundary(-1, || panic!("test unwind")), -1);
        assert!(cimpl::Error::last_message().unwrap().starts_with("Panic:"));
    }

    #[test]
    fn active_free_defers_destruction_and_invalidates_id() {
        let p = asset_io_updates_new();
        let guard = cimpl::checkout_exclusive::<AssetIoUpdates>(p).unwrap();
        assert_eq!(asset_io_free(p.cast()), 0);
        assert_eq!(asset_io_updates_remove_all(p), -1);
        assert!(matches!(guard.0.xmp(), MetadataUpdate::Keep));
        drop(guard);
        assert_eq!(asset_io_free(p.cast()), -1);
    }
}
