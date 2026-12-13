//! The writer: one thread that owns a session's files.
//!
//! [`Writer::append`] hands a record to the thread and returns a [`Pending`]
//! acknowledgement. A synced record (see [`Body::is_synced`]) is written,
//! `transitions.jsonl` is flushed and `sync_data` returns, and only then is
//! it acknowledged, together with every record written before it. Other
//! records are acknowledged at the next sync, which comes at least every
//! [`Limits::sync_interval`]. Records the thread receives together share
//! one sync.
//!
//! Results go through a buffer and are synced every
//! [`Limits::sync_interval`] or [`Limits::result_sync_bytes`]. A segment is
//! synced before the next one is created, and the directory is synced after
//! each file is created.

use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
#[cfg(test)]
use std::sync::{Mutex, PoisonError};
use std::task::{Context, Poll};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;
use uptimefish_core::{CheckResult, Timestamp};

use crate::error::{AppendError, DropReason, SpoolError};
use crate::frame;
use crate::limits::{DiskSpace, Limits};
use crate::record::{Body, Record, ResultLineRef};
use crate::session::{SEALED, SessionGuard, TRANSITIONS, segment_name, sync_dir};

/// Commands handled per batch before the thread syncs and acknowledges.
const BATCH: usize = 1024;
/// How long dropped results are counted before a `results_dropped` record
/// is written for them, unless a flush or the end comes first.
const DROP_REPORT_INTERVAL: Duration = Duration::from_secs(60);

/// What [`Spool`](crate::Spool) hands the writer to start it.
pub(crate) struct Start {
    pub dir: PathBuf,
    pub guard: SessionGuard,
    pub limits: Limits,
    pub disk: Box<dyn DiskSpace>,
    /// Result bytes already in the spool's pending sessions.
    pub results_bytes: u64,
    pub next_seq: u64,
    /// The last result segment, or 0 for none.
    pub segment: u32,
    pub segment_len: u64,
}

type Ack<T> = oneshot::Sender<Result<T, AppendError>>;

enum Command {
    Append {
        at: Timestamp,
        body: Body,
        ack: Ack<u64>,
    },
    Result(Vec<u8>),
    Dropped(Timestamp),
    Flush(Ack<()>),
    Close {
        seal: bool,
        ack: Ack<()>,
    },
}

/// Free space as last checked.
const SPACE_OK: u8 = 0;
const SPACE_LOW: u8 = 1;
const SPACE_UNKNOWN: u8 = 2;

/// Counters the caller reads and the thread updates.
#[derive(Default)]
struct Shared {
    transitions_bytes: AtomicU64,
    results_bytes: AtomicU64,
    results_dropped: AtomicU64,
    records_dropped: AtomicU64,
    space: AtomicU8,
    transitions_failed: AtomicBool,
    results_failed: AtomicBool,
    #[cfg(test)]
    events: Mutex<Vec<Event>>,
}

/// What the thread did, in order, for the tests.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Event {
    Write(u64),
    SyncTransitions,
    Ack(u64),
    SyncResults,
    Rotate(u32),
}

impl Shared {
    #[cfg(test)]
    fn event(&self, event: Event) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }

    #[cfg(not(test))]
    fn event(&self, _: Event) {}
}

/// The counters of a [`Writer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// The size of `transitions.jsonl`, counting records not yet synced.
    pub transitions_bytes: u64,
    /// `transitions.jsonl` has reached [`Limits::transitions_warn_bytes`].
    pub transitions_warning: bool,
    /// `transitions.jsonl` has reached [`Limits::transitions_max_bytes`], so
    /// `state` and `delivery` records are dropped.
    pub transitions_full: bool,
    /// Result bytes in the spool's pending sessions, counting this one's
    /// results not yet synced.
    pub results_bytes: u64,
    /// Results not journaled.
    pub results_dropped: u64,
    /// `state` and `delivery` records dropped because the journal was full.
    pub records_dropped: u64,
    /// Writing `transitions.jsonl` failed, so no more records are written.
    pub failed: bool,
}

