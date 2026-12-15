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

//! Caller-driven operations for JavaScript. Rust computes; JavaScript owns all
//! I/O and all async scheduling.
//!
//! Every call is synchronous and returns before JavaScript awaits anything. No
//! JavaScript callback, Rust executor or WASI filesystem is involved. Bytes
//! cross the boundary by copy: a view of Wasm memory would be invalidated if
//! memory grew while JavaScript awaited its I/O.

use std::sync::Arc;

use asset_io::{
    operation::{self, Event},
    HandlerRegistry, Role,
};
use serde_json::{json, Value};
use wasm_bindgen::prelude::*;

fn js_error(e: asset_io::Error) -> JsError {
    JsError::new(&e.to_string())
}

/// An absolute read: offset (a bigint), and the fewest and most bytes wanted.
#[wasm_bindgen]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadRequest {
    pub offset: u64,
    pub min_len: usize,
    pub max_len: usize,
}

/// A parsed asset's structure: geometry only, no bytes and no source.
#[wasm_bindgen(js_name = Structure)]
pub struct JsStructure(Arc<asset_io::Structure>);

#[wasm_bindgen(js_class = Structure)]
impl JsStructure {
    /// Size of the asset, a bigint.
    #[wasm_bindgen(getter)]
    pub fn size(&self) -> u64 {
        self.0.total_size()
    }

    /// The geometry summary; see the README.
    #[wasm_bindgen(js_name = summaryJson)]
    pub fn summary_json(&self) -> String {
        inspection_summary(&self.0).to_string()
    }
}

/// Metadata changes for a write. Defaults to keeping everything. An operation
/// shares it until planning finishes; changing it meanwhile throws.
#[wasm_bindgen(js_name = Updates)]
pub struct JsUpdates(Arc<asset_io::Updates>);

#[wasm_bindgen(js_class = Updates)]
impl JsUpdates {
    #[wasm_bindgen(constructor)]
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(Arc::new(asset_io::Updates::new()))
    }

    /// Replace or add the XMP packet (copied).
    #[wasm_bindgen(js_name = setXmp)]
    pub fn set_xmp(&mut self, xmp: &[u8]) -> Result<(), JsError> {
        self.change(|u| u.set_xmp(xmp.to_vec()))
    }

    /// Remove the XMP packet.
    #[wasm_bindgen(js_name = removeXmp)]
    pub fn remove_xmp(&mut self) -> Result<(), JsError> {
        self.change(asset_io::Updates::remove_xmp)
    }

    /// Replace or add the C2PA manifest store (copied).
    #[wasm_bindgen(js_name = setC2pa)]
    pub fn set_c2pa(&mut self, store: &[u8]) -> Result<(), JsError> {
        self.change(|u| u.set_c2pa(store.to_vec()))
    }

    /// Remove the C2PA manifest store.
    #[wasm_bindgen(js_name = removeC2pa)]
    pub fn remove_c2pa(&mut self) -> Result<(), JsError> {
        self.change(asset_io::Updates::remove_c2pa)
    }
}

impl JsUpdates {
    fn change(
        &mut self,
        f: impl FnOnce(asset_io::Updates) -> asset_io::Updates,
    ) -> Result<(), JsError> {
        let updates = Arc::get_mut(&mut self.0)
            .ok_or_else(|| JsError::new("updates are in use by an operation that is planning"))?;
        *updates = f(std::mem::take(updates));
        Ok(())
    }
}

/// One operation (parse, read, plan, write or patch) run one event at a time.
/// JavaScript performs every read and write, awaiting its own I/O between
/// steps. Free it to cancel.
#[wasm_bindgen]
pub struct Operation {
    op: operation::Operation,
    failure: Option<String>,
}

impl Operation {
    fn new(op: operation::Operation) -> Self {
        Self { op, failure: None }
    }

    fn check(&self) -> Result<(), JsError> {
        match &self.failure {
            Some(message) => Err(JsError::new(message)),
            None => Ok(()),
        }
    }

