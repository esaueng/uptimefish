//! Results waiting to be pushed.
//!
//! The buffer holds results in memory, bounded twice: by count, dropping
//! the oldest when full, and by age, dropping what the server would refuse
//! as too old anyway. Together they keep about an hour of results while
//! the server cannot be reached. Every drop is counted.
//!
//! Results leave in batches. A batch, once formed, is the buffer's
//! in-flight batch until the server answers 200 for it: every retry sends
//! the same id and the same bytes, so the server's replay guard can
//! recognise it, and its results stay counted against the bound until
//! then.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::GzEncoder;
use uptimefish_core::Timestamp;
use uptimefish_core::agent::{
    AgentResult, MAX_BATCH_BODY_BYTES, MAX_BATCH_JSON_BYTES, MAX_BATCH_RESULTS, MAX_RESULT_AGE,
    ResultBatch, valid_batch_id,
};

/// Most results held, in flight or waiting. An hour of checks every 20 s
/// for 500 monitors fits; a result takes well under 100 bytes here, so a
/// full buffer is a few MiB.
pub const CAPACITY: usize = 100_000;

/// Results older than this are dropped before they are sent: the server
/// refuses anything that started over [`MAX_RESULT_AGE`] before it arrives,
/// and this leaves five minutes for the push itself.
pub(crate) const KEEP_FOR: Duration = MAX_RESULT_AGE.saturating_sub(Duration::from_secs(300));

/// A batch ready to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Batch {
    pub id: String,
    /// The gzip-compressed JSON body.
    pub body: Arc<[u8]>,
    /// How many results it holds.
    pub len: usize,
}

/// Results dropped so far, by cause.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Drops {
    /// The buffer was full.
    pub full: u64,
    /// Too old to send.
    pub expired: u64,
    /// In a batch the server refused for good, such as a 422.
    pub refused: u64,
}

impl Drops {
    pub fn total(&self) -> u64 {
        self.full + self.expired + self.refused
    }
}

#[derive(Debug)]
pub(crate) struct Buffer {
    pending: VecDeque<AgentResult>,
    inflight: Option<Batch>,
    capacity: usize,
    drops: Drops,
}

impl Buffer {
    /// A buffer of `capacity` results, at least two batches' worth.
    pub fn new(capacity: usize) -> Self {
        Self {
            pending: VecDeque::new(),
            inflight: None,
            capacity: capacity.max(2 * MAX_BATCH_RESULTS),
            drops: Drops::default(),
        }
    }

    /// Adds a result, dropping the oldest waiting one if the buffer is
    /// full. Returns whether a full batch is now waiting.
    pub fn push(&mut self, result: AgentResult, now: Timestamp) -> bool {
        while self
            .pending
            .front()
            .is_some_and(|oldest| expired(oldest, now))
        {
            self.pending.pop_front();
            self.drops.expired += 1;
        }
        // The in-flight batch is never cut, so its id keeps meaning the
        // same results; the oldest waiting result goes instead.
        while self.len() >= self.capacity && self.pending.pop_front().is_some() {
            self.drops.full += 1;
        }
        self.pending.push_back(result);
        self.pending.len() >= MAX_BATCH_RESULTS
    }

    /// Results held, in flight or waiting.
    pub fn len(&self) -> usize {
        self.pending.len() + self.inflight.as_ref().map_or(0, |batch| batch.len)
    }

    /// Whether a full batch is waiting behind the one in flight, or is
    /// ready to go.
    #[cfg(test)]
    pub fn has_full_batch(&self) -> bool {
        self.pending.len() >= MAX_BATCH_RESULTS
    }

    pub fn drops(&self) -> Drops {
        self.drops
    }

    /// The batch to send: the one in flight, else a new one of the oldest
    /// waiting results, which becomes the one in flight. `None` when
    /// nothing is waiting.
    pub fn next_batch(&mut self, now: Timestamp) -> Option<Batch> {
        if let Some(batch) = &self.inflight {
            return Some(batch.clone());
        }
        let before = self.pending.len();
        self.pending.retain(|result| !expired(result, now));
        self.drops.expired += (before - self.pending.len()) as u64;

        let mut take = self.pending.len().min(MAX_BATCH_RESULTS);
        while take > 0 {
            let batch = ResultBatch {
                batch_id: new_batch_id(),
                results: self.pending.iter().take(take).cloned().collect(),
            };
            if let Some(body) = encode(&batch) {
                self.pending.drain(..take);
                let batch = Batch {
                    id: batch.batch_id,
                    body: body.into(),
                    len: take,
                };
                self.inflight = Some(batch.clone());
                return Some(batch);
            }
            // Over a size cap: fewer results. A result is far smaller than
            // the caps, so this only ever halves a few times.
            take /= 2;
        }
        if before > 0 && !self.pending.is_empty() {
            // Even one result does not fit, which the core's bounds rule
            // out; drop it rather than retry it forever.
            self.pending.pop_front();
            self.drops.refused += 1;
        }
        None
    }

