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

//! ID3v2-tagged audio: MP3 and FLAC.
//!
//! Both formats carry C2PA (a `GEOB` frame) and XMP (a `PRIV` frame owned by
//! `XMP`) in a leading ID3v2 tag. For FLAC the tag precedes the `fLaC` marker,
//! which is a widely tolerated extension of the FLAC format, not part of it.
//! The audio is not interpreted: everything after the tag is one
//! [`MediaData`](SegmentKind::MediaData) segment, and only its first bytes
//! decide the media type (`fLaC` is `audio/flac`, anything else
//! `audio/mpeg`).
//!
//! # Structure
//!
//! The 10-byte tag header is a [`Preamble`](SegmentKind::Preamble) segment.
//! Each C2PA `GEOB` and XMP `PRIV` frame is one [`Metadata`](SegmentKind::Metadata)
//! segment: the frame header and its identifying prefix are the segment header,
//! the object data is the payload and the item. Consecutive other frames form
//! one `Other` segment, and padding (or an unparseable remainder of the tag) and
//! an ID3v2.4 footer are segments of their own. Parsing reads the frame headers
//! and a bounded prefix of candidate frames, never a frame body.
//!
//! # Policy
//!
//! - ID3v2.3 and v2.4 tags are read and written. A tag with unsynchronisation or
//!   an extended header, or of v2.2, is carried through as opaque bytes with no
//!   items. A write that changes the C2PA store or XMP of a v2.3 or v2.4 one
//!   normalizes it: the tag is decoded (unsynchronisation undone, a v2.4 frame's
//!   unsynchronisation bit cleared, the extended header dropped) and rewritten
//!   as a plain tag of the same version, with every frame's data kept, and an
//!   existing C2PA or XMP frame in it is replaced or removed. A write that
//!   changes nothing copies the tag as it is. A v2.2 tag, or one with unknown
//!   flags (other than the experimental bit), is never rewritten, and a write
//!   that adds metadata to it fails with [`Error::UnsupportedFeature`].
//! - A `GEOB` or `PRIV` frame that is compressed, encrypted, grouped,
//!   unsynchronised or carries a data length indicator is an ordinary frame.
//! - The `GEOB` text encoding may be any ID3 encoding. The MIME type must be
//!   `application/c2pa` or the deprecated `application/x-c2pa-manifest-store`.
//! - A write replaces the first item of a kind in place and drops further ones.
//!   Without one, the new frame goes after the last frame, before the padding.
//!   Unrelated frames are copied byte for byte. A write that changes nothing
//!   copies the file; otherwise the tag size is rewritten and a v2.4 footer is
//!   dropped.
//! - A C2PA data hash excludes the object data only; the frame header and the
//!   `GEOB` fields stay hashed.
//! - A frame that is malformed or runs past the tag ends the frames; the rest
//!   of the tag is carried through unparsed.

use std::{borrow::Cow, sync::Arc};

use crate::{
    container_api::{
        BoxFuture, ContainerHandler, Existing, FormatSpec, Io, ItemInfo, MetadataSlot,
        MetadataUpdate, PlanBuilder, StructureBuilder, WritePlan,
    },
    ByteRange, Error, Item, ItemKind, Name, Result, SegmentId, SegmentKind, Structure, Updates,
};

/// The ID3 container's [`ContainerHandler::id`].
pub const ID: &str = "id3";

const MPEG: &str = "audio/mpeg";
const FLAC: &str = "audio/flac";
const FLAC_MARKER: &[u8; 4] = b"fLaC";

const GEOB: [u8; 4] = *b"GEOB";
const PRIV: [u8; 4] = *b"PRIV";
/// Text encoding byte (ISO-8859-1), MIME type, file name, description; each
/// string NUL terminated.
const GEOB_PREFIX: &[u8] = b"\0application/c2pa\0c2pa\0c2pa manifest store\0";
const PRIV_PREFIX: &[u8] = b"XMP\0";
const MIME: &[u8] = b"application/c2pa";
const MIME_DEPRECATED: &[u8] = b"application/x-c2pa-manifest-store";