/// Writes one session. Made by [`Spool::create`](crate::Spool::create) or
/// [`Spool::reopen`](crate::Spool::reopen).
///
/// Dropping it stops the thread after it has synced what it holds, but does
/// not wait for that; [`Writer::close`] does. Neither seals the session;
/// [`Writer::seal`] does, at a clean stop.
pub struct Writer {
    tx: mpsc::Sender<Command>,
    shared: Arc<Shared>,
    limits: Limits,
    dir: PathBuf,
}

impl Writer {
    pub(crate) fn start(start: Start) -> Result<Self, SpoolError> {
        let Start {
            dir,
            guard,
            limits,
            disk,
            results_bytes,
            next_seq,
            segment,
            segment_len,
        } = start;
        let path = dir.join(TRANSITIONS);
        let transitions = OpenOptions::new()
            .append(true)
            .open(&path)
            .map_err(SpoolError::io("opening", &path))?;
        let transitions_len = transitions
            .metadata()
            .map_err(SpoolError::io("reading the size of", &path))?
            .len();
        let results = if segment > 0 {
            let path = dir.join(segment_name(segment));
            let file = OpenOptions::new()
                .append(true)
                .open(&path)
                .map_err(SpoolError::io("opening", &path))?;
            Some(BufWriter::new(file))
        } else {
            None
        };

        let shared = Arc::new(Shared::default());
        shared
            .transitions_bytes
            .store(transitions_len, Ordering::Relaxed);
        shared.results_bytes.store(results_bytes, Ordering::Relaxed);

        let mut worker = Worker {
            dir: dir.clone(),
            limits: limits.clone(),
            shared: Arc::clone(&shared),
            disk,
            transitions: BufWriter::new(transitions),
            transitions_error: None,
            transitions_dirty: false,
            must_sync: false,
            next_seq,
            waiting: Vec::new(),
            results,
            segment,
            segment_len,
            results_unsynced: 0,
            drops: None,
            last_tick: Instant::now(),
            guard: Some(guard),
        };
        // Judge the first results by the space there is now.
        worker.check_space();

        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("uptimefish-spool".into())
            .spawn(move || worker.run(&rx))
            .map_err(SpoolError::io("starting the writer for", &dir))?;
        Ok(Self {
            tx,
            shared,
            limits,
            dir,
        })
    }

    /// The session's directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Appends a transition record. The writer gives it the next sequence
    /// number, which the acknowledgement returns. A synced record is
    /// acknowledged only once it is on disk; await or
    /// [`wait`](Pending::wait) for it before acting on the record, such as
    /// dispatching an alert. Others may be dropped unawaited.
    pub fn append(&self, at: Timestamp, body: Body) -> Pending<u64> {
        let (ack, rx) = oneshot::channel();
        // A send fails only when the thread has gone, and then the dropped
        // `ack` resolves the receiver as closed.
        let _ = self.tx.send(Command::Append { at, body, ack });
        Pending(rx)
    }