    /// The server answered 200 for batch `id`: its results are delivered.
    pub fn delivered(&mut self, id: &str) {
        if self.inflight.as_ref().is_some_and(|batch| batch.id == id) {
            self.inflight = None;
        }
    }

    /// The server refused batch `id` in a way no retry can change: its
    /// results are dropped.
    pub fn refused(&mut self, id: &str) {
        if let Some(batch) = self.inflight.take_if(|batch| batch.id == id) {
            self.drops.refused += batch.len as u64;
        }
    }
}

fn expired(result: &AgentResult, now: Timestamp) -> bool {
    now.duration_since(result.started_at)
        .is_some_and(|age| age > KEEP_FOR)
}

/// The batch as gzip-compressed JSON, or `None` if it would break one of
/// the contract's size caps.
fn encode(batch: &ResultBatch) -> Option<Vec<u8>> {
    let json = serde_json::to_vec(batch).ok()?;
    if json.len() > MAX_BATCH_JSON_BYTES {
        return None;
    }
    let mut gzip = GzEncoder::new(Vec::with_capacity(json.len() / 4), Compression::default());
    gzip.write_all(&json).ok()?;
    let body = gzip.finish().ok()?;
    (body.len() <= MAX_BATCH_BODY_BYTES).then_some(body)
}

