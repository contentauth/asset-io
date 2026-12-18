// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

//! Sample tables of timed media: where each track's samples lie in the file.
//!
//! A reader of timed media, such as a verifier of per-chunk Merkle trees, needs to
//! map a track's sample numbers to byte ranges. [`SampleTables`] holds what that
//! takes (`tkhd` for the track id and `stsc`, `stco` or `co64` and `stsz` for the
//! layout) and nothing about codecs or timing. It holds no sample data: a sample
//! is a [`ByteRange`] for the caller to read, hash or skip.
//!
//! The tables are read through [`Io`], so they can be had from any I/O (see
//! [`sample_tables_async`] and [`sample_tables`]). Everything an asset says is
//! checked: table sizes against their boxes, offsets and sizes against the stream,
//! and the memory the tables take against [`MAX_SEGMENT_SIZE`] in total.

use std::{
    collections::BTreeMap,
    io::{Read, Seek},
};

use super::{walk, ID};
use crate::{
    container_api::{block_on, Io, MAX_SEGMENT_SIZE},
    ByteRange, Error, Name, Node, Result, Structure,
};

/// The most tracks read from one file.
const MAX_TRACKS: usize = 4096;

/// Entries decoded at a time, so reading a table needs a bounded window.
const BLOCK: usize = 64 << 10;

fn invalid(what: &str) -> Error {
    Error::InvalidFormat(format!("BMFF {what}"))
}

/// The tracks of a file that have sample tables, with the layout of their samples.
#[derive(Debug, Clone)]
pub struct SampleTables {
    tracks: Vec<Track>,
}

impl SampleTables {
    /// The tracks, in file order. A track that lacks a sample table (a hint or
    /// metadata track, for example) is left out.
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// The track with this `tkhd` track id.
    pub fn track(&self, id: u32) -> Option<&Track> {
        self.tracks.iter().find(|t| t.id == id)
    }
}

/// One `stsc` run. `first_sample` is derived when the table is read: it is not
/// stored in the file.
#[derive(Clone, Copy, Debug)]
struct Run {
    first_chunk: u32,
    samples_per_chunk: u32,
    first_sample: u32,
}

#[derive(Clone, Debug)]
enum Sizes {
    /// Every sample has this size, and the file holds no per-sample table.
    Fixed(u32),
    /// One size for each sample.
    Each(Vec<u32>),
}

/// The layout of one track's samples. Samples and chunks are numbered from 1, as in
/// the file.
#[derive(Clone, Debug)]
pub struct Track {
    id: u32,
    runs: Vec<Run>,
    chunk_offsets: Vec<u64>,
    sizes: Sizes,
    sample_count: u32,
    stream_len: u64,
}

impl Track {
    /// The track id from `tkhd`, which a Merkle map names as its `localId`.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// How many samples the track has.
    pub fn sample_count(&self) -> u32 {
        self.sample_count
    }

    /// The `stsc` run that governs `sample`: the last whose first sample is not
    /// after it.
    fn run(&self, sample: u32) -> Result<&Run> {
        if self.runs.is_empty() {
            return Err(invalid("has no stsc entries"));
        }
        self.runs
            .partition_point(|run| run.first_sample <= sample)
            .checked_sub(1)
            .and_then(|i| self.runs.get(i))
            .ok_or_else(|| invalid("sample precedes the first stsc entry"))
    }

    /// The chunk `sample` is in, or `None` if the track has no such sample.
    pub fn chunk_of(&self, sample: u32) -> Result<Option<u32>> {
        if sample == 0 || sample > self.sample_count {
            return Ok(None);
        }
        let run = self.run(sample)?;
        if run.samples_per_chunk == 0 {
            return Err(invalid("stsc samples_per_chunk must be non-zero"));
        }
        (sample - run.first_sample)
            .checked_div(run.samples_per_chunk)
            .and_then(|n| n.checked_add(run.first_chunk))
            .map(Some)
            .ok_or_else(|| invalid("stsc chunk number overflows"))
    }

    fn size_of(&self, sample: u32) -> Result<u32> {
        match &self.sizes {
            Sizes::Fixed(size) => Ok(*size),
            Sizes::Each(sizes) => (sample as usize)
                .checked_sub(1)
                .and_then(|i| sizes.get(i))
                .copied()
                .ok_or_else(|| invalid("stsz entry not found")),
        }
    }