    /// Journals a check result, or drops it and says why. A dropped result
    /// is counted and reported in a `results_dropped` record. Results are
    /// synced in batches, so a crash can lose the last second of them.
    pub fn append_result(&self, result: &CheckResult) -> Result<(), DropReason> {
        let refused = if self.shared.results_failed.load(Ordering::Relaxed) {
            Some(DropReason::WriterFailed)
        } else {
            match self.shared.space.load(Ordering::Relaxed) {
                SPACE_LOW => Some(DropReason::FreeSpace),
                SPACE_UNKNOWN => Some(DropReason::FreeSpaceUnknown),
                _ => None,
            }
        };
        if let Some(reason) = refused {
            return Err(self.drop_result(result, reason));
        }
        let Ok(line) = frame::encode(&ResultLineRef::Result(result)) else {
            return Err(self.drop_result(result, DropReason::WriterFailed));
        };
        let len = line.len() as u64;
        let max = self.limits.max_result_bytes;
        let reserved =
            self.shared
                .results_bytes
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |bytes| {
                    bytes.checked_add(len).filter(|&total| total <= max)
                });
        if reserved.is_err() {
            return Err(self.drop_result(result, DropReason::ResultCap));
        }
        if self.tx.send(Command::Result(line)).is_err() {
            return Err(self.drop_result(result, DropReason::WriterFailed));
        }
        Ok(())
    }

    fn drop_result(&self, result: &CheckResult, reason: DropReason) -> DropReason {
        self.shared.results_dropped.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(Command::Dropped(result.started_at));
        reason
    }

    /// Syncs everything written so far, writes a `results_dropped` record
    /// for results dropped and not yet reported, and checks the free space
    /// again. Resolves once done.
    pub fn flush(&self) -> Pending<()> {
        let (ack, rx) = oneshot::channel();
        let _ = self.tx.send(Command::Flush(ack));
        Pending(rx)
    }

    /// Syncs everything, stops the thread and releases the session, without
    /// sealing it. Resolves once the thread has stopped.
    pub fn close(self) -> Pending<()> {
        self.stop(false)
    }

    /// Syncs everything, writes `SEALED` and syncs the directory, then
    /// stops the thread and releases the session. Resolves once the thread
    /// has stopped. A session whose transition journal failed is not
    /// sealed; this then resolves to the error.
    pub fn seal(self) -> Pending<()> {
        self.stop(true)
    }

    fn stop(self, seal: bool) -> Pending<()> {
        let (ack, rx) = oneshot::channel();
        let _ = self.tx.send(Command::Close { seal, ack });
        Pending(rx)
    }

    pub fn stats(&self) -> Stats {
        let transitions_bytes = self.shared.transitions_bytes.load(Ordering::Relaxed);
        Stats {
            transitions_bytes,
            transitions_warning: transitions_bytes >= self.limits.transitions_warn_bytes,
            transitions_full: transitions_bytes >= self.limits.transitions_max_bytes,
            results_bytes: self.shared.results_bytes.load(Ordering::Relaxed),
            results_dropped: self.shared.results_dropped.load(Ordering::Relaxed),
            records_dropped: self.shared.records_dropped.load(Ordering::Relaxed),
            failed: self.shared.transitions_failed.load(Ordering::Relaxed),
        }
    }

    #[cfg(test)]
    pub(crate) fn events(&self) -> Vec<Event> {
        self.shared
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl std::fmt::Debug for Writer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Writer")
            .field("dir", &self.dir)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

/// An acknowledgement from the writer thread. Await it in async code, or
/// call [`Pending::wait`] from a thread that is not running an async
/// runtime.
#[derive(Debug)]
#[must_use = "a record is durable only once its acknowledgement resolves"]
pub struct Pending<T>(oneshot::Receiver<Result<T, AppendError>>);

impl<T> Pending<T> {
    /// Blocks until the writer answers. Panics if called from within an
    /// async runtime; await the `Pending` there instead.
    pub fn wait(self) -> Result<T, AppendError> {
        self.0.blocking_recv().unwrap_or(Err(AppendError::Closed))
    }
}

impl<T> Future for Pending<T> {
    type Output = Result<T, AppendError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|answer| answer.unwrap_or(Err(AppendError::Closed)))
    }
}

/// Results dropped and not yet reported.
struct DropWindow {
    from: Timestamp,
    to: Timestamp,
    count: u64,
    opened: Instant,
}

/// The thread's side.
struct Worker {
    dir: PathBuf,
    limits: Limits,
    shared: Arc<Shared>,
    disk: Box<dyn DiskSpace>,
    transitions: BufWriter<File>,
    transitions_error: Option<Arc<io::Error>>,
    /// Written to `transitions` since the last sync.
    transitions_dirty: bool,
    /// A synced record is waiting for its sync.
    must_sync: bool,
    next_seq: u64,
    /// Records written and not yet synced, with their acknowledgements.
    waiting: Vec<(u64, Ack<u64>)>,
    results: Option<BufWriter<File>>,
    segment: u32,
    segment_len: u64,
    results_unsynced: u64,
    drops: Option<DropWindow>,
    last_tick: Instant,
    /// Released when the thread is done with the session.
    guard: Option<SessionGuard>,
}