/// Segment names, for the parts of a tag the writer treats specially.
const HEADER: Name = Name::FourCC(*b"ID3h");
const OPAQUE: Name = Name::FourCC(*b"ID3x");
const PADDING: Name = Name::FourCC(*b"PADD");
const FOOTER: Name = Name::FourCC(*b"3DI\0");

const HEADER_LEN: u64 = 10;
/// The largest size a synchsafe tag size can hold.
const MAX_TAG: u64 = 0x0fff_ffff;
/// How much of a frame body is read to decide whether it is C2PA or XMP.
const PEEK: usize = 256;

/// The ID3 container handler.
#[derive(Debug, Clone, Copy, Default)]
pub struct Id3Handler;

/// The shared ID3 handler.
pub fn handler() -> Arc<dyn ContainerHandler> {
    Arc::new(Id3Handler)
}

impl ContainerHandler for Id3Handler {
    fn id(&self) -> &'static str {
        ID
    }

    fn formats(&self) -> &[FormatSpec] {
        const F: &[FormatSpec] = &[
            FormatSpec::new(MPEG, "mp3").media_type_aliases(&["audio/mp3"]),
            FormatSpec::new(FLAC, "flac").media_type_aliases(&["audio/x-flac"]),
        ];
        F
    }

    /// An ID3 tag does not say what follows it, so this matches any tagged
    /// file; parsing tells MP3 from FLAC.
    fn detect(&self, header: &[u8]) -> bool {
        header.starts_with(b"ID3") || header.starts_with(FLAC_MARKER)
    }

    fn c2pa_data_hash_exclusions(
        &self,
        _structure: &Structure,
        item: &Item,
    ) -> Result<Vec<ByteRange>> {
        Ok(item.extents().map(|e| e.range()).collect())
    }

    fn parse_async(self: Arc<Self>, io: Io) -> BoxFuture<'static, Result<Structure>> {
        Box::pin(parse_with(self, io))
    }

    fn write_plan_async<'f, 'a: 'f>(
        &'f self,
        src: &'f Structure,
        mut io: Io,
        updates: &'a Updates,
    ) -> BoxFuture<'f, Result<WritePlan<'a>>> {
        Box::pin(async move {
            // The tag's version and flags carry over to the rewritten header.
            let first = src.segments().first().map(|s| s.name());
            let mut head = [0u8; 10];
            if first == Some(HEADER) || first == Some(OPAQUE) {
                io.read_at(0, &mut head).await?;
            }
            let mut decoded = None;
            if first == Some(OPAQUE) && touches(updates) {
                let tag = Tag::parse(&head)?;
                if tag.normalizable() {
                    let body = io.read_vec(HEADER_LEN, tag.size as usize).await?;
                    decoded = Some(decode(&tag, &body)?);
                }
            }
            plan(src, head, decoded, updates)
        })
    }

    fn compose(&self, kind: ItemKind, data: &[u8]) -> Result<Vec<u8>> {
        let (ty, prefix) = frame_type(kind).ok_or(Error::UnsupportedFormat)?;
        let len = u32::try_from(prefix.len() + data.len())
            .ok()
            .filter(|&n| u64::from(n) <= MAX_TAG)
            .ok_or(Error::LimitExceeded {
                what: "ID3 frame size",
                limit: MAX_TAG,
            })?;
        let mut out = Vec::with_capacity(10 + prefix.len() + data.len());
        out.extend_from_slice(&frame_header(4, ty, len));
        out.extend_from_slice(prefix);
        out.extend_from_slice(data);
        Ok(out)
    }
}

// ── ID3 syntax ───────────────────────────────────────────────────────────────

