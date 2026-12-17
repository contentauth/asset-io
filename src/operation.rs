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

//! Whole operations driven one event at a time, borrowing nothing; see
//! [`Operation`].
//!
//! This is the shape a binding to another language needs: an object it can
//! keep between calls, that never calls back, and that leaves every byte of
//! I/O, and every wait for it, to the caller. The C bindings and the
//! Wasm/JavaScript bindings are thin wrappers over it.

use std::sync::Arc;

use crate::{
    error::{Error, Result},
    execute::{Action, OwnedExecution},
    patch::{Patch, PatchWrite},
    plan::WritePlan,
    registry::HandlerRegistry,
    segment::Role,
    sink::Chunk,
    structure::{SegmentId, Structure},
    task::{Progress, ReadRequest, Task},
    updates::Updates,
};

/// Zero bytes for a patch's zero-fill.
static ZEROS: [u8; 64 * 1024] = [0; 64 * 1024];

/// What [`Operation::step`] asks the caller to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// Supply source bytes: see [`Operation::read_request`].
    Read,
    /// Consume output bytes: see [`Operation::write_data`].
    Write,
    /// No I/O is needed; step again when convenient. An async caller should
    /// yield to its scheduler first.
    Yield,
    /// Finished; take the result, if any.
    Done,
}

/// The read an operation is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReadInfo {
    /// Where in the source the bytes are wanted.
    pub offset: u64,
    /// The fewest bytes the operation can go on with; fewer is an unexpected
    /// end of the source.
    pub min_len: usize,
    /// The most bytes it wants.
    pub max_len: usize,
}

/// The bytes of a [`Event::Write`], borrowed until the next step.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct WriteChunk<'a> {
    /// Absolute offset: in the output for a write, in the patched asset for a
    /// patch.
    pub offset: u64,
    /// The segment the bytes belong to (for a patch, that of the first byte),
    /// if known.
    pub segment: Option<SegmentId>,
    /// Which part of that segment they are, if known.
    pub role: Option<Role>,
    /// The bytes.
    pub data: &'a [u8],
}

enum Output {
    Structure(Structure),
    Bytes(Option<Vec<u8>>),
    Patch(Patch<'static>),
}

enum Finished {
    Structure(Structure),
    Bytes(Option<Vec<u8>>),
}

enum Phase {
    Task(Task<'static, Output>),
    Plan {
        task: Task<'static, WritePlan<'static>>,
        execute: bool,
    },
    Execute(Box<OwnedExecution<'static>>),
    Patch {
        patch: Patch<'static>,
        next: usize,
        done: u64,
    },
    Done(Option<Finished>),
    /// Failed; with the host's error if the caller reported one.
    Failed(Option<HostError>),
}

/// An I/O error the caller reported with [`Operation::fail`], kept so every
/// later call can report it again.
struct HostError {
    kind: std::io::ErrorKind,
    message: String,
}

impl HostError {
    fn error(&self) -> Error {
        Error::Io(std::io::Error::new(self.kind, self.message.clone()))
    }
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

#[derive(Clone, Copy)]
struct Tag {
    segment: Option<SegmentId>,
    role: Option<Role>,
    offset: u64,
    start: usize,
    len: usize,
}

enum Current {
    None,
    Execute(usize),
    PatchBytes { write: usize, tag: Tag },
    PatchZeros(Tag),
}

enum Flow<T> {
    Event(Event),
    Done(T),
}

/// A whole operation (parsing, reading, planning, writing or patching) run one
/// event at a time, with every byte of I/O done by the caller.
///
/// An `Operation` borrows nothing: it shares the registry, structure and updates
/// it was made from, and owns everything else. It never calls back. Keep it
/// between calls, `await` your own I/O between steps, and drop it to cancel.
///
/// ```no_run
/// # use asset_io::{operation::{Event, Operation}, HandlerRegistry};
/// # fn main() -> asset_io::Result<()> {
/// # let source: Vec<u8> = Vec::new();
/// let mut op = Operation::parse(HandlerRegistry::builtin(), source.len() as u64, None);
/// loop {
///     match op.step()? {
///         Event::Read => {
///             // Any I/O: blocking, awaited, or bytes already in memory.
///             let req = op.read_request().unwrap();
///             let start = req.offset as usize;
///             let end = (start + req.max_len).min(source.len());
///             op.supply_read(&source[start..end])?;
///         }
///         Event::Done => break,
///         _ => {}
///     }
/// }
/// let structure = op.take_structure()?;
/// # Ok(())
/// # }
/// ```
///
/// - [`Event::Read`]: supply at least `min_len` and at most `max_len` bytes from
///   [`read_request`](Self::read_request)'s offset, by copying them with
///   [`supply_read`](Self::supply_read), or by filling
///   [`read_buffer`](Self::read_buffer) and calling
///   [`commit_read`](Self::commit_read).
/// - [`Event::Write`]: consume [`write_data`](Self::write_data) before the next
///   step.
/// - [`Event::Done`]: take the result with
///   [`take_structure`](Self::take_structure) or
///   [`take_bytes`](Self::take_bytes).
///
/// Errors are final, except stepping with a read still pending, which leaves the
/// read pending. If the caller's own I/O fails, report it with
/// [`fail`](Self::fail) so the operation ends with that error.
pub struct Operation {
    phase: Phase,
    pending: Pending,
    current: Current,
    tags: Vec<Tag>,
    /// The asset a patch is written into, to tag its writes.
    target: Option<Arc<Structure>>,
}

impl std::fmt::Debug for Operation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Operation").finish_non_exhaustive()
    }
}

impl Operation {
    fn new(phase: Phase) -> Self {
        Self {
            phase,
            pending: Pending::None,
            current: Current::None,
            tags: Vec::new(),
            target: None,
        }
    }

