//! Line framing: `<compact JSON>\t<sum>\n`.
//!
//! `sum` is the first 8 lowercase hex digits of the SHA-256 of the JSON
//! bytes. Compact JSON never holds a raw tab or newline (serde_json escapes
//! both inside strings), so the last tab on a line always starts the sum.

use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::error::ReadError;

/// Hex digits of the checksum.
const SUM_LEN: usize = 8;

/// One framed line, newline included.
pub(crate) fn encode<T: Serialize>(value: &T) -> serde_json::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(value)?;
    let sum = checksum(&line);
    line.reserve(SUM_LEN + 2);
    line.push(b'\t');
    line.extend_from_slice(&sum);
    line.push(b'\n');
    Ok(line)
}

/// The JSON of a line without its newline, or `None` when the framing or
/// the checksum is wrong.
pub(crate) fn decode(line: &[u8]) -> Option<&[u8]> {
    let tab = line.iter().rposition(|&b| b == b'\t')?;
    let (json, sum) = (&line[..tab], &line[tab + 1..]);
    (sum == checksum(json)).then_some(json)
}

fn checksum(json: &[u8]) -> [u8; SUM_LEN] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(json);
    let mut sum = [0; SUM_LEN];
    for (i, byte) in digest.iter().take(SUM_LEN / 2).enumerate() {
        sum[2 * i] = HEX[usize::from(byte >> 4)];
        sum[2 * i + 1] = HEX[usize::from(byte & 0xf)];
    }
    sum
}

/// A line whose framing and checksum are good.
#[derive(Debug)]
pub(crate) struct Frame {
    /// 1-based line number in its file.
    pub line: u64,
    /// Byte offset of the line's start.
    pub offset: u64,
    pub json: Vec<u8>,
}

/// Reads framed lines from one file.
///
/// A bad last line (no newline, or a wrong sum) is a torn tail from a crash:
/// it ends the file and is remembered in [`Frames::torn_tail`], unless the
/// file must not have one, in which case it is corruption. A bad line
/// anywhere else is corruption, reported and then read past.
pub(crate) struct Frames {
    path: PathBuf,
    reader: BufReader<File>,
    pos: u64,
    line: u64,
    buf: Vec<u8>,
    torn_tail: Option<u64>,
    tail_allowed: bool,
    done: bool,
}

impl Frames {
    pub fn open(path: &Path, tail_allowed: bool) -> io::Result<Self> {
        Ok(Self {
            path: path.to_owned(),
            reader: BufReader::new(File::open(path)?),
            pos: 0,
            line: 0,
            buf: Vec::new(),
            torn_tail: None,
            tail_allowed,
            done: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Where the torn tail starts, once the file has been read to its end.
    pub fn torn_tail(&self) -> Option<u64> {
        self.torn_tail
    }

    /// Bytes read so far: the end of the last line returned.
    pub fn position(&self) -> u64 {
        self.pos
    }

    fn io_error(&mut self, source: io::Error) -> ReadError {
        self.done = true;
        ReadError::Io {
            file: self.path.clone(),
            source,
        }
    }
}

impl Iterator for Frames {
    type Item = Result<Frame, ReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        self.buf.clear();
        let read = match self.reader.read_until(b'\n', &mut self.buf) {
            Ok(read) => read,
            Err(e) => return Some(Err(self.io_error(e))),
        };
        if read == 0 {
            self.done = true;
            return None;
        }
        let offset = self.pos;
        self.line += 1;
        let complete = self.buf.last() == Some(&b'\n');
        if complete && let Some(json) = decode(&self.buf[..self.buf.len() - 1]) {
            let frame = Frame {
                line: self.line,
                offset,
                json: json.to_vec(),
            };
            self.pos += read as u64;
            return Some(Ok(frame));
        }
        let last = match self.reader.fill_buf() {
            Ok(rest) => !complete || rest.is_empty(),
            Err(e) => return Some(Err(self.io_error(e))),
        };
        if last && self.tail_allowed {
            self.done = true;
            self.torn_tail = Some(offset);
            return None;
        }
        self.pos += read as u64;
        Some(Err(ReadError::Corrupt {
            file: self.path.clone(),
            line: self.line,
            offset,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_round_trips() {
        let line = encode(&serde_json::json!({"t":"gap","reason":"a\tb\nc"})).unwrap();
        assert_eq!(line.last(), Some(&b'\n'));
        assert_eq!(line.iter().filter(|&&b| b == b'\n').count(), 1);
        let json = decode(&line[..line.len() - 1]).unwrap();
        let value: serde_json::Value = serde_json::from_slice(json).unwrap();
        assert_eq!(value["reason"], "a\tb\nc");
    }

    #[test]
    fn the_sum_is_the_first_eight_hex_digits_of_sha256() {
        let line = encode(&serde_json::json!({})).unwrap();
        // SHA-256 of "{}" starts 44136fa3.
        assert_eq!(line, b"{}\t44136fa3\n");
    }

    #[test]
    fn a_wrong_sum_or_framing_is_refused() {
        assert!(decode(b"{}\t44136fa4").is_none());
        assert!(decode(b"{}\t44136FA3").is_none());
        assert!(decode(b"{}").is_none());
        assert!(decode(b"{}\t").is_none());
        assert!(decode(b"{\"a\":1}\t44136fa3").is_none());
    }
}