impl Worker {
    fn run(mut self, rx: &mpsc::Receiver<Command>) {
        loop {
            let wait = self
                .limits
                .sync_interval
                .saturating_sub(self.last_tick.elapsed());
            let first = match rx.recv_timeout(wait) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => {
                    // The writer was dropped: keep what was written.
                    self.tick(true);
                    return;
                }
            };
            let mut flushes = Vec::new();
            let mut close = None;
            let mut next = first;
            let mut handled = 0;
            while let Some(command) = next.take() {
                match command {
                    Command::Append { at, body, ack } => self.append(at, body, ack),
                    Command::Result(line) => self.write_result(&line),
                    Command::Dropped(at) => self.count_drop(at),
                    Command::Flush(ack) => flushes.push(ack),
                    Command::Close { seal, ack } => {
                        close = Some((seal, ack));
                        break;
                    }
                }
                handled += 1;
                if handled < BATCH {
                    next = rx.try_recv().ok();
                }
            }

            let forced = close.is_some() || !flushes.is_empty();
            if forced || self.last_tick.elapsed() >= self.limits.sync_interval {
                self.tick(forced);
            } else if self.must_sync {
                self.sync_transitions();
            }
            for ack in flushes {
                let _ = ack.send(self.status());
            }
            if let Some((seal, ack)) = close {
                let answer = if seal { self.seal() } else { self.status() };
                // Release the session before answering, so it can be
                // reopened as soon as the answer arrives.
                drop(self.guard.take());
                let _ = ack.send(answer);
                return;
            }
        }
    }

    fn status(&self) -> Result<(), AppendError> {
        match &self.transitions_error {
            Some(e) => Err(AppendError::Failed(Arc::clone(e))),
            None => Ok(()),
        }
    }

    fn append(&mut self, at: Timestamp, body: Body, ack: Ack<u64>) {
        if body.is_droppable()
            && self.shared.transitions_bytes.load(Ordering::Relaxed)
                >= self.limits.transitions_max_bytes
        {
            self.shared.records_dropped.fetch_add(1, Ordering::Relaxed);
            let _ = ack.send(Err(AppendError::TransitionsFull));
            return;
        }
        let synced = body.is_synced();
        match self.write_record(at, body) {
            Ok(seq) => {
                self.must_sync |= synced;
                self.waiting.push((seq, ack));
            }
            Err(e) => {
                let _ = ack.send(Err(e));
            }
        }
    }

    /// Writes one record to the buffer; it is synced later.
    fn write_record(&mut self, at: Timestamp, body: Body) -> Result<u64, AppendError> {
        self.status()?;
        let seq = self.next_seq;
        let line = frame::encode(&Record { seq, at, body })
            .map_err(|e| AppendError::Failed(Arc::new(io::Error::other(e))))?;
        if let Err(e) = self.transitions.write_all(&line) {
            return Err(self.fail_transitions(e));
        }
        self.next_seq += 1;
        self.transitions_dirty = true;
        self.shared
            .transitions_bytes
            .fetch_add(line.len() as u64, Ordering::Relaxed);
        self.shared.event(Event::Write(seq));
        Ok(seq)
    }

    /// Flushes and syncs `transitions.jsonl`, then acknowledges every
    /// record written before the sync.
    fn sync_transitions(&mut self) {
        self.must_sync = false;
        if !self.transitions_dirty {
            return;
        }
        self.transitions_dirty = false;
        let synced = self
            .transitions
            .flush()
            .and_then(|()| self.transitions.get_ref().sync_data());
        if let Err(e) = synced {
            let error = self.fail_transitions(e);
            for (_, ack) in self.waiting.drain(..) {
                let _ = ack.send(Err(error.clone()));
            }
            return;
        }
        self.shared.event(Event::SyncTransitions);
        for (seq, ack) in self.waiting.drain(..) {
            self.shared.event(Event::Ack(seq));
            let _ = ack.send(Ok(seq));
        }
    }

    fn fail_transitions(&mut self, e: io::Error) -> AppendError {
        let e = Arc::new(e);
        self.transitions_error = Some(Arc::clone(&e));
        self.shared
            .transitions_failed
            .store(true, Ordering::Relaxed);
        AppendError::Failed(e)
    }

    fn write_result(&mut self, line: &[u8]) {
        if self.shared.results_failed.load(Ordering::Relaxed) {
            return;
        }
        let len = line.len() as u64;
        let rotate = self.results.is_none()
            || (self.segment_len > 0
                && self.segment_len.saturating_add(len) > self.limits.segment_bytes);
        let written = if rotate { self.rotate() } else { Ok(()) }.and_then(|()| {
            self.results
                .as_mut()
                .map_or(Ok(()), |results| results.write_all(line))
        });
        if written.is_err() {
            self.fail_results();
            return;
        }
        self.segment_len += len;
        self.results_unsynced += len;
        if self.results_unsynced >= self.limits.result_sync_bytes {
            self.sync_results();
            self.check_space();
        }
    }

    /// Syncs and closes the current segment, then starts the next one.
    fn rotate(&mut self) -> io::Result<()> {
        if self.results.is_some() {
            self.sync_results();
            if self.shared.results_failed.load(Ordering::Relaxed) {
                return Err(io::Error::other("the result segment failed"));
            }
        }
        self.results = None;
        let next = self.segment + 1;
        let file = File::create_new(self.dir.join(segment_name(next)))?;
        sync_dir(&self.dir)?;
        self.segment = next;
        self.segment_len = 0;
        self.results = Some(BufWriter::new(file));
        self.shared.event(Event::Rotate(next));
        Ok(())
    }

    fn sync_results(&mut self) {
        if self.results_unsynced == 0 {
            return;
        }
        let Some(results) = &mut self.results else {
            return;
        };
        self.results_unsynced = 0;
        match results.flush().and_then(|()| results.get_ref().sync_data()) {
            Ok(()) => self.shared.event(Event::SyncResults),
            Err(_) => self.fail_results(),
        }
    }

    fn fail_results(&mut self) {
        self.shared.results_failed.store(true, Ordering::Relaxed);
        self.results = None;
    }

    fn count_drop(&mut self, at: Timestamp) {
        match &mut self.drops {
            Some(window) => {
                window.from = window.from.min(at);
                window.to = window.to.max(at);
                window.count += 1;
            }
            None => {
                self.drops = Some(DropWindow {
                    from: at,
                    to: at,
                    count: 1,
                    opened: Instant::now(),
                });
            }
        }
    }

    /// The periodic work: report dropped results when due, sync both files,
    /// and check the free space.
    fn tick(&mut self, force: bool) {
        let due = self
            .drops
            .as_ref()
            .is_some_and(|window| force || window.opened.elapsed() >= DROP_REPORT_INTERVAL);
        if due && let Some(window) = self.drops.take() {
            let body = Body::ResultsDropped {
                from: window.from,
                to: window.to,
                count: window.count,
            };
            // Best effort: a failed journal has no room for it either.
            let _ = self.write_record(window.to, body);
        }
        self.sync_transitions();
        self.sync_results();
        self.check_space();
        self.last_tick = Instant::now();
    }

    fn check_space(&mut self) {
        let space = match self.disk.space(&self.dir) {
            Ok(space) if self.limits.below_floor(space) => SPACE_LOW,
            Ok(_) => SPACE_OK,
            Err(_) => SPACE_UNKNOWN,
        };
        self.shared.space.store(space, Ordering::Relaxed);
    }

    fn seal(&mut self) -> Result<(), AppendError> {
        self.status()?;
        let path = self.dir.join(SEALED);
        File::create(&path)
            .and_then(|file| file.sync_all())
            .and_then(|()| sync_dir(&self.dir))
            .map_err(|e| AppendError::Failed(Arc::new(e)))
    }
}