/// A synchsafe integer, or `None` if a byte has its high bit set.
fn synchsafe(bytes: &[u8]) -> Option<u32> {
    bytes.iter().try_fold(0u32, |n, &b| {
        (b & 0x80 == 0).then(|| (n << 7) | u32::from(b))
    })
}

fn to_synchsafe(n: u32) -> [u8; 4] {
    [
        (n >> 21) as u8 & 0x7f,
        (n >> 14) as u8 & 0x7f,
        (n >> 7) as u8 & 0x7f,
        n as u8 & 0x7f,
    ]
}

#[derive(Debug, Clone, Copy)]
struct Tag {
    major: u8,
    flags: u8,
    /// Bytes after the header, up to the footer.
    size: u32,
}

impl Tag {
    fn parse(h: &[u8; 10]) -> Result<Self> {
        let size = synchsafe(&h[6..10])
            .ok_or_else(|| Error::InvalidFormat("ID3 tag size is not synchsafe".into()))?;
        if !(2..=4).contains(&h[3]) {
            return Err(Error::UnsupportedFeature("ID3v2 version"));
        }
        Ok(Tag {
            major: h[3],
            flags: h[5],
            size,
        })
    }

    /// Frames can be walked in place: v2.3 or v2.4, without unsynchronisation, an
    /// extended header or flags this code does not know.
    fn readable(&self) -> bool {
        matches!(self.major, 3 | 4)
            && self.flags & !0x30 == 0
            && (self.major == 4 || self.flags & 0x10 == 0)
    }

    /// An opaque tag whose frames can be decoded and rewritten: v2.3 or v2.4 with
    /// no flags but unsynchronisation, an extended header, the experimental bit
    /// and, in v2.4, a footer.
    fn normalizable(&self) -> bool {
        matches!(self.major, 3 | 4) && self.flags & !if self.major == 4 { 0xf0 } else { 0xe0 } == 0
    }

    fn footer(&self) -> u64 {
        if self.major == 4 && self.flags & 0x10 != 0 {
            HEADER_LEN
        } else {
            0
        }
    }

    /// Where the tag ends, footer included.
    fn end(&self) -> u64 {
        HEADER_LEN + u64::from(self.size) + self.footer()
    }
}

/// The size in a frame header, or `None` if it is not one.
fn frame_size(major: u8, h: &[u8; 10]) -> Option<u64> {
    if !h[..4]
        .iter()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return None;
    }
    if major == 4 {
        synchsafe(&h[4..8]).map(u64::from)
    } else {
        Some(u64::from(u32::from_be_bytes([h[4], h[5], h[6], h[7]])))
    }
}

fn frame_header(major: u8, ty: [u8; 4], len: u32) -> [u8; 10] {
    let size = if major == 4 {
        to_synchsafe(len)
    } else {
        len.to_be_bytes()
    };
    [
        ty[0], ty[1], ty[2], ty[3], size[0], size[1], size[2], size[3], 0, 0,
    ]
}

/// Whether the frame's format flags ask for nothing the frame body must be
/// decoded for: no compression, encryption, grouping, unsynchronisation or
/// data length indicator.
fn plain(major: u8, format_flags: u8) -> bool {
    if major == 3 {
        format_flags == 0
    } else {
        format_flags & 0x4f == 0
    }
}

/// Length of the string at the start of `s`, terminator included.
fn string_len(s: &[u8], encoding: u8) -> Option<usize> {
    if matches!(encoding, 1 | 2) {
        s.as_chunks::<2>()
            .0
            .iter()
            .position(|c| *c == [0, 0])
            .map(|i| 2 * i + 2)
    } else {
        s.iter().position(|&b| b == 0).map(|i| i + 1)
    }
}