    fn chunk(&self) -> Result<operation::WriteChunk<'_>, JsError> {
        self.check()?;
        self.op
            .write_data()
            .ok_or_else(|| JsError::new("no write is pending"))
    }
}

#[wasm_bindgen]
impl Operation {
    /// Parse a source of `size` (a bigint) bytes with the built-in handlers.
    /// Undefined format detects; otherwise an extension or MIME type.
    /// Result: `takeStructure()`.
    pub fn parse(size: u64, format: Option<String>) -> Operation {
        Self::new(operation::Operation::parse(
            HandlerRegistry::builtin(),
            size,
            format,
        ))
    }

    /// Read the item at `index` of the summary's items: its content if
    /// `decoded`, else its stored bytes. Result: `takeBytes()`.
    #[wasm_bindgen(js_name = readItem)]
    pub fn read_item(
        structure: &JsStructure,
        index: usize,
        decoded: bool,
    ) -> Result<Operation, JsError> {
        operation::Operation::read_item(Arc::clone(&structure.0), index, decoded)
            .map(Self::new)
            .map_err(js_error)
    }

    /// Read the C2PA manifest store. Result: `takeBytes()`, undefined if absent.
    #[wasm_bindgen(js_name = c2paStore)]
    pub fn c2pa_store(structure: &JsStructure) -> Operation {
        Self::new(operation::Operation::c2pa_store(Arc::clone(&structure.0)))
    }

    /// Plan the output of `updates`. Result: `takeStructure()`, the planned
    /// output.
    pub fn plan(structure: &JsStructure, updates: &JsUpdates) -> Operation {
        Self::new(operation::Operation::plan(
            Arc::clone(&structure.0),
            Arc::clone(&updates.0),
        ))
    }

    /// Write the asset with `updates` applied, in order from offset 0.
    /// Result: `takeStructure()`, the output's structure.
    pub fn write(structure: &JsStructure, updates: &JsUpdates) -> Operation {
        Self::new(operation::Operation::write(
            Arc::clone(&structure.0),
            Arc::clone(&updates.0),
        ))
    }

    /// Fill the C2PA store's placeholder in place with the whole `store`
    /// (copied). Reads all come first; writes are at absolute offsets of the
    /// same asset. No result.
    #[wasm_bindgen(js_name = patchC2pa)]
    pub fn patch_c2pa(structure: &JsStructure, store: &[u8]) -> Operation {
        Self::new(operation::Operation::patch_c2pa_store(
            Arc::clone(&structure.0),
            store.to_vec(),
        ))
    }

    /// Carry on until JavaScript is needed: "read", "write", "yield" or "done".
    /// Errors throw and are final, except stepping with a read pending.
    pub fn step(&mut self) -> Result<String, JsError> {
        self.check()?;
        Ok(match self.op.step().map_err(js_error)? {
            Event::Read => "read",
            Event::Write => "write",
            Event::Done => "done",
            _ => "yield",
        }
        .into())
    }

    /// The pending read, or undefined.
    #[wasm_bindgen(js_name = readRequest)]
    pub fn read_request(&self) -> Option<ReadRequest> {
        self.op.read_request().map(|r| ReadRequest {
            offset: r.offset,
            min_len: r.min_len,
            max_len: r.max_len,
        })
    }

    /// Complete the pending read with a copy of `bytes`. More than `max_len`
    /// throws and leaves the read pending; fewer than `min_len` is an
    /// unexpected end of the source.
    pub fn supply(&mut self, bytes: &[u8]) -> Result<(), JsError> {
        self.check()?;
        self.op.supply_read(bytes).map_err(js_error)
    }

    /// Fail the operation with a host I/O error; later calls throw it.
    pub fn fail(&mut self, message: String) {
        self.failure = Some(format!("host I/O failed: {message}"));
    }

    /// Where the pending write goes, a bigint: in the output for a write, in
    /// the asset for a patch.
    #[wasm_bindgen(js_name = writeOffset)]
    pub fn write_offset(&self) -> Result<u64, JsError> {
        Ok(self.chunk()?.offset)
    }