    /// Where `sample` is: `None` if the track has no such sample. A sample that
    /// does not lie wholly inside the stream is an error.
    pub fn sample_range(&self, sample: u32) -> Result<Option<ByteRange>> {
        let Some(chunk) = self.chunk_of(sample)? else {
            return Ok(None);
        };
        let run = self.run(sample)?;
        let chunk_offset = (chunk as usize)
            .checked_sub(1)
            .and_then(|i| self.chunk_offsets.get(i))
            .copied()
            .ok_or_else(|| invalid("chunk not found"))?;
        // The samples before this one in its chunk. A fixed size makes that one
        // product; otherwise only the sizes in this chunk are summed.
        let first_in_chunk = sample - (sample - run.first_sample) % run.samples_per_chunk;
        let before = match &self.sizes {
            Sizes::Fixed(size) => u64::from(sample - first_in_chunk) * u64::from(*size),
            Sizes::Each(_) => (first_in_chunk..sample).try_fold(0u64, |sum, s| {
                sum.checked_add(u64::from(self.size_of(s)?))
                    .ok_or_else(|| invalid("sample offset overflows"))
            })?,
        };
        let offset = chunk_offset
            .checked_add(before)
            .ok_or_else(|| invalid("sample offset overflows"))?;
        let len = u64::from(self.size_of(sample)?);
        if offset
            .checked_add(len)
            .is_none_or(|end| end > self.stream_len)
        {
            return Err(invalid("sample extends beyond the end of the stream"));
        }
        ByteRange::new(offset, len).map(Some)
    }

    /// The bytes of each chunk that holds samples, by chunk number. The samples of
    /// a chunk are contiguous, so a chunk is one range, however many samples.
    /// `max_chunks` bounds the map, whatever the file claims.
    pub fn chunk_ranges(&self, max_chunks: usize) -> Result<BTreeMap<u32, ByteRange>> {
        if self.chunk_offsets.len() > max_chunks {
            return Err(Error::LimitExceeded {
                what: "BMFF chunks",
                limit: max_chunks as u64,
            });
        }
        let mut chunks = BTreeMap::<u32, ByteRange>::new();
        let mut sample = 0usize;
        let mut run = 0usize;
        for (i, &offset) in self.chunk_offsets.iter().enumerate() {
            let chunk = (i + 1) as u32;
            if self
                .runs
                .get(run + 1)
                .is_some_and(|r| r.first_chunk == chunk)
            {
                run += 1;
            }
            let count = self.runs[run].samples_per_chunk as usize;
            let len = match &self.sizes {
                Sizes::Fixed(size) => count as u64 * u64::from(*size),
                Sizes::Each(sizes) => sizes[sample..sample + count]
                    .iter()
                    .map(|&size| u64::from(size))
                    .sum(),
            };
            sample += count;
            if offset
                .checked_add(len)
                .is_none_or(|end| end > self.stream_len)
            {
                return Err(invalid("sample extends beyond the end of the stream"));
            }
            chunks.insert(chunk, ByteRange::new(offset, len)?);
        }
        Ok(chunks)
    }
}

/// Where the boxes of one `trak` that matter are: the start of their content, after
/// any version and flags, and the end of the box.
#[derive(Clone, Copy)]
struct At {
    content: u64,
    end: u64,
    version: u8,
}

/// The boxes one `trak` is read from, and how many of each there are, since a
/// repeated box would be a different answer for different readers.
#[derive(Default)]
struct Found {
    tkhd: Option<At>,
    stsc: Option<At>,
    stco: Option<At>,
    co64: Option<At>,
    stsz: Option<At>,
    /// Counts of `mdia`, `minf` and `stbl`, each of which must be the only one.
    levels: [u8; 3],
}

fn once(slot: &mut Option<At>, at: At) -> Result<()> {
    match slot.replace(at) {
        None => Ok(()),
        Some(_) => Err(invalid("track has a repeated sample table box")),
    }
}

/// Reads `count` entries of `W` bytes from `at`, `BLOCK` bytes at a time.
async fn entries<const W: usize>(
    io: &mut Io,
    mut at: u64,
    count: usize,
    mut f: impl FnMut([u8; W]),
) -> Result<()> {
    let mut left = count;
    while left > 0 {
        let n = left.min(BLOCK / W) * W;
        let bytes = io.fetch_with(at, n, n).await?;
        for entry in bytes.as_chunks::<W>().0.iter().take(n / W) {
            f(*entry);
        }
        left -= n / W;
        at += n as u64;
    }
    Ok(())
}

