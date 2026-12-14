//! The spool directory: its lock, its sessions, and moving them on.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use uptimefish_core::Timestamp;

use crate::durable::{self, Fs};
use crate::error::SpoolError;
use crate::limits::{DiskSpace, Limits};
use crate::reader::Session;
use crate::record::{FORMAT_VERSION, Header};
use crate::writer::{Start, Writer};

pub(crate) const LOCK: &str = "LOCK";
pub(crate) const SESSIONS: &str = "sessions";
pub(crate) const REPLAYED: &str = "replayed";
pub(crate) const DISCARDED: &str = "discarded";
pub(crate) const HEADER: &str = "header.json";
pub(crate) const TRANSITIONS: &str = "transitions.jsonl";
pub(crate) const SEALED: &str = "SEALED";

/// The file name of result segment `n`, from 1.
pub(crate) fn segment_name(n: u32) -> String {
    format!("results-{n:06}.jsonl")
}

/// The number of a result segment's file name.
pub(crate) fn segment_number(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("results-")?.strip_suffix(".jsonl")?;
    (digits.len() == 6 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
        .filter(|&n| n > 0)
}

/// A session's result segments, in order: (number, path, size).
pub(crate) fn segments(dir: &Path) -> Result<Vec<(u32, PathBuf, u64)>, SpoolError> {
    let mut found = Vec::new();
    let entries = fs::read_dir(dir).map_err(SpoolError::io("listing", dir))?;
    for entry in entries {
        let entry = entry.map_err(SpoolError::io("listing", dir))?;
        let Some(n) = entry.file_name().to_str().and_then(segment_number) else {
            continue;
        };
        let path = entry.path();
        let len = entry
            .metadata()
            .map_err(SpoolError::io("reading the size of", &path))?
            .len();
        found.push((n, path, len));
    }
    found.sort_unstable_by_key(|&(n, ..)| n);
    Ok(found)
}

/// Names a session: `<node>-<epoch or 0>-<started_at ms>`, such as
/// `b-42-1765500000000`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionId(String);

impl SessionId {
    /// `node` is 1 to 16 lowercase letters and digits.
    pub fn new(node: &str, epoch: Option<u64>, started_at: Timestamp) -> Result<Self, SpoolError> {
        if !valid_node(node) {
            return Err(SpoolError::InvalidNode(node.to_owned()));
        }
        let millis = started_at.as_unix_millis();
        if millis < 0 {
            return Err(SpoolError::InvalidSession(format!("{node}-?-{millis}")));
        }
        Ok(Self(format!("{node}-{}-{millis}", epoch.unwrap_or(0))))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// When the session started, from its name.
    pub fn started_at(&self) -> Timestamp {
        let millis = self.0.rsplit('-').next().and_then(|m| m.parse().ok());
        Timestamp::from_unix_millis(millis.unwrap_or(0))
    }
}

fn valid_node(node: &str) -> bool {
    (1..=16).contains(&node.len())
        && node
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

impl FromStr for SessionId {
    type Err = SpoolError;

    fn from_str(text: &str) -> Result<Self, SpoolError> {
        let invalid = || SpoolError::InvalidSession(text.to_owned());
        let mut parts = text.split('-');
        let (Some(node), Some(epoch), Some(start), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(invalid());
        };
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if !valid_node(node) || !digits(epoch) || !digits(start) {
            return Err(invalid());
        }
        epoch.parse::<u64>().map_err(|_| invalid())?;
        start.parse::<i64>().map_err(|_| invalid())?;
        Ok(Self(text.to_owned()))
    }
}

impl TryFrom<String> for SessionId {
    type Error = SpoolError;

    fn try_from(text: String) -> Result<Self, SpoolError> {
        text.parse()
    }
}

impl From<SessionId> for String {
    fn from(id: SessionId) -> Self {
        id.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where [`Spool::finish`] moves a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    /// Replayed successfully: to `replayed/`.
    Replayed,
    /// Discarded by an operator: to `discarded/`.
    Discarded,
}

/// Sessions in use in this process, and the spool's lock, which a writer
/// keeps until its thread ends.
pub(crate) struct Shared {
    root: PathBuf,
    _lock: File,
    active: Mutex<Active>,
    fs: Fs,
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shared")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

/// The sessions being written or moved in this process.
#[derive(Debug, Default)]
struct Active {
    sessions: HashSet<SessionId>,
    /// The session open for writing, if any: there is at most one, so the
    /// spool-wide result cap a writer counts against cannot be shared.
    writer: Option<SessionId>,
}

/// Marks a session as in use, and as the one open for writing if it is,
/// until dropped.
#[derive(Debug)]
pub(crate) struct SessionGuard {
    spool: Arc<Shared>,
    id: SessionId,
    writer: bool,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let mut active = self
            .spool
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        active.sessions.remove(&self.id);
        if self.writer {
            active.writer = None;
        }
    }
}

/// The spool directory, held for writing.
///
/// At most one session is open for writing at a time, as at most one
/// degraded-mode run writes at a time. That keeps the result cap, which
/// counts every pending session, exact: [`Spool::create`] and
/// [`Spool::reopen`] fail with [`SpoolError::WriterOpen`] until the open
/// writer has been closed, sealed, or dropped and its thread has ended.
///
/// ```text
/// <root>/
///   LOCK                       flock: one process per spool
///   sessions/<session>/
///     header.json              written once, before the session appears
///     transitions.jsonl        append-only, never rotated
///     results-000001.jsonl ... append-only, rotated
///     SEALED                   empty; written at a clean stop
///   replayed/<session>/        after a successful replay
///   discarded/<session>/       after a discard
/// ```
#[derive(Debug, Clone)]
pub struct Spool {
    shared: Arc<Shared>,
}

impl Spool {
    /// Opens the spool at `root`, creating it (mode 0750) if needed, and
    /// takes its `LOCK`. Fails with [`SpoolError::Locked`] while another
    /// process holds it. The lock lasts until this value, its clones and
    /// every writer it made are dropped.
    ///
    /// The root, `sessions/` and their entries are made durable before this
    /// returns: it syncs the root's parent, the root and `sessions/` on
    /// every open, not only the open that creates them, so a retry after a
    /// crash finishes what the crashed open or [`Spool::create`] left
    /// unsynced. The root's parent must already exist: this creates only
    /// the root and `sessions/`, so every entry it may create is in the
    /// chain it syncs.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, SpoolError> {
        Self::open_with(root.into(), Fs::default())
    }

    pub(crate) fn open_with(root: PathBuf, fs: Fs) -> Result<Self, SpoolError> {
        // Drops `.` components (`spool/.` is `spool`), as creating the root
        // one level at a time needs its last component to be its name. An
        // empty path is the working directory.
        let root: PathBuf = root.components().collect();
        let root = if root.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            root
        };
        let sessions = root.join(SESSIONS);
        let parent = root
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        // The root's parent must exist already. Creating missing ancestors
        // would leave entries a retry after a crash could not know to sync.
        if !fs::metadata(parent)
            .map_err(SpoolError::io("opening", parent))?
            .is_dir()
        {
            return Err(SpoolError::io("opening", parent)(io::Error::new(
                io::ErrorKind::NotADirectory,
                "the spool's parent is not a directory",
            )));
        }
        // Creates the root and `sessions/`, one level at a time, so a parent
        // removed since the check fails here rather than being recreated
        // unsynced. Made durable by the syncs below.
        for dir in [&root, &sessions] {
            durable::create_dir(dir).map_err(SpoolError::io("creating", dir))?;
        }
        for dir in [parent, &root, &sessions] {
            fs.sync_dir(dir).map_err(SpoolError::io("syncing", dir))?;
        }
        let lock_path = root.join(LOCK);
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(SpoolError::io("opening", &lock_path))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(SpoolError::Locked { path: lock_path });
            }
            Err(fs::TryLockError::Error(e)) => {
                return Err(SpoolError::io("locking", lock_path)(e));
            }
        }
        // A previous finish may have renamed a session but failed to
        // sync either directory. Repair that before enumerating pending
        // sessions, even when the move left no pending entries.
        for archive in [root.join(REPLAYED), root.join(DISCARDED)] {
            if archive
                .try_exists()
                .map_err(SpoolError::io("opening", &archive))?
            {
                fs.sync_dir(&archive)
                    .map_err(SpoolError::io("syncing", &archive))?;
                fs.sync_dir(&sessions)
                    .map_err(SpoolError::io("syncing", &sessions))?;
            }
        }
        Ok(Self {
            shared: Arc::new(Shared {
                root,
                _lock: lock,
                active: Mutex::new(Active::default()),
                fs,
            }),
        })
    }

    pub fn root(&self) -> &Path {
        &self.shared.root
    }

    /// A pending session's directory.
    pub fn session_dir(&self, id: &SessionId) -> PathBuf {
        self.shared.root.join(SESSIONS).join(id.as_str())
    }

    /// The sessions not yet replayed or discarded, oldest first.
    pub fn pending(&self) -> Result<Vec<SessionId>, SpoolError> {
        let dir = self.shared.root.join(SESSIONS);
        let mut ids = Vec::new();
        let entries = fs::read_dir(&dir).map_err(SpoolError::io("listing", &dir))?;
        for entry in entries {
            let entry = entry.map_err(SpoolError::io("listing", &dir))?;
            // Skips half-created sessions, whose names start with a dot.
            if let Some(Ok(id)) = entry.file_name().to_str().map(str::parse::<SessionId>) {
                ids.push(id);
            }
        }
        ids.sort_by(|a, b| (a.started_at(), a.as_str()).cmp(&(b.started_at(), b.as_str())));
        Ok(ids)
    }

    /// Opens a pending session for reading. Reading needs no lock, but
    /// [`Session::open`] on a path is the way to read without one.
    pub fn read(&self, id: &SessionId) -> Result<Session, SpoolError> {
        Session::open(&self.session_dir(id))
    }

    /// Starts a session: writes its header and an empty
    /// `transitions.jsonl`, both synced, and only then gives the session
    /// its name, so a session never exists without its header.
    pub fn create(
        &self,
        header: &Header,
        limits: Limits,
        disk: impl DiskSpace,
    ) -> Result<Writer, SpoolError> {
        if header.v != FORMAT_VERSION {
            return Err(SpoolError::UnsupportedVersion(header.v));
        }
        let id = &header.session;
        let fs = &self.shared.fs;
        let guard = self.claim(id, true)?;
        let sessions = self.shared.root.join(SESSIONS);
        let dir = self.session_dir(id);
        if fs::symlink_metadata(&dir).is_ok() {
            return Err(SpoolError::SessionExists(id.clone()));
        }
        let tmp = sessions.join(format!(".{id}.tmp"));
        if fs::symlink_metadata(&tmp).is_ok() {
            fs::remove_dir_all(&tmp).map_err(SpoolError::io("removing", &tmp))?;
        }
        // Made durable by the rename and the sync of `sessions/` below.
        durable::create_dir(&tmp).map_err(SpoolError::io("creating", &tmp))?;

        let json = serde_json::to_vec(header).map_err(|source| SpoolError::BadHeader {
            path: tmp.join(HEADER),
            source,
        })?;
        write_synced(fs, &tmp.join(HEADER), &json)?;
        write_synced(fs, &tmp.join(TRANSITIONS), b"")?;
        fs.sync_dir(&tmp).map_err(SpoolError::io("syncing", &tmp))?;
        fs::rename(&tmp, &dir).map_err(SpoolError::io("naming", &dir))?;
        fs.sync_dir(&sessions)
            .map_err(SpoolError::io("syncing", &sessions))?;

        let results_bytes = self.results_bytes()?;
        Writer::start(Start {
            fs: fs.clone(),
            dir,
            guard,
            limits,
            disk: Box::new(disk),
            results_bytes,
            result_file: None,
            result_error: None,
            next_seq: 1,
            segment: 0,
            segment_len: 0,
        })
    }

    /// Reopens an unsealed session after a crash or a restart, to append to
    /// it. A torn tail on `transitions.jsonl` or on the last result segment
    /// is cut off first; damage anywhere else fails with
    /// [`SpoolError::Read`]. Sequence numbers continue from the last record.
    ///
    /// Both files, the session's directory and `sessions/` are synced
    /// before the writer starts, so lines a crashed process wrote but never
    /// synced are not mistaken for durable ones, and a session a crashed
    /// [`Spool::create`] named but never synced into `sessions/` is not
    /// lost after the writer has acknowledged a record.
    pub fn reopen(
        &self,
        id: &SessionId,
        limits: Limits,
        disk: impl DiskSpace,
    ) -> Result<Writer, SpoolError> {
        self.resume(id, limits, disk, false)
    }

    /// As with [`Self::reopen`], but if only the result segments cannot
    /// be resumed, keep monitoring with the transition journal alone.
    /// The writer reports a result failure, counts dropped checks and
    /// refuses to seal until a later reopen can verify the segment.
    /// Header, transition and directory durability checks remain mandatory.
    pub fn reopen_for_monitoring(
        &self,
        id: &SessionId,
        limits: Limits,
        disk: impl DiskSpace,
    ) -> Result<Writer, SpoolError> {
        self.resume(id, limits, disk, true)
    }

    fn resume(
        &self,
        id: &SessionId,
        limits: Limits,
        disk: impl DiskSpace,
        monitoring: bool,
    ) -> Result<Writer, SpoolError> {
        let fs = &self.shared.fs;
        let guard = self.claim(id, true)?;
        let session = self.read(id)?;
        if session.is_sealed() {
            return Err(SpoolError::Sealed(id.clone()));
        }
        let dir = session.dir().to_owned();

        let path = dir.join(TRANSITIONS);
        let (last_seq, end) = crate::reader::scan_transitions(&path)?;
        repair(fs, &path, end)?;

        let resume_results = || -> Result<_, SpoolError> {
            let mut files = segments(&dir)?;
            let last = files.pop();
            // Rotation syncs each earlier segment. Never repair damage
            // there or certify it by sealing an otherwise healthy tail.
            for (_, path, _) in files {
                crate::reader::scan_results(&path, false)?;
            }
            let (segment, len, file) = match last {
                Some((n, path, _)) => {
                    let end = crate::reader::scan_results(&path, true)?;
                    repair(fs, &path, end)?;
                    let file = OpenOptions::new()
                        .append(true)
                        .open(&path)
                        .map_err(SpoolError::io("opening", &path))?;
                    (n, end, Some(file))
                }
                None => (0, 0, None),
            };
            Ok((segment, len, file, self.results_bytes()?, None))
        };
        let (segment, segment_len, result_file, results_bytes, result_error) =
            match resume_results() {
                Ok(state) => state,
                Err(e) if monitoring => (
                    0,
                    0,
                    None,
                    self.results_bytes().unwrap_or_default(),
                    Some(io::Error::other(e)),
                ),
                Err(e) => return Err(e),
            };
        fs.sync_dir(&dir).map_err(SpoolError::io("syncing", &dir))?;
        let sessions = self.shared.root.join(SESSIONS);
        fs.sync_dir(&sessions)
            .map_err(SpoolError::io("syncing", &sessions))?;
        Writer::start(Start {
            fs: fs.clone(),
            dir,
            guard,
            limits,
            disk: Box::new(disk),
            results_bytes,
            result_file,
            result_error,
            next_seq: last_seq + 1,
            segment,
            segment_len,
        })
    }

    /// Moves a pending session to `replayed/` or `discarded/`. Pruning
    /// those is left to the caller.
    pub fn finish(&self, id: &SessionId, finish: Finish) -> Result<(), SpoolError> {
        let fs = &self.shared.fs;
        let _guard = self.claim(id, false)?;
        let to_dir = self.shared.root.join(match finish {
            Finish::Replayed => REPLAYED,
            Finish::Discarded => DISCARDED,
        });
        durable::create_dir(&to_dir).map_err(SpoolError::io("creating", &to_dir))?;
        // Every time, not only when `to_dir` is new: an earlier `finish` may
        // have created it and crashed before this sync.
        fs.sync_dir(&self.shared.root)
            .map_err(SpoolError::io("syncing", &self.shared.root))?;
        let from = self.session_dir(id);
        let to = to_dir.join(id.as_str());
        if fs::symlink_metadata(&to).is_ok() {
            return Err(SpoolError::SessionExists(id.clone()));
        }
        fs::rename(&from, &to).map_err(SpoolError::io("moving", &from))?;
        fs.sync_dir(&to_dir)
            .map_err(SpoolError::io("syncing", &to_dir))?;
        let sessions = self.shared.root.join(SESSIONS);
        fs.sync_dir(&sessions)
            .map_err(SpoolError::io("syncing", &sessions))
    }

    /// Marks a session as in use in this process, and, for a `writer`, as
    /// the spool's one session open for writing.
    fn claim(&self, id: &SessionId, writer: bool) -> Result<SessionGuard, SpoolError> {
        let mut active = self
            .shared
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if active.sessions.contains(id) {
            return Err(SpoolError::SessionBusy(id.clone()));
        }
        if writer {
            if let Some(open) = &active.writer {
                return Err(SpoolError::WriterOpen(open.clone()));
            }
            active.writer = Some(id.clone());
        }
        active.sessions.insert(id.clone());
        Ok(SessionGuard {
            spool: Arc::clone(&self.shared),
            id: id.clone(),
            writer,
        })
    }

    /// The size of every result segment in the pending sessions.
    fn results_bytes(&self) -> Result<u64, SpoolError> {
        let mut total = 0u64;
        for id in self.pending()? {
            for (_, _, len) in segments(&self.session_dir(&id))? {
                total = total.saturating_add(len);
            }
        }
        Ok(total)
    }
}