    fn task<F>(total: u64, f: impl FnOnce(crate::io::Io) -> F) -> Self
    where
        F: std::future::Future<Output = Result<Output>> + Send + 'static,
    {
        Self::new(Phase::Task(Task::new(total, f)))
    }

    /// Parse a source of `total` bytes; see [`Structure::parse_task`]. Result:
    /// [`take_structure`](Self::take_structure).
    pub fn parse(registry: Arc<HandlerRegistry>, total: u64, format: Option<String>) -> Self {
        Self::task(total, move |mut io| async move {
            Structure::parse_async(&registry, &mut io, format.as_deref())
                .await
                .map(Output::Structure)
        })
    }

    /// Read the item at `index` of [`Structure::items`]: its content if
    /// `decoded`, else the stored bytes. Result: [`take_bytes`](Self::take_bytes).
    pub fn read_item(structure: Arc<Structure>, index: usize, decoded: bool) -> Result<Self> {
        structure
            .items()
            .nth(index)
            .ok_or(Error::NotFound { what: "item" })?;
        Ok(Self::task(
            structure.total_size(),
            move |mut io| async move {
                let item = structure
                    .items()
                    .nth(index)
                    .ok_or(Error::NotFound { what: "item" })?;
                let bytes = if decoded {
                    structure.read_content_async(&mut io, item).await?
                } else {
                    structure.read_item_async(&mut io, item).await?
                };
                Ok(Output::Bytes(Some(bytes)))
            },
        ))
    }

    /// Read the C2PA manifest store; see [`Structure::c2pa_store`]. Result:
    /// [`take_bytes`](Self::take_bytes), `None` if there is none.
    pub fn c2pa_store(structure: Arc<Structure>) -> Self {
        Self::task(structure.total_size(), move |mut io| async move {
            structure.c2pa_store_async(&mut io).await.map(Output::Bytes)
        })
    }

    /// Plan the output of `updates`; see [`Structure::write_plan_task_owned`].
    /// Result: [`take_structure`](Self::take_structure), the planned output.
    pub fn plan(structure: Arc<Structure>, updates: Arc<Updates>) -> Self {
        Self::new(Phase::Plan {
            task: structure.write_plan_task_owned(updates),
            execute: false,
        })
    }

