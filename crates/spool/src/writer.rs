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
//! each file is created. The thread checks the free space again before each
//! batch of results it writes, and drops them while it is under the floor,
//! so results queued before the space ran low do not eat the room left for
//! transition records.
//!
//! If a result segment cannot be created, written or synced, the thread
//! stops journaling results but goes on writing transition records. It
//! cuts the segment back to the end of its last synced line and syncs it,
//! so no torn or unsynced line is left behind, then counts the results it
//! cut or never wrote, and every one refused since, in `results_dropped`
//! records with reason `io`. It writes a `gap` record, and from then on
//! resolves every flush, close and seal to [`AppendError::Results`]. If
//! the segment cannot be cut back either, it says so in a second `gap`
//! record and does not seal the session, so a reader treats the segment's
//! tail as a crash's and [`Spool::reopen`](crate::Spool::reopen) repairs it.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, OnceLock};
#[cfg(test)]
use std::sync::{Mutex, PoisonError};
use std::task::{Context, Poll};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;
use uptimefish_core::{CheckResult, MonitorId, Status, Timestamp};

use crate::durable::Fs;
use crate::error::{AppendError, DropReason, SpoolError};
use crate::frame;
use crate::limits::{DiskSpace, Limits};
use crate::record::{Body, Record, ResultLineRef};
use crate::session::{SEALED, SessionGuard, TRANSITIONS, segment_name};

/// Commands handled per batch before the thread syncs and acknowledges.
const BATCH: usize = 1024;
/// How long dropped results are counted before a `results_dropped` record
/// is written for them, unless a flush or the end comes first.
const DROP_REPORT_INTERVAL: Duration = Duration::from_secs(60);

/// What [`Spool`](crate::Spool) hands the writer to start it.
pub(crate) struct Start {
    pub fs: Fs,
    pub dir: PathBuf,
    pub guard: SessionGuard,
    pub limits: Limits,
    pub disk: Box<dyn DiskSpace>,
    /// Result bytes already in the spool's pending sessions. No other
    /// writer adds to them while this one is open.
    pub results_bytes: u64,
    pub result_file: Option<File>,
    pub result_error: Option<io::Error>,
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
    Result {
        at: Timestamp,
        line: Vec<u8>,
    },
    Dropped(Timestamp, DropReason),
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
    result_error: OnceLock<Arc<io::Error>>,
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
    /// Writing a result segment failed, so no more results are journaled.
    /// Transition records still are.
    pub results_failed: bool,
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
            fs,
            dir,
            guard,
            limits,
            disk,
            results_bytes,
            result_file,
            result_error,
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
        let results = result_file.map(|file| {
            BufWriter::new(Segment {
                fs: fs.clone(),
                file,
                path: dir.join(segment_name(segment)),
            })
        });

        let shared = Arc::new(Shared::default());
        shared
            .transitions_bytes
            .store(transitions_len, Ordering::Relaxed);
        shared.results_bytes.store(results_bytes, Ordering::Relaxed);

        let mut worker = Worker {
            fs,
            transitions_path: path,
            dir: dir.clone(),
            limits: limits.clone(),
            shared: Arc::clone(&shared),
            disk,
            transitions: BufWriter::new(transitions),
            transitions_error: None,
            transitions_dirty: false,
            reset_gaps: HashSet::new(),
            must_sync: false,
            next_seq,
            waiting: Vec::new(),
            results,
            segment,
            segment_len,
            // `reopen` synced the segment, and `create` has none.
            synced_len: segment_len,
            results_unsynced: 0,
            unsynced: None,
            results_error: None,
            results_torn: None,
            drops: Vec::new(),
            last_tick: Instant::now(),
            guard: Some(guard),
        };
        if let Some(error) = result_error {
            // No result handle was opened. Never cut back or certify the
            // unverified segment, even if a later transition sync succeeds.
            worker.fail_results(error, 0);
            worker.results_torn.clone_from(&worker.results_error);
        }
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
    ///
    /// `Ok` means the result was queued. The thread may still drop it, and
    /// count it, if the free space has run low by the time it would write
    /// it, or if writing its segment fails.
    pub fn append_result(&self, result: &CheckResult) -> Result<(), DropReason> {
        self.queue_result(result, false)
    }

    /// Journal a result excluded from uptime and latency rollups.
    pub fn append_maintenance_result(&self, result: &CheckResult) -> Result<(), DropReason> {
        self.queue_result(result, true)
    }

