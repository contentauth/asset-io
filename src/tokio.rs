// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

//! Async stream adapters, enabled by the `tokio` feature.
//!
//! These functions drive the sans-I/O core with Tokio's [`AsyncRead`],
//! [`AsyncSeek`] and [`AsyncWrite`] traits. No blocking I/O or executor is used
//! inside the adapters. Sources must be seekable and remain unchanged between
//! parsing and subsequent reads or writes. Sink callbacks run synchronously on
//! the calling task and should not block.
//!
//! ```no_run
//! # async fn example() -> asset_io::Result<()> {
//! let registry = asset_io::HandlerRegistry::builtin();
//! let mut src = tokio::fs::File::open("image.jpg").await?;
//! let structure = asset_io::tokio::parse(&registry, &mut src, None).await?;
//! let updates = asset_io::Updates::new().remove_c2pa();
//! let mut out = tokio::fs::File::create("out.jpg").await?;
//! asset_io::tokio::write(
//!     &structure,
//!     &mut src,
//!     &mut out,
//!     &updates,
//!     &mut asset_io::NullSink,
//! )
//! .await?;
//! # Ok(())
//! # }
//! ```

use std::{fmt, io::SeekFrom, ops::Deref, sync::Arc};

use ::tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, AsyncWrite, AsyncWriteExt};

use crate::{
    execute::Action,
    plan::WritePlan,
    task::{Progress, Task},
    ByteRange, HandlerRegistry, Item, Result, Sink, Structure, Updates,
};

/// A parsed asset holding an asynchronous source.
///
/// Uses the same source-independent representation as [`crate::Asset`].
/// I/O methods borrow `&mut self` exclusively: no source borrow guard or lock is
/// held across an await, and futures are `Send` when their inputs are `Send`.
/// It is `Sync` when `S: Sync`, so its geometry can be shared across threads.
/// The source must remain unchanged while its structure is in use.
///
/// Geometry is available through [`Deref`]. To read an item borrowed from this
/// asset without cloning it, use [`split_mut`](Self::split_mut) with the free
/// adapter functions:
///
/// ```no_run
/// # async fn example() -> asset_io::Result<()> {
/// let mut asset =
///     asset_io::tokio::Asset::open(tokio::fs::File::open("image.jpg").await?, None).await?;
/// let (structure, source) = asset.split_mut();
/// if let Some(item) = structure.c2pa_item()? {
///     let store = asset_io::tokio::read_content(structure, source, item).await?;
/// }
/// # Ok(())
/// # }
/// ```
pub struct Asset<S> {
    structure: Arc<Structure>,
    source: S,
}

impl<S> Asset<S> {
    /// Pair a structure, owned or [shared](Arc), with the source it describes
    /// without reparsing.
    pub fn from_parts(structure: impl Into<Arc<Structure>>, source: S) -> Self {
        Self {
            structure: structure.into(),
            source,
        }
    }

    /// The parsed structure.
    pub fn structure(&self) -> &Structure {
        &self.structure
    }

    /// The structure, to share; see [`crate::Asset::shared_structure`].
    pub fn shared_structure(&self) -> &Arc<Structure> {
        &self.structure
    }

    /// The same structure with another source; see [`crate::Asset::rebind`].
    pub fn rebind<T>(&self, source: T) -> Asset<T> {
        Asset::from_parts(Arc::clone(&self.structure), source)
    }

    /// Mutable access to the source for custom operations.
    pub fn source_mut(&mut self) -> &mut S {
        &mut self.source
    }

    /// Borrow the structure and source separately, allowing an item borrowed
    /// from the structure to be passed to an async adapter.
    pub fn split_mut(&mut self) -> (&Structure, &mut S) {
        (&self.structure, &mut self.source)
    }

    /// Recover the structure and source. The structure is cloned if another
    /// asset shares it; see [`into_shared_parts`](Self::into_shared_parts).
    pub fn into_parts(self) -> (Structure, S) {
        (Arc::unwrap_or_clone(self.structure), self.source)
    }

    /// Recover the shared structure and source.
    pub fn into_shared_parts(self) -> (Arc<Structure>, S) {
        (self.structure, self.source)
    }

    /// Recover the source, discarding the structure.
    pub fn into_source(self) -> S {
        self.source
    }

    /// Recover the source-independent asset, without reparsing.
    pub fn into_asset(self) -> crate::Asset<S> {
        crate::Asset::from_parts(self.structure, self.source)
    }
}

impl<S: AsyncRead + AsyncSeek + Unpin> Asset<S> {
    /// Parse with the built-in handlers; format selection follows [`parse`].
    pub async fn open(source: S, format: Option<&str>) -> Result<Self> {
        Self::open_with(&HandlerRegistry::builtin(), source, format).await
    }

    /// Parse with the caller's registry; format selection follows [`parse`].
    pub async fn open_with(
        registry: &HandlerRegistry,
        mut source: S,
        format: Option<&str>,
    ) -> Result<Self> {
        let structure = parse(registry, &mut source, format).await?;
        Ok(Self::from_parts(structure, source))
    }

