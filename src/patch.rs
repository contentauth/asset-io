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

//! In-place patches described as data; see [`Patch`].
//!
//! [`Structure::patch_async`], [`Structure::patch_exact_async`] and
//! [`Structure::c2pa_store_patch_async`] compute a patch through an [`Io`],
//! reading only what the container needs (to combine C2PA stores, or to
//! recompute a checksum over the patched bytes). The caller writes the result
//! however it likes. [`Structure::patch`] and the other blocking patch methods
//! are this, applied to a stream.

use std::{
    borrow::Cow,
    io::{self, Read, Seek, SeekFrom, Write},
};

use crate::{
    error::{Error, Result},
    io::Io,
    item::Item,
    segment::MAX_SEGMENT_SIZE,
    structure::{SegmentId, Structure},
};

/// Zero bytes for zero-fill, so a fill of any length needs no allocation.
static ZEROS: [u8; 64 * 1024] = [0; 64 * 1024];

/// How many ranges a container's checksum repair may ask for before it is
/// refused. PNG and ZIP need one.
const MAX_TRAILER_FETCHES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Fill<'a> {
    Data(Cow<'a, [u8]>),
    Zeros(u64),
}

/// One write of a [`Patch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PatchWrite<'p> {
    /// Write `data` at `offset`.
    Bytes {
        /// Absolute offset in the asset.
        offset: u64,
        /// The bytes.
        data: &'p [u8],
    },
    /// Write `len` zero bytes at `offset`.
    Zeros {
        /// Absolute offset in the asset.
        offset: u64,
        /// How many.
        len: u64,
    },
}

/// An in-place patch, described but not written: bytes to write at absolute
/// offsets of an existing asset, in order.
///
/// Writing them, in order, over the bytes the patch was computed from patches
/// the asset. Nothing else changes, so no offset, size or hash outside the
/// patched item moves. Borrows the data it was made from; see
/// [`into_owned`](Self::into_owned).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Patch<'a> {
    writes: Vec<(u64, Fill<'a>)>,
}

impl<'a> Patch<'a> {
    /// How many writes the patch has.
    pub fn len(&self) -> usize {
        self.writes.len()
    }

    /// Whether the patch writes nothing.
    pub fn is_empty(&self) -> bool {
        self.writes.is_empty()
    }

    /// The write at `index`, in the order they must be made.
    pub fn get(&self, index: usize) -> Option<PatchWrite<'_>> {
        self.writes.get(index).map(|(offset, fill)| match fill {
            Fill::Data(data) => PatchWrite::Bytes {
                offset: *offset,
                data,
            },
            Fill::Zeros(len) => PatchWrite::Zeros {
                offset: *offset,
                len: *len,
            },
        })
    }

    /// Every byte the patch writes, as `(offset, bytes)` in order. Zero-fill is
    /// given as slices of a static buffer, so nothing is allocated.
    pub fn chunks(&self) -> impl Iterator<Item = (u64, &[u8])> + '_ {
        self.writes.iter().flat_map(|(offset, fill)| {
            let (data, zeros): (&[u8], u64) = match fill {
                Fill::Data(data) => (data, 0),
                Fill::Zeros(len) => (&[], *len),
            };
            let bytes = (!data.is_empty()).then_some((*offset, data));
            let mut at = 0u64;
            let zeros = std::iter::from_fn(move || {
                (at < zeros).then(|| {
                    let n = (zeros - at).min(ZEROS.len() as u64) as usize;
                    let chunk = (offset + at, &ZEROS[..n]);
                    at += n as u64;
                    chunk
                })
            });
            bytes.into_iter().chain(zeros)
        })
    }

    /// Write the patch into `out`, which must hold the asset the patch was
    /// computed from, starting at offset 0, and flush it.
    pub fn apply<W: Write + Seek + ?Sized>(&self, out: &mut W) -> Result<()> {
        let mut at = None;
        for (offset, data) in self.chunks() {
            if at != Some(offset) {
                out.seek(SeekFrom::Start(offset))?;
            }
            out.write_all(data)?;
            at = Some(offset + data.len() as u64);
        }
        out.flush()?;
        Ok(())
    }

    /// The patch with its data owned, borrowing nothing.
    pub fn into_owned(self) -> Patch<'static> {
        Patch {
            writes: self
                .writes
                .into_iter()
                .map(|(offset, fill)| {
                    let fill = match fill {
                        Fill::Data(data) => Fill::Data(Cow::Owned(data.into_owned())),
                        Fill::Zeros(len) => Fill::Zeros(len),
                    };
                    (offset, fill)
                })
                .collect(),
        }
    }

    /// Put the bytes this patch writes over `buf`, which holds the asset's bytes
    /// from `at`.
    fn overlay(&self, at: u64, buf: &mut [u8]) {
        for (offset, fill) in &self.writes {
            match fill {
                Fill::Data(data) => overlay_bytes(at, buf, *offset, data),
                Fill::Zeros(len) => overlay_zeros(at, buf, *offset, *len),
            }
        }
    }
}

