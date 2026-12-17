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

//! A parsed asset with an optional source, independent of how I/O is driven.

use std::{
    fmt,
    io::{Read, Seek, Write},
    ops::Deref,
    sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError},
};

use crate::{
    embedded::{EmbeddedAsset, ScanLimits},
    error::{Error, Result},
    item::Item,
    patch::Patch,
    plan::WritePlan,
    range::ByteRange,
    registry::HandlerRegistry,
    sink::Sink,
    structure::Structure,
    task::Task,
    thumbnail::Thumbnail,
    updates::Updates,
    walk::Node,
};

/// A parsed [`Structure`] together with a source it describes.
///
/// `S` has no required traits: it may be a stream, a foreign-language handle,
/// or an application-defined source identifier. [`Asset<()>`] holds no source.
/// The `*_task` methods never access `S`; the caller supplies the bytes through
/// [`Task::resume`]. Only the blocking convenience methods require [`Read`] and
/// [`Seek`].
///
/// [`Structure`] is I/O-free: every method that needs bytes takes the source
/// again. An `Asset` holds the source, so those calls need only their own
/// arguments:
///
/// ```no_run
/// # use asset_io::{Asset, NullSink, Updates};
/// # fn main() -> asset_io::Result<()> {
/// // Enable the `jpeg` feature for this example.
/// let asset = Asset::open(std::fs::File::open("image.jpg")?, None)?;
/// if let Some(item) = asset.c2pa_item()? {
///     let exclusions = asset.c2pa_data_hash_exclusions(item)?;
///     let store = asset.read_content(item)?;
///     println!(
///         "{} store bytes, {} excluded ranges",
///         store.len(),
///         exclusions.len()
///     );
/// }
/// let mut out = std::fs::File::create("out.jpg")?;
/// asset.write(&mut out, &Updates::new().remove_c2pa(), &mut NullSink)?;
/// # Ok(())
/// # }
/// ```
///
/// It dereferences to its [`Structure`], so the methods that need no I/O
/// (`items`, `segments`, `c2pa_item`, `supports_named_boxes`, `c2pa_data_hash_exclusions`, ...) are
/// available directly. Where both define a method, the `Asset` one reads from
/// the held source.
///
/// `S` may be owned (a [`File`](std::fs::File)) or borrowed (`&mut File`). The
/// source must keep the bytes the structure describes; nothing checks this.
///
/// Blocking methods take `&self`, so an [`Item`] borrowed from the asset can be passed
/// back to it. Each call holds the source exclusively; another call on the same
/// asset while it runs, from another thread or from inside a [`Sink`] or
/// callback, fails with [`Error::Io`] rather than waiting or reading
/// concurrently.
///
/// `Asset<S>` is `Sync` when `S: Send`, so it can be shared through an
/// [`Arc`](std::sync::Arc). Task methods borrow only the structure, so any
/// number of threads can drive tasks on a shared asset at once, each reading
/// from its own source.
///
/// The structure is shared: [`rebind`](Self::rebind) pairs it with another
/// source holding the same bytes, without parsing or copying it.
///
/// With the `tokio` feature, `asset_io::tokio::Asset` holds an async source.
/// [`Structure`]'s `*_async` methods compose custom sans-I/O computations.
pub struct Asset<S = ()> {
    structure: Arc<Structure>,
    source: Mutex<S>,
}

impl<S> Asset<S> {
    /// An asset from a structure, owned or [shared](Arc), and the stream it
    /// describes: one parsed elsewhere, or the structure a write returned paired
    /// with its output, so the output can be read or
    /// [patched](Self::patch_exact) without parsing it again.
    pub fn from_parts(structure: impl Into<Arc<Structure>>, source: S) -> Self {
        Self {
            structure: structure.into(),
            source: Mutex::new(source),
        }
    }

    /// The structure.
    pub fn structure(&self) -> &Structure {
        &self.structure
    }

    /// The structure, to share with other assets or with an
    /// [`Operation`](crate::operation::Operation).
    pub fn shared_structure(&self) -> &Arc<Structure> {
        &self.structure
    }