/// A new batch id: 128 random bits in hex. Without randomness, the time,
/// the process and a counter, which are still unique to this agent.
pub(crate) fn new_batch_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 16];
    let id = if getrandom::fill(&mut bytes).is_ok() {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    } else {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        format!(
            "{nanos:x}-{:x}-{:x}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        )
    };
    debug_assert!(valid_batch_id(&id));
    id
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use flate2::read::GzDecoder;
    use uptimefish_core::{Failure, MonitorId, Outcome};

    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    fn ts(ms: i64) -> Timestamp {
        Timestamp::from_unix_millis(ms)
    }

    fn result(monitor: u64, started_at: i64) -> AgentResult {
        AgentResult {
            monitor: MonitorId(monitor),
            started_at: ts(started_at),
            elapsed: Duration::from_millis(12),
            outcome: Outcome::Down {
                failure: Failure::Connect,
            },
            tls_days_remaining: None,
        }
    }

    fn decode(batch: &Batch) -> ResultBatch {
        let mut json = Vec::new();
        GzDecoder::new(&batch.body[..])
            .read_to_end(&mut json)
            .unwrap();
        serde_json::from_slice(&json).unwrap()
    }

    #[test]
    fn a_batch_stays_in_flight_until_delivered() {
        let mut buffer = Buffer::new(CAPACITY);
        assert_eq!(buffer.next_batch(ts(NOW)), None);
        buffer.push(result(1, NOW), ts(NOW));
        buffer.push(result(2, NOW), ts(NOW));
        let first = buffer.next_batch(ts(NOW)).unwrap();
        assert_eq!(first.len, 2);
        let sent = decode(&first);
        assert_eq!(sent.batch_id, first.id);
        assert_eq!(sent.results, vec![result(1, NOW), result(2, NOW)]);
        assert!(valid_batch_id(&first.id));

        // A result arriving meanwhile waits behind the batch in flight,
        // which is sent again unchanged until it is delivered.
        buffer.push(result(3, NOW), ts(NOW));
        assert_eq!(buffer.len(), 3);
        assert_eq!(buffer.next_batch(ts(NOW)), Some(first.clone()));
        buffer.delivered("some other id");
        assert_eq!(buffer.next_batch(ts(NOW)), Some(first.clone()));
        buffer.delivered(&first.id);
        assert_eq!(buffer.len(), 1);

        let second = buffer.next_batch(ts(NOW)).unwrap();
        assert_ne!(second.id, first.id);
        assert_eq!(decode(&second).results, vec![result(3, NOW)]);
        buffer.delivered(&second.id);
        assert_eq!(buffer.len(), 0);
        assert_eq!(buffer.next_batch(ts(NOW)), None);
        assert_eq!(buffer.drops(), Drops::default());
    }

    #[test]
    fn batches_hold_at_most_the_contract_limit() {
        let mut buffer = Buffer::new(CAPACITY);
        let mut full = false;
        for i in 0..2500 {
            full = buffer.push(result(i, NOW), ts(NOW));
        }
        assert!(full);
        let first = buffer.next_batch(ts(NOW)).unwrap();
        assert_eq!(first.len, MAX_BATCH_RESULTS);
        assert!(first.body.len() <= MAX_BATCH_BODY_BYTES);
        let results = decode(&first).results;
        assert_eq!(results.first(), Some(&result(0, NOW)), "oldest first");
        assert!(buffer.has_full_batch(), "1500 still wait");
        buffer.delivered(&first.id);
        assert_eq!(buffer.next_batch(ts(NOW)).unwrap().len, 1000);
        let second = buffer.next_batch(ts(NOW)).unwrap();
        buffer.delivered(&second.id);
        assert!(!buffer.has_full_batch());
        assert_eq!(buffer.next_batch(ts(NOW)).unwrap().len, 500);
    }

    #[test]
    fn a_full_buffer_drops_the_oldest_waiting_results() {
        let capacity = 2 * MAX_BATCH_RESULTS;
        let mut buffer = Buffer::new(capacity);
        for i in 0..capacity as u64 {
            buffer.push(result(i, NOW), ts(NOW));
        }
        let inflight = buffer.next_batch(ts(NOW)).unwrap();
        for i in 0..10 {
            buffer.push(result(100_000 + i, NOW), ts(NOW));
        }
        assert_eq!(buffer.len(), capacity, "bounded");
        assert_eq!(buffer.drops().full, 10);
        // The batch in flight is untouched; the oldest waiting ones went.
        assert_eq!(buffer.next_batch(ts(NOW)), Some(inflight.clone()));
        buffer.delivered(&inflight.id);
        let next = decode(&buffer.next_batch(ts(NOW)).unwrap()).results;
        assert_eq!(next.first().unwrap().monitor, MonitorId(1010));
        assert_eq!(next.last().unwrap().monitor, MonitorId(100_009));

        // The capacity never drops below two batches.
        assert_eq!(Buffer::new(10).capacity, 2 * MAX_BATCH_RESULTS);
    }

    #[test]
    fn results_too_old_to_send_are_dropped() {
        let keep = KEEP_FOR.as_millis() as i64;
        let mut buffer = Buffer::new(CAPACITY);
        buffer.push(result(1, NOW - keep - 1), ts(NOW));
        assert_eq!(buffer.drops().expired, 0, "the newest is always kept");
        buffer.push(result(2, NOW - keep), ts(NOW));
        assert_eq!(buffer.drops().expired, 1, "the expired front went");
        buffer.push(result(3, NOW), ts(NOW));
        buffer.push(result(4, NOW - keep - 5), ts(NOW));
        // Out of order: dropped when the batch is formed.
        let batch = buffer.next_batch(ts(NOW)).unwrap();
        let monitors: Vec<u64> = decode(&batch).results.iter().map(|r| r.monitor.0).collect();
        assert_eq!(monitors, [2, 3]);
        assert_eq!(buffer.drops().expired, 2);
        assert_eq!(buffer.drops().total(), 2);
    }

    #[test]
    fn a_refused_batch_is_dropped_and_counted() {
        let mut buffer = Buffer::new(CAPACITY);
        buffer.push(result(1, NOW), ts(NOW));
        buffer.push(result(2, NOW), ts(NOW));
        let batch = buffer.next_batch(ts(NOW)).unwrap();
        buffer.refused("another");
        assert_eq!(buffer.len(), 2);
        buffer.refused(&batch.id);
        assert_eq!(buffer.len(), 0);
        assert_eq!(buffer.drops().refused, 2);
    }

    #[test]
    fn batch_ids_are_unique_and_valid() {
        let ids: std::collections::HashSet<String> = (0..1000).map(|_| new_batch_id()).collect();
        assert_eq!(ids.len(), 1000);
        assert!(ids.iter().all(|id| valid_batch_id(id) && id.len() == 32));
    }
}