/// Copy `data`, which belongs at `offset`, over the part of `buf` (the bytes from
/// `at`) it overlaps.
fn overlay_bytes(at: u64, buf: &mut [u8], offset: u64, data: &[u8]) {
    if let Some((dst, src)) = overlap(at, buf.len(), offset, data.len() as u64) {
        buf[dst.clone()].copy_from_slice(&data[src]);
    }
}

/// Zero the part of `buf` (the bytes from `at`) that `[offset, offset + len)`
/// overlaps.
fn overlay_zeros(at: u64, buf: &mut [u8], offset: u64, len: u64) {
    if let Some((dst, _)) = overlap(at, buf.len(), offset, len) {
        buf[dst].fill(0);
    }
}

/// Where `[offset, offset + len)` overlaps a buffer holding the bytes from `at`:
/// the range of the buffer, and the matching range of the written data.
fn overlap(
    at: u64,
    buf_len: usize,
    offset: u64,
    len: u64,
) -> Option<(std::ops::Range<usize>, std::ops::Range<usize>)> {
    let start = offset.max(at);
    let end = offset
        .saturating_add(len)
        .min(at.saturating_add(buf_len as u64));
    (start < end).then(|| {
        let dst = (start - at) as usize..(end - at) as usize;
        let src = (start - offset) as usize..(end - offset) as usize;
        (dst, src)
    })
}

/// The patched asset as a stream, for a container's checksum repair: reads come
/// from ranges fetched ahead and writes are recorded. A read outside them notes
/// where and fails, so the range can be fetched and the repair run again.
struct Scratch<'s> {
    cache: &'s [(u64, Vec<u8>)],
    total: u64,
    pos: u64,
    writes: Vec<(u64, Vec<u8>)>,
    miss: Option<u64>,
}

impl Read for Scratch<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.total {
            return Ok(0);
        }
        let pos = self.pos;
        let Some((start, bytes)) = self
            .cache
            .iter()
            .find(|(start, bytes)| *start <= pos && pos - start < bytes.len() as u64)
        else {
            self.miss = Some(pos);
            return Err(io::Error::other("patched bytes not fetched yet"));
        };
        let from = (pos - start) as usize;
        let n = buf.len().min(bytes.len() - from);
        buf[..n].copy_from_slice(&bytes[from..from + n]);
        for (offset, data) in &self.writes {
            overlay_bytes(pos, &mut buf[..n], *offset, data);
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl Write for Scratch<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writes.push((self.pos, buf.to_vec()));
        self.pos += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for Scratch<'_> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let to = match from {
            SeekFrom::Start(to) => Some(to),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
            SeekFrom::End(delta) => self.total.checked_add_signed(delta),
        };
        self.pos = to.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid seek"))?;
        Ok(self.pos)
    }
}