/// The number of `W`-byte entries a table claims, checked against the room its box
/// has and the memory budget left, which it then takes `bytes` per entry from.
fn count(declared: u32, at: u64, end: u64, w: u64, bytes: u64, budget: &mut u64) -> Result<usize> {
    if u64::from(declared) > end.saturating_sub(at) / w {
        return Err(invalid("sample table has more entries than its box"));
    }
    *budget = budget
        .checked_sub(u64::from(declared) * bytes)
        .ok_or(Error::LimitExceeded {
            what: "BMFF sample tables",
            limit: MAX_SEGMENT_SIZE,
        })?;
    Ok(declared as usize)
}

async fn u32_at(io: &mut Io, at: u64) -> Result<u32> {
    let mut b = [0u8; 4];
    io.read_at(at, &mut b).await?;
    Ok(u32::from_be_bytes(b))
}

/// The sample tables of one track, or `None` if it does not have them all.
async fn track(io: &mut Io, found: &Found, budget: &mut u64) -> Result<Option<Track>> {
    let (Some(tkhd), Some(stsc), Some(stsz)) = (found.tkhd, found.stsc, found.stsz) else {
        return Ok(None);
    };
    if found.levels.iter().any(|&n| n > 1) {
        return Err(invalid("track has a repeated mdia, minf or stbl"));
    }
    if found.levels != [1; 3] {
        return Ok(None);
    }
    let offsets = match (found.stco, found.co64) {
        (Some(_), Some(_)) => return Err(invalid("track has both stco and co64")),
        (Some(at), None) => (at, 4u64),
        (None, Some(at)) => (at, 8),
        (None, None) => return Ok(None),
    };

    if [stsc, stsz, offsets.0].iter().any(|at| at.version != 0) {
        return Err(invalid("unknown sample table version"));
    }
    if tkhd.version > 1 {
        return Err(invalid("unknown tkhd version"));
    }
    let id_offset = if tkhd.version == 1 { 16 } else { 8 };
    if tkhd.end.saturating_sub(tkhd.content) < id_offset + 4 {
        return Err(invalid("tkhd is too small"));
    }
    let id = u32_at(io, tkhd.content + id_offset).await?;

    if stsc.end.saturating_sub(stsc.content) < 4 {
        return Err(invalid("stsc is too small"));
    }
    let declared = u32_at(io, stsc.content).await?;
    let first = stsc.content + 4;
    let n = count(declared, first, stsc.end, 12, 12, budget)?;
    let mut runs = Vec::with_capacity(n);
    let mut valid = true;
    entries::<12>(io, first, n, |e| {
        let first_chunk = u32::from_be_bytes([e[0], e[1], e[2], e[3]]);
        let samples_per_chunk = u32::from_be_bytes([e[4], e[5], e[6], e[7]]);
        let description = u32::from_be_bytes([e[8], e[9], e[10], e[11]]);
        valid &= samples_per_chunk > 0
            && description > 0
            && runs
                .last()
                .map_or(first_chunk == 1, |r: &Run| first_chunk > r.first_chunk);
        runs.push(Run {
            first_chunk,
            samples_per_chunk,
            first_sample: 0,
        });
    })
    .await?;
    if !valid {
        return Err(invalid("invalid stsc entry"));
    }
    // Run i covers (next first chunk - its own) * samples_per_chunk samples.
    let mut first_sample = 1u32;
    for i in 0..runs.len() {
        runs[i].first_sample = first_sample;
        if let Some(next) = runs.get(i + 1) {
            first_sample = next
                .first_chunk
                .checked_sub(runs[i].first_chunk)
                .and_then(|chunks| chunks.checked_mul(runs[i].samples_per_chunk))
                .and_then(|samples| samples.checked_add(first_sample))
                .ok_or_else(|| invalid("stsc first sample overflows"))?;
        }
    }

    let (offsets_at, width) = offsets;
    if offsets_at.end.saturating_sub(offsets_at.content) < 4 {
        return Err(invalid("chunk offset table is too small"));
    }
    let declared = u32_at(io, offsets_at.content).await?;
    let first = offsets_at.content + 4;
    let n = count(declared, first, offsets_at.end, width, 8, budget)?;
    let mut chunk_offsets = Vec::with_capacity(n);
    if width == 4 {
        entries::<4>(io, first, n, |e| {
            chunk_offsets.push(u64::from(u32::from_be_bytes(e)))
        })
        .await?;
    } else {
        entries::<8>(io, first, n, |e| chunk_offsets.push(u64::from_be_bytes(e))).await?;
    }

    if stsz.end.saturating_sub(stsz.content) < 8 {
        return Err(invalid("stsz is too small"));
    }
    let size = u32_at(io, stsz.content).await?;
    let sample_count = u32_at(io, stsz.content + 4).await?;
    let mapped_samples = match runs.last() {
        Some(last) => {
            let chunks = (chunk_offsets.len() as u64 + 1)
                .checked_sub(u64::from(last.first_chunk))
                .filter(|&chunks| chunks > 0)
                .ok_or_else(|| invalid("stsc entry exceeds the chunk count"))?;
            u64::from(last.first_sample - 1) + chunks * u64::from(last.samples_per_chunk)
        }
        None if chunk_offsets.is_empty() => 0,
        None => return Err(invalid("has no stsc entries")),
    };
    if mapped_samples != u64::from(sample_count) {
        return Err(invalid("stsc and stsz sample counts differ"));
    }
    let sizes = if size > 0 {
        Sizes::Fixed(size)
    } else {
        let first = stsz.content + 8;
        let n = count(sample_count, first, stsz.end, 4, 4, budget)?;
        let mut sizes = Vec::with_capacity(n);
        entries::<4>(io, first, n, |e| sizes.push(u32::from_be_bytes(e))).await?;
        Sizes::Each(sizes)
    };

    Ok(Some(Track {
        id,
        runs,
        chunk_offsets,
        sizes,
        sample_count,
        stream_len: io.len(),
    }))
}