/// What the frame `id` with the start of its body `body` holds, and how many body
/// bytes come before the data, if it is C2PA or XMP.
fn classify(id: [u8; 4], body: &[u8]) -> Option<(ItemKind, usize)> {
    if id == GEOB {
        let encoding = *body.first()?;
        if encoding > 3 {
            return None;
        }
        let mime_len = body.get(1..)?.iter().position(|&b| b == 0)?;
        let mime = body.get(1..1 + mime_len)?;
        if mime != MIME && mime != MIME_DEPRECATED {
            return None;
        }
        let mut at = mime_len + 2;
        for _ in 0..2 {
            // File name, then description.
            at += string_len(body.get(at..)?, encoding)?;
        }
        Some((ItemKind::C2pa, at))
    } else if id == PRIV && body.starts_with(PRIV_PREFIX) {
        Some((ItemKind::Xmp, PRIV_PREFIX.len()))
    } else {
        None
    }
}

fn frame_type(kind: ItemKind) -> Option<([u8; 4], &'static [u8])> {
    match kind {
        ItemKind::C2pa => Some((GEOB, GEOB_PREFIX)),
        ItemKind::Xmp => Some((PRIV, PRIV_PREFIX)),
        _ => None,
    }
}

fn item_info(ty: [u8; 4]) -> ItemInfo {
    if ty == GEOB {
        ItemInfo::c2pa()
    } else {
        ItemInfo::xmp()
    }
}

/// Replaces each `FF 00` with `FF`.
fn undo_unsync(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        out.push(data[i]);
        if data[i] == 0xff && data.get(i + 1) == Some(&0) {
            i += 1;
        }
        i += 1;
    }
    out
}

/// A frame of an opaque tag, as it is written to a normalized one.
struct Frame {
    id: [u8; 4],
    flags: [u8; 2],
    body: Vec<u8>,
}

/// The frames of an opaque tag with unsynchronisation undone and the extended
/// header dropped, and the rest of the tag body (padding, or what could not be
/// parsed as frames).
struct Decoded {
    frames: Vec<Frame>,
    tail: Vec<u8>,
}

/// Whether `updates` could change the tag.
fn touches(updates: &Updates) -> bool {
    [updates.xmp(), updates.c2pa()]
        .iter()
        .any(|u| !matches!(u, MetadataUpdate::Keep))
}

/// The body of a [`normalizable`](Tag::normalizable) tag, without its header.
///
/// In v2.3 the whole body is unsynchronised and frame sizes count the bytes
/// after that is undone. In v2.4 a frame is unsynchronised, if the tag says all
/// are or the frame says it is, and its size counts the bytes before that is
/// undone.
fn decode(tag: &Tag, raw: &[u8]) -> Result<Decoded> {
    let unsync = tag.flags & 0x80 != 0;
    let undone;
    let mut body = if tag.major == 3 && unsync {
        undone = undo_unsync(raw);
        &undone[..]
    } else {
        raw
    };
    if tag.flags & 0x40 != 0 {
        let bad = || Error::InvalidFormat("ID3 extended header".into());
        let size = body.first_chunk::<4>().ok_or_else(bad)?;
        let skip = if tag.major == 4 {
            synchsafe(size).ok_or_else(bad)? as usize
        } else {
            u32::from_be_bytes(*size) as usize + 4
        };
        body = body.get(skip.max(6)..).ok_or_else(bad)?;
    }

    let mut frames = Vec::new();
    let mut pos = 0;
    while let Some(fh) = body
        .get(pos..pos + 10)
        .and_then(|h| <&[u8; 10]>::try_from(h).ok())
    {
        let Some(size) = frame_size(tag.major, fh) else {
            break;
        };
        let Some(data) = usize::try_from(size)
            .ok()
            .and_then(|n| body.get(pos + 10..(pos + 10).checked_add(n)?))
        else {
            break;
        };
        let mut flags = [fh[8], fh[9]];
        let mut body = data.to_vec();
        if tag.major == 4 && (unsync || flags[1] & 0x02 != 0) {
            body = undo_unsync(data);
            flags[1] &= !0x02;
        }
        frames.push(Frame {
            id: [fh[0], fh[1], fh[2], fh[3]],
            flags,
            body,
        });
        pos += 10 + data.len();
    }
    Ok(Decoded {
        frames,
        tail: body[pos..].to_vec(),
    })
}