    fn queue_result(&self, result: &CheckResult, maintenance: bool) -> Result<(), DropReason> {
        let refused = if self.result_error().is_some() {
            Some(DropReason::Io)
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
        let Ok(line) = frame::encode(&ResultLineRef::Result {
            result,
            maintenance,
        }) else {
            return Err(self.drop_result(result, DropReason::Io));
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
        let at = result.started_at;
        if self.tx.send(Command::Result { at, line }).is_err() {
            self.shared.results_bytes.fetch_sub(len, Ordering::Relaxed);
            return Err(self.drop_result(result, DropReason::Closed));
        }
        Ok(())
    }

    fn drop_result(&self, result: &CheckResult, reason: DropReason) -> DropReason {
        self.shared.results_dropped.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(Command::Dropped(result.started_at, reason));
        reason
    }

    /// Syncs everything written so far, writes a `results_dropped` record
    /// for results dropped and not yet reported, and checks the free space
    /// again. Resolves once done: to [`AppendError::Failed`] if the
    /// transition journal has failed, else to [`AppendError::Results`] if a
    /// result segment has.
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
    /// sealed; this then resolves to the error. One whose result journal
    /// failed is sealed, as its transitions are whole, its segments end
    /// with whole synced lines and its lost results are counted, and this
    /// then resolves to [`AppendError::Results`]. If its last segment could
    /// not be cut back to a whole line after the failure, the session is
    /// not sealed either, and this resolves to [`AppendError::Results`]
    /// with the error that stopped the cut.
    pub fn seal(self) -> Pending<()> {
        self.stop(true)
    }

    fn stop(self, seal: bool) -> Pending<()> {
        let (ack, rx) = oneshot::channel();
        let _ = self.tx.send(Command::Close { seal, ack });
        Pending(rx)
    }

    /// The first failure that disabled result history on this writer.
    /// Unlike flush, this remains available if transitions also fail.
    pub fn result_error(&self) -> Option<&io::Error> {
        self.shared.result_error.get().map(Arc::as_ref)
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
            results_failed: self.result_error().is_some(),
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

/// Results, with the start times of the first and last.
#[derive(Debug, Clone, Copy)]
struct Span {
    from: Timestamp,
    to: Timestamp,
    count: u64,
}

impl Span {
    fn one(at: Timestamp) -> Self {
        Self {
            from: at,
            to: at,
            count: 1,
        }
    }

    fn merge(&mut self, other: Self) {
        self.from = self.from.min(other.from);
        self.to = self.to.max(other.to);
        self.count += other.count;
    }

    fn add(span: &mut Option<Self>, other: Self) {
        match span {
            Some(span) => span.merge(other),
            None => *span = Some(other),
        }
    }
}

/// Results dropped for one reason and not yet reported.
struct DropWindow {
    reason: DropReason,
    span: Span,
    opened: Instant,
}

/// A result segment. Its writes go through [`Fs`], so the tests can fail
/// one partway.
struct Segment {
    fs: Fs,
    file: File,
    path: PathBuf,
}

impl Write for Segment {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.fs.write(&self.file, &self.path, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The thread's side.
struct Worker {
    fs: Fs,
    dir: PathBuf,
    transitions_path: PathBuf,
    limits: Limits,
    shared: Arc<Shared>,
    disk: Box<dyn DiskSpace>,
    transitions: BufWriter<File>,
    transitions_error: Option<Arc<io::Error>>,
    /// Written to `transitions` since the last sync.
    transitions_dirty: bool,
    // At the cap no new streak can be stored by a state record. One
    // reset gap per monitor per writer invalidates any earlier streak.
    reset_gaps: HashSet<MonitorId>,
    /// A synced record is waiting for its sync.
    must_sync: bool,
    next_seq: u64,
    /// Records written and not yet synced, with their acknowledgements.
    waiting: Vec<(u64, Ack<u64>)>,
    results: Option<BufWriter<Segment>>,
    segment: u32,
    /// The segment's length, counting lines still in the buffer.
    segment_len: u64,
    /// The segment's length at its last sync: the end of its last line
    /// known to be on disk.
    synced_len: u64,
    results_unsynced: u64,
    /// The results written to the segment since its last sync.
    unsynced: Option<Span>,
    /// Why the result journal failed. Once set, no more results are
    /// written; transition records still are.
    results_error: Option<Arc<io::Error>>,
    /// Why the segment could not be cut back to a whole line after the
    /// result journal failed. Once set, the session is not sealed.
    results_torn: Option<Arc<io::Error>>,
    drops: Vec<DropWindow>,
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
            let mut space_checked = false;
            while let Some(command) = next.take() {
                match command {
                    Command::Append { at, body, ack } => self.append(at, body, ack),
                    Command::Result { at, line } => {
                        // Judge each batch by the space there is now, not
                        // by the space there was when it was queued.
                        if !space_checked && self.results_error.is_none() {
                            self.check_space();
                            space_checked = true;
                        }
                        self.write_result(at, &line);
                    }
                    Command::Dropped(at, reason) => self.count_drop(Span::one(at), reason),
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

    /// The transition journal's failure, if any.
    fn transitions_status(&self) -> Result<(), AppendError> {
        match &self.transitions_error {
            Some(e) => Err(AppendError::Failed(Arc::clone(e))),
            None => Ok(()),
        }
    }

    /// What a flush, close or seal answers: the transition journal's
    /// failure, else the result journal's.
    fn status(&self) -> Result<(), AppendError> {
        self.transitions_status()?;
        match &self.results_error {
            Some(e) => Err(AppendError::Results(Arc::clone(e))),
            None => Ok(()),
        }
    }

    fn append(&mut self, at: Timestamp, body: Body, ack: Ack<u64>) {
        if body.is_droppable()
            && self.shared.transitions_bytes.load(Ordering::Relaxed)
                >= self.limits.transitions_max_bytes
        {
            self.shared.records_dropped.fetch_add(1, Ordering::Relaxed);
            // The caller may discard the acknowledgement or time out.
            // Record a lost reset in queue order, before any later flush.
            if let Body::State { monitor, state } = body
                && state.consecutive_failures == 0
                && state.status != Status::Down
                && state.outage_since.is_none()
                && self.reset_gaps.insert(monitor)
            {
                let reason = format!("dropped failure reset for monitor {monitor}");
                if let Err(error) = self.write_record(at, Body::Gap { reason }) {
                    let _ = ack.send(Err(error));
                    return;
                }
                self.must_sync = true;
            }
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
        self.transitions_status()?;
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
        let synced = self.transitions.flush().and_then(|()| {
            self.fs
                .sync_data(self.transitions.get_ref(), &self.transitions_path)
        });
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

    fn write_result(&mut self, at: Timestamp, line: &[u8]) {
        let len = line.len() as u64;
        let refused = if self.results_error.is_some() {
            Some(DropReason::Io)
        } else {
            match self.shared.space.load(Ordering::Relaxed) {
                SPACE_LOW => Some(DropReason::FreeSpace),
                SPACE_UNKNOWN => Some(DropReason::FreeSpaceUnknown),
                _ => None,
            }
        };
        if let Some(reason) = refused {
            // None of it was written: give its bytes back to the cap.
            self.shared.results_bytes.fetch_sub(len, Ordering::Relaxed);
            self.shared.results_dropped.fetch_add(1, Ordering::Relaxed);
            self.count_drop(Span::one(at), reason);
            return;
        }
        let rotate = self.results.is_none()
            || (self.segment_len > 0
                && self.segment_len.saturating_add(len) > self.limits.segment_bytes);
        let written =
            if rotate { self.rotate() } else { Ok(()) }.and_then(|()| match &mut self.results {
                Some(results) => results.write_all(line),
                None => Err(io::Error::other("no result segment is open")),
            });
        Span::add(&mut self.unsynced, Span::one(at));
        if let Err(e) = written {
            self.fail_results(e, len);
            return;
        }
        self.segment_len += len;
        self.results_unsynced += len;
        if self.results_unsynced >= self.limits.result_sync_bytes {
            if let Err(e) = self.sync_results() {
                self.fail_results(e, 0);
                return;
            }
            self.check_space();
        }
    }

    /// Syncs and closes the current segment, then starts the next one.
    fn rotate(&mut self) -> io::Result<()> {
        self.sync_results()?;
        self.results = None;
        let next = self.segment + 1;
        let path = self.dir.join(segment_name(next));
        let file = self.fs.create_new(&path)?;
        self.fs.sync_dir(&self.dir)?;
        self.segment = next;
        self.segment_len = 0;
        self.synced_len = 0;
        self.results = Some(BufWriter::new(Segment {
            fs: self.fs.clone(),
            file,
            path,
        }));
        self.shared.event(Event::Rotate(next));
        Ok(())
    }

    fn sync_results(&mut self) -> io::Result<()> {
        if self.results_unsynced == 0 {
            return Ok(());
        }
        let Some(results) = &mut self.results else {
            return Ok(());
        };
        results.flush()?;
        let segment = results.get_ref();
        segment.fs.sync_data(&segment.file, &segment.path)?;
        self.synced_len = self.segment_len;
        self.results_unsynced = 0;
        self.unsynced = None;
        self.shared.event(Event::SyncResults);
        Ok(())
    }

    /// Stops journaling results after a segment could not be created,
    /// written or synced; `pending` is the length of a line that was being
    /// written and is not yet in `segment_len`. The segment's buffer is
    /// discarded, not flushed, and the segment is cut back to its last sync
    /// and synced, so the results written since, which are counted as
    /// dropped, are not on disk, and no torn line is either. Their bytes
    /// go back to the cap. The first failure also writes a `gap` record,
    /// if the transition journal still can, and so does a failed cut.
    fn fail_results(&mut self, e: io::Error, pending: u64) {
        let cut = self.cut_back();
        if cut.is_ok() {
            let lost = (self.segment_len - self.synced_len).saturating_add(pending);
            self.shared.results_bytes.fetch_sub(lost, Ordering::Relaxed);
            self.segment_len = self.synced_len;
        }
        self.results_unsynced = 0;
        if let Some(lost) = self.unsynced.take() {
            self.shared
                .results_dropped
                .fetch_add(lost.count, Ordering::Relaxed);
            self.count_drop(lost, DropReason::Io);
        }
        if self.results_error.is_none() {
            let reason = format!("the result journal could not be written: {e}");
            let error = Arc::new(e);
            let _ = self.shared.result_error.set(Arc::clone(&error));
            self.results_error = Some(error);
            let _ = self.write_record(wall_clock(), Body::Gap { reason });
        }
        if let Err(e) = cut {
            let reason = format!(
                "{} could not be cut back to its last synced line, so the session is not sealed: {e}",
                segment_name(self.segment)
            );
            self.results_torn = Some(Arc::new(e));
            let _ = self.write_record(wall_clock(), Body::Gap { reason });
        }
    }

    /// Discards the segment's buffer, cuts the segment back to its last
    /// sync and syncs it. Lines after the last sync may be on disk whole or
    /// torn, as a failed write or sync leaves them.
    fn cut_back(&mut self) -> io::Result<()> {
        let Some(results) = self.results.take() else {
            // Every segment closed so far was synced before it was.
            return Ok(());
        };
        let (segment, _) = results.into_parts();
        segment
            .fs
            .set_len(&segment.file, &segment.path, self.synced_len)?;
        segment.fs.sync_data(&segment.file, &segment.path)
    }

    fn count_drop(&mut self, span: Span, reason: DropReason) {
        match self.drops.iter_mut().find(|window| window.reason == reason) {
            Some(window) => window.span.merge(span),
            None => self.drops.push(DropWindow {
                reason,
                span,
                opened: Instant::now(),
            }),
        }
    }

    /// The periodic work: sync the results, report dropped results when
    /// due, sync the transitions, and check the free space.
    fn tick(&mut self, force: bool) {
        // Results first, so the results a failed sync loses are reported,
        // and synced, in this same tick.
        if let Err(e) = self.sync_results() {
            self.fail_results(e, 0);
        }
        let due = force
            || self
                .drops
                .iter()
                .any(|window| window.opened.elapsed() >= DROP_REPORT_INTERVAL);
        if due {
            for window in std::mem::take(&mut self.drops) {
                let body = Body::ResultsDropped {
                    from: window.span.from,
                    to: window.span.to,
                    count: window.span.count,
                    reason: window.reason,
                };
                // Best effort: a failed journal has no room for it either.
                let _ = self.write_record(window.span.to, body);
            }
        }
        self.sync_transitions();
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
        self.transitions_status()?;
        if let Some(e) = &self.results_torn {
            return Err(AppendError::Results(Arc::clone(e)));
        }
        let path = self.dir.join(SEALED);
        File::create(&path)
            .and_then(|file| self.fs.sync_all(&file, &path))
            .and_then(|()| self.fs.sync_dir(&self.dir))
            .map_err(|e| AppendError::Failed(Arc::new(e)))?;
        self.status()
    }
}

/// The time now, for a record about the writer itself.
fn wall_clock() -> Timestamp {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        });
    Timestamp::from_unix_millis(millis)
}