fn write_synced(fs: &Fs, path: &Path, bytes: &[u8]) -> Result<(), SpoolError> {
    let mut file = File::create_new(path).map_err(SpoolError::io("creating", path))?;
    file.write_all(bytes)
        .and_then(|()| fs.sync_all(&file, path))
        .map_err(SpoolError::io("writing", path))
}

/// Cuts a file back to its last good line, if it has a torn tail, then
/// syncs it either way: its complete lines may have been written by a
/// process that crashed before syncing them.
fn repair(fs: &Fs, path: &Path, end: u64) -> Result<(), SpoolError> {
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(SpoolError::io("opening", path))?;
    let len = file
        .metadata()
        .map_err(SpoolError::io("reading the size of", path))?
        .len();
    if len != end {
        fs.set_len(&file, path, end)
            .map_err(SpoolError::io("cutting the torn tail of", path))?;
    }
    fs.sync_data(&file, path)
        .map_err(SpoolError::io("syncing", path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_names() {
        let id = SessionId::new(
            "b",
            Some(42),
            Timestamp::from_unix_millis(1_765_500_000_000),
        )
        .unwrap();
        assert_eq!(id.as_str(), "b-42-1765500000000");
        assert_eq!(id.started_at().as_unix_millis(), 1_765_500_000_000);
        assert_eq!(id.as_str().parse::<SessionId>().unwrap(), id);
        let none = SessionId::new("b", None, Timestamp::from_unix_millis(5)).unwrap();
        assert_eq!(none.as_str(), "b-0-5");

        for bad in [
            "",
            "B-1-2",
            "b-1",
            "b-1-2-3",
            "b--2",
            "b-x-2",
            ".b-1-2.tmp",
            "../x-1-2",
        ] {
            assert!(bad.parse::<SessionId>().is_err(), "{bad}");
        }
        assert!(SessionId::new("node-b", None, Timestamp::EPOCH).is_err());
        assert!(SessionId::new("", None, Timestamp::EPOCH).is_err());
        assert!(SessionId::new("b", None, Timestamp::from_unix_millis(-1)).is_err());
    }

    #[test]
    fn segment_names() {
        assert_eq!(segment_name(1), "results-000001.jsonl");
        assert_eq!(segment_number("results-000001.jsonl"), Some(1));
        assert_eq!(segment_number("results-000000.jsonl"), None);
        assert_eq!(segment_number("results-1.jsonl"), None);
        assert_eq!(segment_number("transitions.jsonl"), None);
    }
}