    /// The same structure with another source, which must hold the bytes it
    /// describes: a copy of this asset, or a stream that was set aside while this
    /// one was in use. Neither is parsed and the structure is not copied.
    pub fn rebind<T>(&self, source: T) -> Asset<T> {
        Asset::from_parts(Arc::clone(&self.structure), source)
    }

    /// The source, for reads this type does not provide, such as an
    /// [`EmbeddedAsset::reader`].
    pub fn source_mut(&mut self) -> &mut S {
        self.source
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Borrow the structure and source separately, for a driver that needs
    /// mutable source access while borrowing an item or task from the structure.
    pub fn split_mut(&mut self) -> (&Structure, &mut S) {
        let source = self
            .source
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        (&self.structure, source)
    }

    /// The structure and the source. The structure is cloned if another asset
    /// shares it; see [`into_shared_parts`](Self::into_shared_parts).
    pub fn into_parts(self) -> (Structure, S) {
        let (structure, source) = self.into_shared_parts();
        (Arc::unwrap_or_clone(structure), source)
    }

    /// The shared structure and the source.
    pub fn into_shared_parts(self) -> (Arc<Structure>, S) {
        let source = self
            .source
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        (self.structure, source)
    }

    /// The source, discarding the structure.
    pub fn into_source(self) -> S {
        self.into_parts().1
    }

    /// Read an item's stored bytes without accessing the held source.
    ///
    /// Supply bytes from the source this structure describes through
    /// [`Task::resume`], or run the task with a blocking or async driver.
    /// The task borrows only the structure and item, not `S`.
    pub fn read_item_task<'a>(&'a self, item: &'a Item) -> Task<'a, Vec<u8>> {
        let structure = &self.structure;
        Task::new(structure.total_size(), move |mut io| async move {
            structure.read_item_async(&mut io, item).await
        })
    }

    /// Read an item's decoded content without accessing the held source; see
    /// [`read_item_task`](Self::read_item_task).
    pub fn read_content_task<'a>(&'a self, item: &'a Item) -> Task<'a, Vec<u8>> {
        let structure = &self.structure;
        Task::new(structure.total_size(), move |mut io| async move {
            structure.read_content_async(&mut io, item).await
        })
    }

    /// Read the combined C2PA store without accessing the held source; see
    /// [`read_item_task`](Self::read_item_task).
    pub fn c2pa_store_task(&self) -> Task<'_, Option<Vec<u8>>> {
        let structure = &self.structure;
        Task::new(structure.total_size(), move |mut io| async move {
            structure.c2pa_store_async(&mut io).await
        })
    }

    /// Read the XMP packet without accessing the held source; see
    /// [`read_item_task`](Self::read_item_task) and [`Structure::xmp`].
    pub fn xmp_task(&self) -> Task<'_, Option<Vec<u8>>> {
        let structure = &*self.structure;
        Task::new(structure.total_size(), move |mut io| async move {
            structure.xmp_async(&mut io).await
        })
    }

    /// Read a range without accessing the held source; see
    /// [`read_item_task`](Self::read_item_task) and [`Structure::read_range`].
    pub fn read_range_task(&self, range: ByteRange) -> Task<'_, Vec<u8>> {
        let structure = &*self.structure;
        Task::new(structure.total_size(), move |mut io| async move {
            structure.read_range_async(&mut io, range).await
        })
    }

    /// Deliver every byte of the asset to `sink` without accessing the held
    /// source; see [`read_item_task`](Self::read_item_task) and
    /// [`Structure::read`]. Each chunk borrows the bytes the caller supplied.
    pub fn read_task<'a, K: Sink + Send + ?Sized>(&'a self, sink: &'a mut K) -> Task<'a, ()> {
        let structure = &*self.structure;
        Task::new(structure.total_size(), move |mut io| async move {
            structure.read_async(&mut io, sink).await
        })
    }

    /// Build a write plan without accessing the held source; see
    /// [`Structure::write_plan_task`].
    ///
    /// Execute the returned plan without I/O traits using [`WritePlan::start`].
    pub fn write_plan_task<'f, 'a: 'f>(&'f self, updates: &'a Updates) -> Task<'f, WritePlan<'a>> {
        self.structure.write_plan_task(updates)
    }

    /// Compute the in-place patch that fills the C2PA store's placeholder
    /// with `store`, without accessing the held source; see
    /// [`Structure::c2pa_store_patch_async`]. Write the result's
    /// [`chunks`](Patch::chunks) to the asset, or [`apply`](Patch::apply) it.
    pub fn c2pa_store_patch_task<'a>(&'a self, store: &'a [u8]) -> Task<'a, Patch<'a>> {
        let structure = &self.structure;
        Task::new(structure.total_size(), move |mut io| async move {
            structure.c2pa_store_patch_async(&mut io, store).await
        })
    }

    fn src(&self) -> Result<MutexGuard<'_, S>> {
        match self.source.try_lock() {
            Ok(guard) => Ok(guard),
            // Every operation seeks to absolute offsets, so a source left behind
            // by a panicking sink or callback is still usable.
            Err(TryLockError::Poisoned(poisoned)) => Ok(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => Err(Error::Io(std::io::Error::other(
                "the asset's source is in use by an operation that is still running",
            ))),
        }
    }
}