    /// Write the asset with `updates` applied. Writes are the output in order
    /// from offset 0, tagged as a [`Sink`](crate::Sink) sees them. Result:
    /// [`take_structure`](Self::take_structure), the output's structure.
    pub fn write(structure: Arc<Structure>, updates: Arc<Updates>) -> Self {
        Self::new(Phase::Plan {
            task: structure.write_plan_task_owned(updates),
            execute: true,
        })
    }

    /// Fill the C2PA store's placeholder in place with the whole `store`; see
    /// [`Structure::patch_c2pa_store`]. All reads come before the first write;
    /// writes are at absolute offsets of the same asset. A store that does not
    /// fit fails before any write. No result.
    pub fn patch_c2pa_store(structure: Arc<Structure>, store: Vec<u8>) -> Self {
        let target = Arc::clone(&structure);
        let mut op = Self::task(structure.total_size(), move |mut io| async move {
            let patch = structure.c2pa_store_patch_async(&mut io, &store).await?;
            Ok(Output::Patch(patch.into_owned()))
        });
        op.target = Some(target);
        op
    }

    /// End the operation with an I/O error of the caller's: a read or write it
    /// could not do. Every later [`step`](Self::step) and `take_*` returns that
    /// error as [`Error::Io`]. Fails if the operation has already finished or
    /// failed.
    pub fn fail(&mut self, error: std::io::Error) -> Result<()> {
        match self.phase {
            Phase::Done(_) => Err(Error::InvalidState("the operation has already finished")),
            Phase::Failed(_) => Err(Error::InvalidState("the operation has already failed")),
            _ => {
                self.phase = Phase::Failed(Some(HostError {
                    kind: error.kind(),
                    message: error.to_string(),
                }));
                self.pending = Pending::None;
                self.current = Current::None;
                Ok(())
            }
        }
    }

    fn failure(e: &Option<HostError>) -> Error {
        e.as_ref().map_or(
            Error::InvalidState("the operation has already failed"),
            HostError::error,
        )
    }

    fn fail_with(&mut self, e: Error) -> Error {
        self.phase = Phase::Failed(None);
        self.pending = Pending::None;
        self.current = Current::None;
        e
    }

    fn resume<T>(task: &mut Task<'static, T>, pending: &mut Pending) -> Result<Flow<T>> {
        Ok(match task.resume()? {
            Progress::Read(req) => {
                *pending = Pending::Task {
                    req: req.into_owned(),
                    lent: false,
                };
                Flow::Event(Event::Read)
            }
            Progress::Done(value) => Flow::Done(value),
            _ => Flow::Event(Event::Yield),
        })
    }