// ── Parsing ──────────────────────────────────────────────────────────────────

fn is_mpeg_sync(b: &[u8; 4]) -> bool {
    // Eleven set bits, and a layer other than the reserved 00.
    b[0] == 0xff && b[1] & 0xe0 == 0xe0 && b[1] & 0x06 != 0
}

async fn parse_with(handler: Arc<dyn ContainerHandler>, mut io: Io) -> Result<Structure> {
    let total = io.len();
    if total < 4 {
        return Err(Error::InvalidFormat("ID3 audio too small".into()));
    }
    let mut r = io.reader(0);
    let tag = if &r.array::<3>().await? == b"ID3" {
        if total < HEADER_LEN {
            return Err(Error::InvalidFormat("truncated ID3 header".into()));
        }
        r.seek(0);
        Some(Tag::parse(&r.array::<10>().await?)?)
    } else {
        None
    };
    let end = tag.map_or(0, |t| t.end());
    if end > total {
        return Err(Error::invalid_segment(
            0,
            "ID3 tag extends past end of file",
        ));
    }

    let lead = if total - end >= 4 {
        r.seek(end);
        r.array::<4>().await?
    } else {
        [0; 4]
    };
    let media = if &lead == FLAC_MARKER {
        FLAC
    } else if tag.is_some() || is_mpeg_sync(&lead) {
        MPEG
    } else {
        return Err(Error::UnsupportedFormat);
    };

    let mut b = StructureBuilder::new(handler, media, total);
    if let Some(tag) = tag {
        let body_end = HEADER_LEN + u64::from(tag.size);
        if tag.readable() {
            b.push_span(SegmentKind::Preamble, HEADER, 10, 0, 0)?;
            let mut pos = HEADER_LEN;
            while body_end - pos >= 10 {
                r.seek(pos);
                let fh = r.array::<10>().await?;
                let Some(size) = frame_size(tag.major, &fh) else {
                    break;
                };
                let len = 10 + size;
                if len > body_end - pos {
                    break;
                }
                let id = [fh[0], fh[1], fh[2], fh[3]];
                let candidate = (id == GEOB || id == PRIV) && size > 0 && plain(tag.major, fh[9]);
                let found = if candidate {
                    let n = size.min(PEEK as u64) as usize;
                    classify(id, r.take(n).await?).filter(|&(_, p)| (p as u64) < size)
                } else {
                    None
                };
                if let Some((kind, prefix)) = found {
                    let prefix = prefix as u64;
                    let run = pos - b.cursor();
                    if run > 0 {
                        b.push_span(SegmentKind::Other, Name::None, 0, run, 0)?;
                    }
                    let info = if kind == ItemKind::Xmp {
                        ItemInfo::xmp()
                    } else {
                        ItemInfo::c2pa()
                    };
                    b.push_item(
                        SegmentKind::Metadata,
                        Name::FourCC(id),
                        (10 + prefix) as u32,
                        size - prefix,
                        0,
                        info,
                    )?;
                }
                pos += len;
            }
            let run = pos - b.cursor();
            if run > 0 {
                b.push_span(SegmentKind::Other, Name::None, 0, run, 0)?;
            }
            if pos < body_end {
                b.push_span(SegmentKind::Other, PADDING, 0, body_end - pos, 0)?;
            }
            if tag.footer() > 0 {
                b.push_span(SegmentKind::Other, FOOTER, 10, 0, 0)?;
            }
        } else {
            b.push_span(SegmentKind::Preamble, OPAQUE, 10, 0, 0)?;
            if tag.end() > HEADER_LEN {
                b.push_span(SegmentKind::Other, Name::None, 0, tag.end() - HEADER_LEN, 0)?;
            }
        }
    }
    if total > end {
        b.push_span(SegmentKind::MediaData, Name::None, 0, total - end, 0)?;
    }
    b.finish()
}