impl Asset<()> {
    /// A source-free asset. Its tasks ask the caller for bytes as needed.
    pub fn from_structure(structure: Structure) -> Self {
        Self::from_parts(structure, ())
    }

    /// Attach a source or source identifier without reparsing.
    ///
    /// The source must represent the bytes this structure describes.
    pub fn with_source<S>(self, source: S) -> Asset<S> {
        Asset::from_parts(self.structure, source)
    }

    /// Parse a source of `total` bytes with the built-in handlers, without doing
    /// I/O. Drive the task to obtain a source-free asset, then optionally attach a
    /// source with [`with_source`](Self::with_source).
    ///
    /// Format selection and errors follow [`Structure::parse_task`].
    pub fn open_task(total: u64, format: Option<&str>) -> Task<'_, Self> {
        let registry = HandlerRegistry::builtin();
        Task::new(total, move |mut io| async move {
            Structure::parse_async(&registry, &mut io, format)
                .await
                .map(Self::from_structure)
        })
    }

    /// Parse with the caller's registry without doing I/O; see
    /// [`open_task`](Self::open_task).
    pub fn open_with_task<'a>(
        registry: &'a HandlerRegistry,
        total: u64,
        format: Option<&'a str>,
    ) -> Task<'a, Self> {
        Task::new(total, move |mut io| async move {
            Structure::parse_async(registry, &mut io, format)
                .await
                .map(Self::from_structure)
        })
    }
}

impl<S: Read + Seek> Asset<S> {
    /// Parse `source` with the [built-in](HandlerRegistry::builtin) handlers of
    /// the enabled container features.
    ///
    /// Content detection takes precedence. If no handler recognizes the content,
    /// `Some(format)` selects a handler by extension or MIME type; with `None`,
    /// parsing fails. With no container feature enabled, every format is unsupported.
    ///
    /// For applications. A library should take a registry from its caller and
    /// use [`open_with`](Self::open_with), so the caller's handlers are used.
    pub fn open(source: S, format: Option<&str>) -> Result<Self> {
        Self::open_with(&HandlerRegistry::builtin(), source, format)
    }

    /// Parse `source` with a handler from `registry`; see [`Structure::parse`].
    /// Format selection is as for [`open`](Self::open).
    pub fn open_with(
        registry: &HandlerRegistry,
        mut source: S,
        format: Option<&str>,
    ) -> Result<Self> {
        let structure = Structure::parse(registry, &mut source, format)?;
        Ok(Self::from_parts(structure, source))
    }

    /// See [`Structure::read_item`].
    pub fn read_item(&self, item: &Item) -> Result<Vec<u8>> {
        self.structure.read_item(&mut *self.src()?, item)
    }

    /// See [`Structure::read_content`].
    pub fn read_content(&self, item: &Item) -> Result<Vec<u8>> {
        self.structure.read_content(&mut *self.src()?, item)
    }

    /// See [`Structure::read_range`].
    pub fn read_range(&self, range: ByteRange) -> Result<Vec<u8>> {
        self.structure.read_range(&mut *self.src()?, range)
    }