    /// Carry the operation on until it needs the caller; see [`Event`].
    pub fn step(&mut self) -> Result<Event> {
        if !matches!(self.pending, Pending::None) {
            return Err(Error::InvalidState(
                "complete the pending read before stepping",
            ));
        }
        if let Current::Execute(index) = self.current {
            if index + 1 < self.tags.len() {
                self.current = Current::Execute(index + 1);
                return Ok(Event::Write);
            }
        }
        self.current = Current::None;
        loop {
            let next = match &mut self.phase {
                Phase::Task(task) => match Self::resume(task, &mut self.pending) {
                    Ok(Flow::Event(event)) => return Ok(event),
                    Ok(Flow::Done(Output::Structure(s))) => {
                        Phase::Done(Some(Finished::Structure(s)))
                    }
                    Ok(Flow::Done(Output::Bytes(b))) => Phase::Done(Some(Finished::Bytes(b))),
                    Ok(Flow::Done(Output::Patch(patch))) => Phase::Patch {
                        patch,
                        next: 0,
                        done: 0,
                    },
                    Err(e) => return Err(self.fail_with(e)),
                },
                Phase::Plan { task, execute } => match Self::resume(task, &mut self.pending) {
                    Ok(Flow::Event(event)) => return Ok(event),
                    Ok(Flow::Done(plan)) if *execute => {
                        Phase::Execute(Box::new(plan.into_execution()))
                    }
                    Ok(Flow::Done(plan)) => {
                        Phase::Done(Some(Finished::Structure(plan.into_structure())))
                    }
                    Err(e) => return Err(self.fail_with(e)),
                },
                Phase::Execute(execution) => {
                    let mut tags = Vec::new();
                    let mut start = 0usize;
                    let mut sink = |c: Chunk<'_>| {
                        tags.push(Tag {
                            segment: Some(c.segment),
                            role: Some(c.role),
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
                        Err(e) => return Err(self.fail_with(e)),
                    };
                    drop(sink);
                    match action {
                        Some(Some((offset, len))) => {
                            self.pending = Pending::Execute { offset, len };
                            return Ok(Event::Read);
                        }
                        Some(None) if tags.is_empty() => continue,
                        Some(None) => {
                            self.tags = tags;
                            self.current = Current::Execute(0);
                            return Ok(Event::Write);
                        }
                        None => match std::mem::replace(&mut self.phase, Phase::Failed(None)) {
                            Phase::Execute(execution) => {
                                let output = (*execution).into_plan().into_structure();
                                Phase::Done(Some(Finished::Structure(output)))
                            }
                            _ => return Err(Error::InvalidState("execution lost")),
                        },
                    }
                }
                Phase::Patch { patch, next, done } => {
                    let Some(write) = patch.get(*next) else {
                        self.phase = Phase::Done(None);
                        return Ok(Event::Done);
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
                    }
                    return Ok(Event::Write);
                }
                Phase::Done(_) => return Ok(Event::Done),
                Phase::Failed(e) => return Err(Self::failure(e)),
            };
            self.phase = next;
        }
    }

    /// The read the operation is waiting for, if any.
    pub fn read_request(&self) -> Option<ReadInfo> {
        match &self.pending {
            Pending::Task { req, .. } => Some(ReadInfo {
                offset: req.offset(),
                min_len: req.min_len(),
                max_len: req.window_len(),
            }),
            Pending::Execute { offset, len } => Some(ReadInfo {
                offset: *offset,
                min_len: *len,
                max_len: *len,
            }),
            Pending::None => None,
        }
    }

    /// The pending read's buffer, `max_len` bytes, to fill in place before
    /// [`commit_read`](Self::commit_read). It is zeroed, so it holds no stale
    /// bytes. For callers that read straight into memory (C); others use
    /// [`supply_read`](Self::supply_read).
    pub fn read_buffer(&mut self) -> Result<&mut [u8]> {
        let none = || Error::InvalidState("no read is pending");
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
                Phase::Execute(execution) => execution.read_buffer().ok_or_else(none),
                _ => Err(none()),
            },
            Pending::None => Err(none()),
        }
    }

    /// Complete the pending read with the first `len` bytes of
    /// [`read_buffer`](Self::read_buffer).
    pub fn commit_read(&mut self, len: usize) -> Result<()> {
        self.complete(len, None)
    }

    /// Complete the pending read by copying `data`.
    pub fn supply_read(&mut self, data: &[u8]) -> Result<()> {
        self.complete(data.len(), Some(data))
    }