    /// Read an item's stored bytes; see [`read_item`].
    ///
    /// For an item borrowed from this asset, use [`split_mut`](Self::split_mut)
    /// and the free function, or clone the item before calling this method.
    pub async fn read_item(&mut self, item: &Item) -> Result<Vec<u8>> {
        let (structure, source) = self.split_mut();
        read_item(structure, source, item).await
    }

    /// Read an item's decoded content; borrowing follows
    /// [`read_item`](Self::read_item).
    pub async fn read_content(&mut self, item: &Item) -> Result<Vec<u8>> {
        let (structure, source) = self.split_mut();
        read_content(structure, source, item).await
    }

    /// Read the combined C2PA store; see [`c2pa_store`].
    pub async fn c2pa_store(&mut self) -> Result<Option<Vec<u8>>> {
        let (structure, source) = self.split_mut();
        c2pa_store(structure, source).await
    }

    /// Read the XMP packet; see [`xmp`].
    pub async fn xmp(&mut self) -> Result<Option<Vec<u8>>> {
        let (structure, source) = self.split_mut();
        xmp(structure, source).await
    }

    /// Read a range; see [`read_range`].
    pub async fn read_range(&mut self, range: ByteRange) -> Result<Vec<u8>> {
        let (structure, source) = self.split_mut();
        read_range(structure, source, range).await
    }

    /// Deliver every byte to `sink`; see [`read`].
    pub async fn read<K: Sink + Send + ?Sized>(&mut self, sink: &mut K) -> Result<()> {
        let (structure, source) = self.split_mut();
        read(structure, source, sink).await
    }

    /// Build the write plan; see [`write_plan`].
    pub async fn write_plan<'a>(&mut self, updates: &'a Updates) -> Result<WritePlan<'a>> {
        let (structure, source) = self.split_mut();
        write_plan(structure, source, updates).await
    }

    /// Compute the output structure without writing.
    pub async fn plan(&mut self, updates: &Updates) -> Result<Structure> {
        Ok(self.write_plan(updates).await?.into_structure())
    }

    /// Write updated bytes and return the output structure; see [`write()`].
    ///
    /// Pair the returned structure with the destination using
    /// [`from_parts`](Self::from_parts) to read it without reparsing.
    pub async fn write<W, K>(
        &mut self,
        out: &mut W,
        updates: &Updates,
        sink: &mut K,
    ) -> Result<Structure>
    where
        W: AsyncWrite + Unpin + ?Sized,
        K: Sink + ?Sized,
    {
        let (structure, source) = self.split_mut();
        write(structure, source, out, updates, sink).await
    }
}

impl<S> From<crate::Asset<S>> for Asset<S> {
    fn from(inner: crate::Asset<S>) -> Self {
        let (structure, source) = inner.into_shared_parts();
        Self::from_parts(structure, source)
    }
}

impl<S> Deref for Asset<S> {
    type Target = Structure;

    fn deref(&self) -> &Structure {
        self.structure()
    }
}

impl<S> fmt::Debug for Asset<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Asset")
            .field("structure", self.structure())
            .finish_non_exhaustive()
    }
}