// ── Writing ──────────────────────────────────────────────────────────────────

/// One piece of the output tag body.
enum Op<'a> {
    Copy(SegmentId),
    /// A run of frames that are not items.
    Raw(Vec<u8>),
    New {
        ty: [u8; 4],
        /// The first frame flag byte.
        status: u8,
        prefix: Cow<'a, [u8]>,
        data: Cow<'a, [u8]>,
    },
}

fn new_frame<'a>(kind: ItemKind, data: &'a [u8]) -> Result<Op<'a>> {
    let (ty, prefix) = frame_type(kind).ok_or(Error::UnsupportedItem(kind))?;
    Ok(Op::New {
        ty,
        status: 0,
        prefix: Cow::Borrowed(prefix),
        data: Cow::Borrowed(data),
    })
}

/// `head` is the source tag's header, if it has one. `decoded` is the tag's
/// frames, if it is opaque and can be rewritten.
fn plan<'a>(
    src: &Structure,
    head: [u8; 10],
    decoded: Option<Decoded>,
    updates: &'a Updates,
) -> Result<WritePlan<'a>> {
    let first = src.segments().first().map(|s| s.name());
    let opaque = first == Some(OPAQUE);
    let tagged = first == Some(HEADER);

    let mut xmp = MetadataSlot::new(updates.xmp());
    let mut jumbf = MetadataSlot::new(updates.c2pa());
    let (mut body, mut padding, mut media, mut changed) = (Vec::new(), None, None, false);
    let mut tail = Vec::new();
    let rewritable = decoded.is_some();
    if let Some(d) = decoded {
        media = src
            .segments()
            .last()
            .zip(SegmentId::from_index(src.segments().len() - 1).ok())
            .and_then(|(s, id)| (s.kind() == SegmentKind::MediaData).then_some(id));
        for f in d.frames {
            let size = f.body.len();
            let found = (f.id == GEOB || f.id == PRIV)
                .then_some(())
                .filter(|_| size > 0 && plain(head[3], f.flags[1]))
                .and_then(|_| classify(f.id, &f.body[..size.min(PEEK)]))
                .filter(|&(_, p)| p < size);
            let Some((kind, prefix)) = found else {
                let mut raw = frame_header(head[3], f.id, size as u32).to_vec();
                raw[8..].copy_from_slice(&f.flags);
                raw.extend_from_slice(&f.body);
                match body.last_mut() {
                    Some(Op::Raw(run)) => run.extend_from_slice(&raw),
                    _ => body.push(Op::Raw(raw)),
                }
                continue;
            };
            let slot = if kind == ItemKind::Xmp {
                &mut xmp
            } else {
                &mut jumbf
            };
            match slot.existing() {
                Existing::Keep => {
                    let mut data = f.body;
                    let prefix = data.drain(..prefix).collect::<Vec<_>>();
                    body.push(Op::New {
                        ty: f.id,
                        status: f.flags[0],
                        prefix: Cow::Owned(prefix),
                        data: Cow::Owned(data),
                    });
                }
                Existing::Replace(d) => {
                    changed = true;
                    body.push(new_frame(kind, d)?);
                }
                _ => changed = true,
            }
        }
        tail = d.tail;
    } else if tagged {
        for (i, seg) in src.segments().iter().enumerate() {
            let id = SegmentId::from_index(i)?;
            let name = seg.name();
            if name == HEADER || name == FOOTER {
                continue; // rewritten, or dropped
            } else if name == PADDING {
                padding = Some(id);
                continue;
            }
            let slot = match (seg.kind(), src.items_in(id).next().map(|e| e.kind())) {
                (SegmentKind::MediaData, _) => {
                    media = Some(id);
                    continue;
                }
                (_, Some(ItemKind::Xmp)) => Some((ItemKind::Xmp, &mut xmp)),
                (_, Some(ItemKind::C2pa)) => Some((ItemKind::C2pa, &mut jumbf)),
                _ => None,
            };
            match slot {
                None => body.push(Op::Copy(id)),
                Some((kind, slot)) => match slot.existing() {
                    Existing::Keep => body.push(Op::Copy(id)),
                    Existing::Replace(d) => {
                        changed = true;
                        body.push(new_frame(kind, d)?);
                    }
                    _ => changed = true,
                },
            }
        }
    } else if let Some(m) = src.segments().len().checked_sub(1) {
        // A bare file or an opaque tag: nothing to rearrange.
        media = (!opaque).then_some(SegmentId::from_index(m)?);
    }
    for (kind, add) in [
        (ItemKind::Xmp, xmp.pending()),
        (ItemKind::C2pa, jumbf.pending()),
    ] {
        if let Some(d) = add {
            if opaque && !rewritable {
                return Err(Error::UnsupportedFeature(
                    "ID3v2.2 tag or one with unknown flags",
                ));
            }
            changed = true;
            body.push(new_frame(kind, d)?);
        }
    }

    let mut b = PlanBuilder::new(src);
    if !changed {
        for i in 0..src.segments().len() {
            b.copy_segment(SegmentId::from_index(i)?)?;
        }
        b.carry_items(|_| true);
        return b.finish();
    }

    let mut len = padding.map_or(Ok(0), |p| src.segment(p).map(|s| s.range().len()))?;
    len += tail.len() as u64;
    for op in &body {
        let n = match op {
            Op::Copy(id) => src.segment(*id)?.range().len(),
            Op::Raw(raw) => raw.len() as u64,
            Op::New { prefix, data, .. } => 10 + prefix.len() as u64 + data.len() as u64,
        };
        len = len.saturating_add(n);
    }
    let size = u32::try_from(len)
        .ok()
        .filter(|&n| u64::from(n) <= MAX_TAG)
        .ok_or(Error::LimitExceeded {
            what: "ID3 tag size",
            limit: MAX_TAG,
        })?;

    // The source's version and flags, without a footer (and without the
    // unsynchronisation and extended header a decoded tag had), or a new v2.4 tag.
    let mut hdr = *b"ID3\x04\0\0\0\0\0\0";
    if tagged {
        hdr = head;
        hdr[5] &= !0x10;
    } else if rewritable {
        hdr = head;
        hdr[5] &= 0x20;
    }
    hdr[6..10].copy_from_slice(&to_synchsafe(size));
    b.put_segment(
        SegmentKind::Preamble,
        HEADER,
        hdr.to_vec(),
        &[][..],
        &[][..],
    )?;
    for op in body {
        match op {
            Op::Copy(id) => {
                b.copy_segment(id)?;
            }
            Op::Raw(raw) => {
                b.put_segment(SegmentKind::Other, Name::None, &[][..], raw, &[][..])?;
            }
            Op::New {
                ty,
                status,
                prefix,
                data,
            } => {
                let mut header =
                    frame_header(hdr[3], ty, (prefix.len() + data.len()) as u32).to_vec();
                header[8] = status;
                header.extend_from_slice(&prefix);
                let id = b.put_segment(
                    SegmentKind::Metadata,
                    Name::FourCC(ty),
                    header,
                    data,
                    &[][..],
                )?;
                b.item(item_info(ty), &[id])?;
            }
        }
    }
    if !tail.is_empty() {
        b.put_segment(SegmentKind::Other, PADDING, &[][..], tail, &[][..])?;
    }
    for id in [padding, media].into_iter().flatten() {
        b.copy_segment(id)?;
    }
    b.carry_items(|_| true);
    b.finish()
}

#[cfg(test)]
mod tests;
