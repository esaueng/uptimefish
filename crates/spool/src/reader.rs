//! Reading a session back: its header, its transition records and its
//! results, with every checksum checked.

use std::fs;
use std::path::{Path, PathBuf};
use std::vec;

use uptimefish_core::CheckResult;

use crate::error::{ReadError, SpoolError};
use crate::frame::{Frame, Frames};
use crate::record::{FORMAT_VERSION, Header, Record, ResultLine};
use crate::session::{HEADER, SEALED, SessionId, TRANSITIONS, segments};

/// A session on disk, for reading. Reading takes no lock, so a session can
/// be read while it is written; the line being written then reads as a
/// torn tail. A sealed session has no torn tail, since everything in it was
/// synced before `SEALED` was, so a bad last line there is corruption.
#[derive(Debug)]
pub struct Session {
    dir: PathBuf,
    header: Header,
    sealed: bool,
}

impl Session {
    /// Opens the session in `dir` and reads its header. The directory's name
    /// must be the header's session.
    pub fn open(dir: &Path) -> Result<Self, SpoolError> {
        let path = dir.join(HEADER);
        let bytes = fs::read(&path).map_err(SpoolError::io("reading", &path))?;
        let version: Version =
            serde_json::from_slice(&bytes).map_err(|source| SpoolError::BadHeader {
                path: path.clone(),
                source,
            })?;
        if version.v != FORMAT_VERSION {
            return Err(SpoolError::UnsupportedVersion(version.v));
        }
        let header: Header =
            serde_json::from_slice(&bytes).map_err(|source| SpoolError::BadHeader {
                path: path.clone(),
                source,
            })?;
        let name = dir.file_name().and_then(|name| name.to_str());
        if name != Some(header.session.as_str()) {
            return Err(SpoolError::HeaderMismatch {
                path,
                found: header.session,
            });
        }
        let sealed = fs::symlink_metadata(dir.join(SEALED)).is_ok();
        Ok(Self {
            dir: dir.to_owned(),
            header,
            sealed,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn id(&self) -> &SessionId {
        &self.header.session
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    /// Whether the session ended with a clean stop. A writer that could not
    /// cut a failed result segment back to a whole line leaves its session
    /// unsealed, for [`Spool::reopen`](crate::Spool::reopen) to repair.
    pub fn is_sealed(&self) -> bool {
        self.sealed
    }

    /// The records of `transitions.jsonl`, in file order.
    pub fn transitions(&self) -> Result<Transitions, SpoolError> {
        let path = self.dir.join(TRANSITIONS);
        let frames = Frames::open(&path, !self.sealed).map_err(SpoolError::io("opening", &path))?;
        Ok(Transitions { frames })
    }

    /// The results of every segment, in order.
    pub fn results(&self) -> Result<Results, SpoolError> {
        let segments: Vec<_> = segments(&self.dir)?
            .into_iter()
            .map(|(n, path, _)| (n, path))
            .collect();
        Ok(Results {
            segments: segments.into_iter(),
            current: None,
            torn_tail: None,
            sealed: self.sealed,
        })
    }
}

#[derive(serde::Deserialize)]
struct Version {
    v: u32,
}

/// The records of `transitions.jsonl`. Yields an error for each corrupt or
/// unknown line and reads on; see [`ReadError`]. In an unsealed session a
/// torn tail ends the records without an error, and
/// [`Transitions::torn_tail`] says where; in a sealed one it is
/// [`ReadError::Corrupt`].
pub struct Transitions {
    frames: Frames,
}

impl Transitions {
    /// The byte offset of the torn tail, once the iterator has ended.
    pub fn torn_tail(&self) -> Option<u64> {
        self.frames.torn_tail()
    }
}

impl Iterator for Transitions {
    type Item = Result<Record, ReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        let frame = self.frames.next()?;
        Some(frame.and_then(|frame| decode(self.frames.path(), &frame)))
    }
}

fn decode<T: serde::de::DeserializeOwned>(file: &Path, frame: &Frame) -> Result<T, ReadError> {
    serde_json::from_slice(&frame.json).map_err(|source| ReadError::Decode {
        file: file.to_owned(),
        line: frame.line,
        offset: frame.offset,
        source,
    })
}

/// A journaled result and where it is: the replay's idempotency key is
/// `<session>:results:<segment>:<offset>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultEntry {
    /// The segment's number, from 1.
    pub segment: u32,
    /// The line's byte offset in the segment.
    pub offset: u64,
    pub result: CheckResult,
    /// Exclude this observation from uptime. Absent on older lines.
    pub maintenance: bool,
}

/// The results of every segment, in order. Only the last segment of an
/// unsealed session may have a torn tail; one in an earlier segment, or in
/// a sealed session, is corruption, since a segment is synced before the
/// next is started and every segment before `SEALED` is written. Errors are
/// as for [`Transitions`].
pub struct Results {
    segments: vec::IntoIter<(u32, PathBuf)>,
    current: Option<(u32, Frames)>,
    torn_tail: Option<(u32, u64)>,
    sealed: bool,
}

impl Results {
    /// The segment and byte offset of the torn tail, once the iterator has
    /// ended.
    pub fn torn_tail(&self) -> Option<(u32, u64)> {
        self.torn_tail
    }
}

impl Iterator for Results {
    type Item = Result<ResultEntry, ReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((segment, frames)) = &mut self.current {
                let segment = *segment;
                match frames.next() {
                    Some(frame) => {
                        return Some(frame.and_then(|frame| {
                            let ResultLine::Result {
                                result,
                                maintenance,
                            } = decode(frames.path(), &frame)?;
                            Ok(ResultEntry {
                                segment,
                                offset: frame.offset,
                                result,
                                maintenance,
                            })
                        }));
                    }
                    None => {
                        if let Some(offset) = frames.torn_tail() {
                            self.torn_tail = Some((segment, offset));
                        }
                        self.current = None;
                    }
                }
            }
            let (segment, path) = self.segments.next()?;
            let tail_allowed = self.segments.len() == 0 && !self.sealed;
            match Frames::open(&path, tail_allowed) {
                Ok(frames) => self.current = Some((segment, frames)),
                Err(source) => {
                    self.segments = Vec::new().into_iter();
                    return Some(Err(ReadError::Io { file: path, source }));
                }
            }
        }
    }
}

/// For reopening: the last record's sequence number (0 for none) and where
/// the good lines end. Damage other than a torn tail is refused.
pub(crate) fn scan_transitions(path: &Path) -> Result<(u64, u64), SpoolError> {
    let mut frames = Frames::open(path, true).map_err(SpoolError::io("opening", path))?;
    let mut last_seq = 0;
    for frame in frames.by_ref() {
        let record: Record = decode(path, &frame?)?;
        last_seq = record.seq;
    }
    Ok((last_seq, frames.position()))
}

/// Only the last segment may end with an incomplete line.
pub(crate) fn scan_results(path: &Path, last: bool) -> Result<u64, SpoolError> {
    let mut frames = Frames::open(path, last).map_err(SpoolError::io("opening", path))?;
    for frame in frames.by_ref() {
        let ResultLine::Result { .. } = decode(path, &frame?)?;
    }
    Ok(frames.position())
}