/// Run a task using asynchronous reads from `src`.
///
/// This also supports custom computations composed from the core's `*_async`
/// methods. Adjacent requests avoid seeking; each task starts with an unknown
/// source position. Errors and cancellation may leave the source repositioned.
pub async fn run<T, R>(mut task: Task<'_, T>, src: &mut R) -> Result<T>
where
    R: AsyncRead + AsyncSeek + Unpin + ?Sized,
{
    let mut at = None;
    loop {
        match task.resume()? {
            Progress::Yield => {
                let mut yielded = false;
                std::future::poll_fn(|cx| {
                    if yielded {
                        std::task::Poll::Ready(())
                    } else {
                        yielded = true;
                        cx.waker().wake_by_ref();
                        std::task::Poll::Pending
                    }
                })
                .await;
            }
            Progress::Read(mut req) => {
                if at != Some(req.offset()) {
                    src.seek(SeekFrom::Start(req.offset())).await?;
                }
                let offset = req.offset();
                let window = req.window_len() as u64;
                let buf = req.buffer();
                buf.clear();
                (&mut *src).take(window).read_to_end(buf).await?;
                at = Some(offset + buf.len() as u64);
            }
            Progress::Done(value) => return Ok(value),
        }
    }
}

/// Parse `src` using an explicit extension or MIME type, or detect it with `None`.
///
/// Content detection takes precedence over an explicit format. If detection
/// finds no handler, `format` selects one by extension or MIME type.
/// Stream length is determined by seeking to its end; parsing uses absolute
/// offsets from the beginning, not its current position.
pub async fn parse<R>(
    registry: &HandlerRegistry,
    src: &mut R,
    format: Option<&str>,
) -> Result<Structure>
where
    R: AsyncRead + AsyncSeek + Unpin + ?Sized,
{
    let total = src.seek(SeekFrom::End(0)).await?;
    run(Structure::parse_task(registry, total, format), src).await
}

/// Read an item's stored bytes, concatenating its extents without decoding.
pub async fn read_item<R>(structure: &Structure, src: &mut R, item: &Item) -> Result<Vec<u8>>
where
    R: AsyncRead + AsyncSeek + Unpin + ?Sized,
{
    run(
        Task::new(structure.total_size(), |mut io| async move {
            structure.read_item_async(&mut io, item).await
        }),
        src,
    )
    .await
}

/// Read an item's content, undoing its transfer encoding when supported.
pub async fn read_content<R>(structure: &Structure, src: &mut R, item: &Item) -> Result<Vec<u8>>
where
    R: AsyncRead + AsyncSeek + Unpin + ?Sized,
{
    run(
        Task::new(structure.total_size(), |mut io| async move {
            structure.read_content_async(&mut io, item).await
        }),
        src,
    )
    .await
}

/// Read the C2PA manifest store, combining BMFF original/update stores; see
/// [`Structure::c2pa_store`]. [`Structure::c2pa_item`] finds the item without I/O.
pub async fn c2pa_store<R>(structure: &Structure, src: &mut R) -> Result<Option<Vec<u8>>>
where
    R: AsyncRead + AsyncSeek + Unpin + ?Sized,
{
    run(
        Task::new(structure.total_size(), |mut io| async move {
            structure.c2pa_store_async(&mut io).await
        }),
        src,
    )
    .await
}

/// Read the XMP packet, reassembled if the container splits it; see
/// [`Structure::xmp`].
pub async fn xmp<R>(structure: &Structure, src: &mut R) -> Result<Option<Vec<u8>>>
where
    R: AsyncRead + AsyncSeek + Unpin + ?Sized,
{
    run(
        Task::new(structure.total_size(), |mut io| async move {
            structure.xmp_async(&mut io).await
        }),
        src,
    )
    .await
}

/// Read a range of the source; see [`Structure::read_range`].
pub async fn read_range<R>(structure: &Structure, src: &mut R, range: ByteRange) -> Result<Vec<u8>>
where
    R: AsyncRead + AsyncSeek + Unpin + ?Sized,
{
    run(
        Task::new(structure.total_size(), |mut io| async move {
            structure.read_range_async(&mut io, range).await
        }),
        src,
    )
    .await
}

/// Deliver every byte of the source to `sink`, in file order; see
/// [`Structure::read`]. The sink runs synchronously on the calling task.
pub async fn read<R, K>(structure: &Structure, src: &mut R, sink: &mut K) -> Result<()>
where
    R: AsyncRead + AsyncSeek + Unpin + ?Sized,
    K: Sink + Send + ?Sized,
{
    run(
        Task::new(structure.total_size(), |mut io| async move {
            structure.read_async(&mut io, sink).await
        }),
        src,
    )
    .await
}

/// Plan a write against the source from which `structure` was parsed.
pub async fn write_plan<'a, R>(
    structure: &Structure,
    src: &mut R,
    updates: &'a Updates,
) -> Result<WritePlan<'a>>
where
    R: AsyncRead + AsyncSeek + Unpin + ?Sized,
{
    run(structure.write_plan_task(updates), src).await
}

/// Execute a plan, writing from `out`'s current position and flushing on success.
///
/// Sink offsets are relative to the first byte written. Errors, sink
/// cancellation, or dropping this future can leave partial output; the operation
/// is not transactional. An existing destination is not truncated.
pub async fn execute<R, W, S>(
    plan: &WritePlan<'_>,
    src: &mut R,
    out: &mut W,
    sink: &mut S,
) -> Result<()>
where
    R: AsyncRead + AsyncSeek + Unpin + ?Sized,
    W: AsyncWrite + Unpin + ?Sized,
    S: Sink + ?Sized,
{
    let mut execution = plan.start();
    let mut at = None;
    loop {
        match execution.step(sink)? {
            Action::Read { offset, buf } => {
                if at != Some(offset) {
                    src.seek(SeekFrom::Start(offset)).await?;
                }
                src.read_exact(buf).await?;
                at = Some(offset + buf.len() as u64);
            }
            Action::Write(bytes) => out.write_all(bytes).await?,
            Action::Done => break,
        }
    }
    out.flush().await?;
    Ok(())
}

/// Plan and execute a write, returning the output layout without reparsing.
///
/// Output positioning, flushing, and partial-output behavior match [`execute`].
pub async fn write<R, W, S>(
    structure: &Structure,
    src: &mut R,
    out: &mut W,
    updates: &Updates,
    sink: &mut S,
) -> Result<Structure>
where
    R: AsyncRead + AsyncSeek + Unpin + ?Sized,
    W: AsyncWrite + Unpin + ?Sized,
    S: Sink + ?Sized,
{
    let plan = write_plan(structure, src, updates).await?;
    execute(&plan, src, out, sink).await?;
    Ok(plan.into_structure())
}