/// The sample tables of the tracks under the file's `moov`, read through `io`, which
/// holds the stream `structure` was parsed from.
///
/// A track without all of the tables is left out; a table that is there but
/// malformed, a repeated table box, or a repeated track id is an error.
pub async fn sample_tables_async(structure: &Structure, io: &mut Io) -> Result<SampleTables> {
    if structure.container_id() != ID {
        return Err(Error::UnsupportedFormat);
    }
    let Some(moov) = structure
        .segments()
        .iter()
        .find(|s| s.name() == Name::FourCC(*b"moov"))
    else {
        return Ok(SampleTables { tracks: Vec::new() });
    };
    let range = moov.range();

    let mut found: Vec<Found> = Vec::new();
    walk(io, range.offset(), range.end(), &mut |n: &Node<'_>| {
        if n.path == "/moov/trak" {
            if found.len() >= MAX_TRACKS {
                return Err(Error::LimitExceeded {
                    what: "BMFF tracks",
                    limit: MAX_TRACKS as u64,
                });
            }
            found.push(Found::default());
            return Ok(());
        }
        let (Some(slot), Some(track)) = (n.path.strip_prefix("/moov/trak/"), found.last_mut())
        else {
            return Ok(());
        };
        let at = At {
            content: n.range.offset() + u64::from(n.header_len) + 4,
            end: n.range.end(),
            version: n.version.unwrap_or(0),
        };
        match slot {
            "tkhd" => once(&mut track.tkhd, at),
            "mdia" => bump(&mut track.levels[0]),
            "mdia/minf" => bump(&mut track.levels[1]),
            "mdia/minf/stbl" => bump(&mut track.levels[2]),
            "mdia/minf/stbl/stsc" => once(&mut track.stsc, at),
            "mdia/minf/stbl/stco" => once(&mut track.stco, at),
            "mdia/minf/stbl/co64" => once(&mut track.co64, at),
            "mdia/minf/stbl/stsz" => once(&mut track.stsz, at),
            _ => Ok(()),
        }
    })
    .await?;

    let mut budget = MAX_SEGMENT_SIZE;
    let mut tracks: Vec<Track> = Vec::with_capacity(found.len());
    for f in &found {
        if let Some(t) = track(io, f, &mut budget).await? {
            if tracks.iter().any(|other| other.id == t.id) {
                return Err(invalid("track id is repeated"));
            }
            tracks.push(t);
        }
    }
    Ok(SampleTables { tracks })
}

fn bump(count: &mut u8) -> Result<()> {
    *count = count.saturating_add(1);
    Ok(())
}

/// [`sample_tables_async`] with blocking reads from `src`, the stream `structure`
/// was parsed from.
pub fn sample_tables<R: Read + Seek + ?Sized>(
    structure: &Structure,
    src: &mut R,
) -> Result<SampleTables> {
    block_on(structure.total_size(), src, |mut io| async move {
        sample_tables_async(structure, &mut io).await
    })
}