    /// A copy of the pending write's bytes.
    #[wasm_bindgen(js_name = writeData)]
    pub fn write_data(&self) -> Result<Vec<u8>, JsError> {
        Ok(self.chunk()?.data.to_vec())
    }

    /// The segment index of the pending write, if known.
    #[wasm_bindgen(js_name = writeSegment)]
    pub fn write_segment(&self) -> Result<Option<usize>, JsError> {
        Ok(self.chunk()?.segment.map(|s| s.index()))
    }

    /// The role of the pending write ("header", "payload" or "trailer"), if
    /// known.
    #[wasm_bindgen(js_name = writeRole)]
    pub fn write_role(&self) -> Result<Option<String>, JsError> {
        Ok(self.chunk()?.role.map(|r| role(r).into()))
    }

    /// Take a finished parse, plan or write's structure, once.
    #[wasm_bindgen(js_name = takeStructure)]
    pub fn take_structure(&mut self) -> Result<JsStructure, JsError> {
        self.check()?;
        let structure = self.op.take_structure().map_err(js_error)?;
        Ok(JsStructure(Arc::new(structure)))
    }

    /// Take a finished read's bytes, once; undefined if the metadata is absent.
    #[wasm_bindgen(js_name = takeBytes)]
    pub fn take_bytes(&mut self) -> Result<Option<Vec<u8>>, JsError> {
        self.check()?;
        self.op.take_bytes().map_err(js_error)
    }
}

fn role(role: Role) -> &'static str {
    match role {
        Role::Header => "header",
        Role::Payload => "payload",
        Role::Trailer => "trailer",
    }
}

fn range(r: asset_io::ByteRange) -> Value {
    json!({"offset": r.offset().to_string(), "length": r.len().to_string()})
}

/// The geometry summary. Decimal strings preserve u64 precision in JavaScript.
/// Shared with the native blocking oracle, not a second parsing implementation.
pub fn inspection_summary(s: &asset_io::Structure) -> Value {
    json!({
        "schema": 1,
        "container": s.container_id(),
        "media_type": s.media_type(),
        "size": s.total_size().to_string(),
        "trailing": s.trailing().map(range),
        "segments": s.segments().iter().map(|segment| json!({
            "kind": segment.kind().as_str(),
            "range": range(segment.range()),
            "subdivides": segment.subdivides(),
            "regions": segment.regions().map(|(r, bytes)| json!({
                "role": role(r),
                "range": range(bytes),
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "items": s.items().map(|item| json!({
            "kind": item.kind().as_str(),
            "encoding": item.encoding().as_str(),
            "size": item.len().to_string(),
            "extents": item.extents().map(|extent| json!({
                "segment": extent.segment().index(),
                "range": range(extent.range()),
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "subassets": s.subassets().iter().map(|asset| json!({
            "range": range(asset.range()),
            "segment_start": asset.segments().start,
            "segment_end": asset.segments().end,
            "media_type": asset.media_type(),
            "primary": asset.is_primary(),
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_ranges_preserve_integer_precision() {
        let offset = (1u64 << 53) + 1;
        let bytes = asset_io::ByteRange::new(offset, 7).unwrap();
        assert_eq!(
            range(bytes),
            json!({"offset": offset.to_string(), "length": "7"})
        );
    }

    #[cfg(feature = "jpeg")]
    #[test]
    fn a_parse_supplies_reads_and_matches_blocking() {
        let bytes = b"\xff\xd8\xff\xd9";
        let mut op = Operation::parse(4, None);
        while op.op.step().unwrap() == Event::Read {
            let req = op.read_request().unwrap();
            let at = req.offset as usize;
            op.op
                .supply_read(&bytes[at..(at + req.max_len).min(bytes.len())])
                .unwrap();
        }
        let parsed = op.op.take_structure().unwrap();
        let blocking = asset_io::Structure::parse(
            &HandlerRegistry::builtin(),
            &mut std::io::Cursor::new(bytes),
            None,
        )
        .unwrap();
        assert_eq!(inspection_summary(&parsed), inspection_summary(&blocking));
    }
}