    fn complete(&mut self, len: usize, data: Option<&[u8]>) -> Result<()> {
        match &mut self.pending {
            Pending::Task { req, lent } => {
                if len > req.window_len() {
                    return Err(Error::InvalidState("more bytes than the read asked for"));
                }
                let buf = req.buffer();
                match data {
                    Some(data) => {
                        buf.clear();
                        buf.extend_from_slice(data);
                    }
                    None if *lent => buf.truncate(len),
                    None => {
                        return Err(Error::InvalidState(
                            "borrow the read buffer before committing",
                        ))
                    }
                }
            }
            Pending::Execute { len: wanted, .. } => {
                if len != *wanted {
                    let e = Error::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "read supplied fewer or more bytes than requested",
                    ));
                    return Err(self.fail_with(e));
                }
                if let Some(data) = data {
                    self.read_buffer()?.copy_from_slice(data);
                }
            }
            Pending::None => return Err(Error::InvalidState("no read is pending")),
        }
        self.pending = Pending::None;
        Ok(())
    }

    /// The current [`Event::Write`]'s bytes, until the next step.
    pub fn write_data(&self) -> Option<WriteChunk<'_>> {
        match (&self.current, &self.phase) {
            (Current::Execute(index), Phase::Execute(execution)) => {
                let tag = *self.tags.get(*index)?;
                let data = execution.write_data()?;
                Some(chunk(data.get(tag.start..tag.start + tag.len)?, tag))
            }
            (Current::PatchBytes { write, tag }, Phase::Patch { patch, .. }) => {
                match patch.get(*write)? {
                    PatchWrite::Bytes { data, .. } => Some(chunk(data, *tag)),
                    PatchWrite::Zeros { .. } => None,
                }
            }
            (Current::PatchZeros(tag), Phase::Patch { .. }) => Some(chunk(&ZEROS[..tag.len], *tag)),
            _ => None,
        }
    }

    fn result(&mut self) -> Result<&mut Option<Finished>> {
        match &mut self.phase {
            Phase::Done(result @ Some(_)) => Ok(result),
            Phase::Done(None) => Err(Error::InvalidState("the operation has no result to take")),
            Phase::Failed(e) => Err(Self::failure(e)),
            _ => Err(Error::InvalidState("the operation has not finished")),
        }
    }

    /// Take a finished parse, plan or write's structure, once.
    pub fn take_structure(&mut self) -> Result<Structure> {
        let result = self.result()?;
        match result.take() {
            Some(Finished::Structure(s)) => Ok(s),
            other => {
                *result = other;
                Err(Error::InvalidState("the operation's result is bytes"))
            }
        }
    }

    /// Take a finished read's bytes, once: `None` if the metadata is absent.
    pub fn take_bytes(&mut self) -> Result<Option<Vec<u8>>> {
        let result = self.result()?;
        match result.take() {
            Some(Finished::Bytes(b)) => Ok(b),
            other => {
                *result = other;
                Err(Error::InvalidState("the operation's result is a structure"))
            }
        }
    }
}

fn chunk(data: &[u8], tag: Tag) -> WriteChunk<'_> {
    WriteChunk {
        offset: tag.offset,
        segment: tag.segment,
        role: tag.role,
        data,
    }
}

/// The segment and role of `offset` in `structure`, if it is there.
fn locate(structure: Option<&Structure>, offset: u64) -> (Option<SegmentId>, Option<Role>) {
    let Some(s) = structure else {
        return (None, None);
    };
    let index = s
        .segments()
        .partition_point(|seg| seg.range().end() <= offset);
    let Some(seg) = s.segments().get(index) else {
        return (None, None);
    };
    let role = seg
        .regions()
        .find(|(_, r)| r.offset() <= offset && offset < r.end())
        .map(|(role, _)| role);
    (SegmentId::from_index(index).ok(), role)
}

#[cfg(all(test, feature = "jpeg"))]
mod tests {
    use super::*;

    #[test]
    fn a_host_failure_ends_the_operation_with_its_error() {
        let mut op = Operation::parse(HandlerRegistry::builtin(), 4, None);
        assert_eq!(op.step().unwrap(), Event::Read);
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "disk gone");
        op.fail(denied).unwrap();
        assert!(op.read_request().is_none());
        for _ in 0..2 {
            assert!(matches!(
                op.step(),
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::PermissionDenied
                    && e.to_string() == "disk gone"
            ));
        }
        assert!(matches!(op.take_structure(), Err(Error::Io(_))));
        assert!(matches!(
            op.fail(std::io::Error::other("again")),
            Err(Error::InvalidState(_))
        ));

        let jpeg = [0xff, 0xd8, 0xff, 0xd9];
        let mut done = Operation::parse(HandlerRegistry::builtin(), 4, None);
        while done.step().unwrap() == Event::Read {
            let req = done.read_request().unwrap();
            let at = req.offset as usize;
            done.supply_read(&jpeg[at..(at + req.max_len).min(4)])
                .unwrap();
        }
        assert!(matches!(
            done.fail(std::io::Error::other("late")),
            Err(Error::InvalidState(_))
        ));
        assert!(done.take_structure().is_ok());
    }
}