impl Structure {
    /// [`patch`](Self::patch) as data: the writes that overwrite `item`'s bytes
    /// with `data` and zero-fill the rest, with any checksum that covers them
    /// repaired. Reads through `io` only what such a repair needs. Nothing is
    /// written; see [`Patch`].
    pub async fn patch_async<'d>(
        &self,
        io: &mut Io,
        item: &Item,
        data: impl Into<Cow<'d, [u8]>>,
    ) -> Result<Patch<'d>> {
        self.check_complete()?;
        let data = data.into();
        self.handler().check_patch(self, item, data.len())?;
        let capacity = item.len();
        if data.len() as u64 > capacity {
            return Err(Error::LimitExceeded {
                what: "patch exceeds payload capacity",
                limit: capacity,
            });
        }
        let mut patch = Patch::default();
        let single = item.extent_count() == 1;
        let mut data = Some(data);
        let mut used = 0usize;
        for extent in item.extents() {
            let range = extent.range();
            let available = data.as_ref().map_or(0, |d| d.len() - used);
            let take = (available as u64).min(range.len()) as usize;
            if take > 0 {
                let piece = match data.as_ref() {
                    _ if single => data.take().unwrap_or_default(),
                    Some(Cow::Borrowed(d)) => Cow::Borrowed(&d[used..used + take]),
                    Some(Cow::Owned(d)) => Cow::Owned(d[used..used + take].to_vec()),
                    None => Cow::Borrowed(&[][..]),
                };
                patch.writes.push((range.offset(), Fill::Data(piece)));
                used += take;
            }
            let zeros = range.len() - take as u64;
            if zeros > 0 {
                patch
                    .writes
                    .push((range.offset() + take as u64, Fill::Zeros(zeros)));
            }
        }
        // Extents are in order; repair each segment's trailer once.
        let mut last: Option<SegmentId> = None;
        for extent in item.extents() {
            if last != Some(extent.segment()) {
                last = Some(extent.segment());
                for (offset, bytes) in self.trailer_writes(io, extent.segment(), &patch).await? {
                    patch.writes.push((offset, Fill::Data(Cow::Owned(bytes))));
                }
            }
        }
        Ok(patch)
    }

    /// [`patch_exact`](Self::patch_exact) as data; see
    /// [`patch_async`](Self::patch_async).
    pub async fn patch_exact_async<'d>(
        &self,
        io: &mut Io,
        item: &Item,
        data: &'d [u8],
    ) -> Result<Patch<'d>> {
        self.check_complete()?;
        let stored = item.transfer().encode(data)?;
        self.check_exact(item, stored.len())?;
        self.patch_async(io, item, stored).await
    }

    /// [`patch_c2pa_store`](Self::patch_c2pa_store) as data; see
    /// [`patch_async`](Self::patch_async).
    pub async fn c2pa_store_patch_async<'d>(
        &self,
        io: &mut Io,
        store: &'d [u8],
    ) -> Result<Patch<'d>> {
        self.check_complete()?;
        let (item, data) = self.c2pa_patch_target_async(io, store).await?;
        let stored = encode_cow(item, data)?;
        self.check_exact(item, stored.len())?;
        self.patch_async(io, item, stored).await
    }

    /// What a container's checksum repair for `segment` writes once `patch` is
    /// applied. The repair is the handler's blocking `fix_trailer`, run against the
    /// patched bytes: each range it reads that has not been fetched is fetched
    /// through `io`, from the asset with the patch laid over it, and the repair
    /// run again. Repairs only record writes, so running one again is harmless.
    async fn trailer_writes(
        &self,
        io: &mut Io,
        segment: SegmentId,
        patch: &Patch<'_>,
    ) -> Result<Vec<(u64, Vec<u8>)>> {
        let mut cache: Vec<(u64, Vec<u8>)> = Vec::new();
        for _ in 0..MAX_TRAILER_FETCHES {
            let (result, miss, writes) = {
                let mut scratch = Scratch {
                    cache: &cache,
                    total: self.total_size(),
                    pos: 0,
                    writes: Vec::new(),
                    miss: None,
                };
                let result = self.handler().fix_trailer(&mut scratch, self, segment);
                (result, scratch.miss, scratch.writes)
            };
            let at = match (result, miss) {
                (_, Some(at)) => at,
                (Ok(()), None) => return Ok(writes),
                (Err(e), None) => return Err(e),
            };
            // The rest of the segment holding the missed byte, all a repair of that
            // segment is likely to read.
            let segments = self.segments();
            let index = segments.partition_point(|s| s.range().end() <= at);
            let end = segments
                .get(index)
                .map_or(self.total_size(), |s| s.range().end());
            let len = (end - at).min(MAX_SEGMENT_SIZE) as usize;
            let mut bytes = io.read_vec(at, len).await?;
            if bytes.is_empty() {
                return Err(Error::invalid_segment(
                    at,
                    "checksum repair read past the end",
                ));
            }
            patch.overlay(at, &mut bytes);
            cache.push((at, bytes));
        }
        Err(Error::LimitExceeded {
            what: "checksum repair reads",
            limit: MAX_TRAILER_FETCHES as u64,
        })
    }
}

/// `data` transfer-encoded for `item`, without copying it when the encoding
/// leaves it unchanged.
fn encode_cow<'d>(item: &Item, data: Cow<'d, [u8]>) -> Result<Cow<'d, [u8]>> {
    match data {
        Cow::Borrowed(data) => item.transfer().encode(data),
        Cow::Owned(data) => {
            let encoded = match item.transfer().encode(&data)? {
                Cow::Owned(encoded) => Some(encoded),
                Cow::Borrowed(_) => None,
            };
            Ok(Cow::Owned(encoded.unwrap_or(data)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_expand_zero_fill_without_allocating_and_keep_order() {
        let patch = Patch {
            writes: vec![
                (10, Fill::Data(Cow::Borrowed(b"abc"))),
                (13, Fill::Zeros(ZEROS.len() as u64 + 5)),
                (2, Fill::Data(Cow::Owned(vec![9]))),
            ],
        };
        let chunks: Vec<_> = patch.chunks().map(|(o, d)| (o, d.len())).collect();
        assert_eq!(
            chunks,
            [
                (10, 3),
                (13, ZEROS.len()),
                (13 + ZEROS.len() as u64, 5),
                (2, 1)
            ]
        );
        let mut out = std::io::Cursor::new(vec![0xffu8; 80 * 1024]);
        patch.apply(&mut out).unwrap();
        let out = out.into_inner();
        assert_eq!(&out[..4], &[0xff, 0xff, 9, 0xff]);
        assert_eq!(&out[10..13], b"abc");
        assert!(out[13..13 + ZEROS.len() + 5].iter().all(|&b| b == 0));
        assert_eq!(out[13 + ZEROS.len() + 5], 0xff);

        let mut view = [0xeeu8; 6];
        patch.overlay(9, &mut view);
        assert_eq!(view, [0xee, b'a', b'b', b'c', 0, 0]);
    }
}