    /// See [`Structure::stream_range`].
    pub fn stream_range<F>(&self, range: ByteRange, buf: &mut [u8], f: F) -> Result<()>
    where
        F: FnMut(&[u8]) -> Result<()>,
    {
        self.structure
            .stream_range(&mut *self.src()?, range, buf, f)
    }

    /// See [`Structure::read`].
    pub fn read(&self, sink: &mut dyn Sink) -> Result<()> {
        self.structure.read(&mut *self.src()?, sink)
    }

    /// See [`Structure::walk`].
    pub fn walk<F>(&self, f: F) -> Result<()>
    where
        F: FnMut(&Node<'_>) -> Result<()>,
    {
        self.structure.walk(&mut *self.src()?, f)
    }

    /// See [`Structure::c2pa_store`].
    pub fn c2pa_store(&self) -> Result<Option<Vec<u8>>> {
        self.structure.c2pa_store(&mut *self.src()?)
    }

    /// See [`Structure::xmp`].
    pub fn xmp(&self) -> Result<Option<Vec<u8>>> {
        self.structure.xmp(&mut *self.src()?)
    }

    /// See [`Structure::embedded_thumbnail`].
    pub fn embedded_thumbnail(&self) -> Result<Option<Thumbnail>> {
        self.structure.embedded_thumbnail(&mut *self.src()?)
    }

    /// See [`Structure::exif_info`].
    #[cfg(feature = "exif")]
    pub fn exif_info(&self) -> Result<Option<crate::ExifInfo>> {
        self.structure.exif_info(&mut *self.src()?)
    }

    /// See [`Structure::scan_embedded`]. Read an embedded asset's bytes through
    /// [`source_mut`](Self::source_mut) and [`EmbeddedAsset::reader`].
    pub fn scan_embedded(
        &self,
        registry: &HandlerRegistry,
        limits: ScanLimits,
    ) -> Result<Vec<EmbeddedAsset>> {
        self.structure
            .scan_embedded(&mut *self.src()?, registry, limits)
    }

    /// See [`Structure::plan`].
    pub fn plan(&self, updates: &Updates) -> Result<Structure> {
        self.structure.plan(&mut *self.src()?, updates)
    }

    /// See [`Structure::write_plan`](Structure::write_plan).
    pub fn write_plan<'a>(&self, updates: &'a Updates) -> Result<WritePlan<'a>> {
        self.structure.write_plan(&mut *self.src()?, updates)
    }

    /// Write the asset with `updates` applied to `out`, which is written from its
    /// current position, and return the output's structure; see
    /// [`Structure::write`]. Pair the result with `out` in
    /// [`from_parts`](Self::from_parts) to read or patch the output without
    /// parsing it again.
    pub fn write(
        &self,
        out: &mut dyn Write,
        updates: &Updates,
        sink: &mut dyn Sink,
    ) -> Result<Structure> {
        self.structure.write(&mut *self.src()?, out, updates, sink)
    }
}

impl<S: Read + Write + Seek> Asset<S> {
    /// Overwrite an item's bytes in the source, zero-filling the rest; see
    /// [`Structure::patch`]. The structure is unchanged.
    pub fn patch(&self, item: &Item, data: &[u8]) -> Result<()> {
        self.structure.patch(&mut *self.src()?, item, data)
    }

    /// Fill a placeholder in the source with exactly as many bytes as it holds;
    /// see [`Structure::patch_exact`]. The structure is unchanged.
    pub fn patch_exact(&self, item: &Item, data: &[u8]) -> Result<()> {
        self.structure.patch_exact(&mut *self.src()?, item, data)
    }

    /// Fill the C2PA store's placeholder in the source with the whole store; see
    /// [`Structure::patch_c2pa_store`]. The structure is unchanged.
    pub fn patch_c2pa_store(&self, store: &[u8]) -> Result<()> {
        self.structure.patch_c2pa_store(&mut *self.src()?, store)
    }
}

impl<S> Deref for Asset<S> {
    type Target = Structure;

    fn deref(&self) -> &Structure {
        &self.structure
    }
}

impl<S> fmt::Debug for Asset<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Asset")
            .field("structure", &self.structure)
            .finish_non_exhaustive()
    }
}
