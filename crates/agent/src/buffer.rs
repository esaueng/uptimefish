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

/// How long batches stay smaller after a 413. Then full-size batches are
/// tried again, in case the limit in the way was raised.
pub(crate) const SHRINK_FOR: Duration = Duration::from_secs(3600);

/// A batch ready to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Batch {
    pub id: String,
    /// The gzip-compressed JSON body.
    pub body: Arc<[u8]>,
    /// How many results it holds.
    pub len: usize,
    /// The results in it, to split it if the server finds it too large.
    results: Arc<[AgentResult]>,
}

impl Batch {
    /// A batch of `results` with a new id, or `None` if it would break one
    /// of the contract's size caps. The results are put in `started_at`
    /// order, so the halves of a split go out oldest first. The sort is
    /// stable, and each monitor's results already arrive in order.
    fn new(mut results: Vec<AgentResult>) -> Option<Self> {
        results.sort_by_key(|result| result.started_at);
        let batch = ResultBatch {
            batch_id: new_batch_id(),
            results,
        };
        let body = encode(&batch)?;
        Some(Self {
            id: batch.batch_id,
            body: body.into(),
            len: batch.results.len(),
            results: batch.results.into(),
        })
    }

    fn expired(&self, now: Timestamp) -> bool {
        self.results.iter().all(|result| expired(result, now))
    }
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
    /// Batches formed and not yet delivered, oldest first. The first is
    /// the one in flight; there is more than one only after a batch was
    /// split.
    ready: VecDeque<Batch>,
    /// Most results a new batch holds: the contract's limit, lowered after
    /// the server, or a proxy before it, answered 413.
    max_results: usize,
    /// When `max_results` was last lowered.
    shrunk_at: Option<Timestamp>,
    capacity: usize,
    drops: Drops,
}

/// What became of a batch the server answered 413.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TooLarge {
    /// It was split in two halves, each with a new id, which go next.
    Split { into: usize },
    /// It holds one result and cannot be split: it stays in flight.
    Single,
    /// It is no longer the batch in flight.
    Gone,
}

impl Buffer {
    /// A buffer of `capacity` results, at least two batches' worth.
    pub fn new(capacity: usize) -> Self {
        Self {
            pending: VecDeque::new(),
            ready: VecDeque::new(),
            max_results: MAX_BATCH_RESULTS,
            shrunk_at: None,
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
        // Formed batches are never cut, so an id keeps meaning the same
        // results; the oldest waiting result goes instead.
        while self.len() >= self.capacity && self.pending.pop_front().is_some() {
            self.drops.full += 1;
        }
        self.pending.push_back(result);
        self.pending.len() >= self.max_results
    }

    /// Results held, in flight or waiting.
    pub fn len(&self) -> usize {
        self.pending.len() + self.ready.iter().map(|batch| batch.len).sum::<usize>()
    }

    /// Whether a full batch is waiting behind the one in flight, or is
    /// ready to go.
    #[cfg(test)]
    pub fn has_full_batch(&self) -> bool {
        self.pending.len() >= self.max_results
    }

    pub fn drops(&self) -> Drops {
        self.drops
    }

    /// The batch to send: the one in flight, else a new one of the oldest
    /// waiting results, which becomes the one in flight. `None` when
    /// nothing is waiting. A formed batch whose results are all too old to
    /// send is dropped instead, so one the server keeps refusing cannot
    /// hold up the rest for longer than results are kept.
    pub fn next_batch(&mut self, now: Timestamp) -> Option<Batch> {
        while let Some(batch) = self.ready.front() {
            if !batch.expired(now) {
                return Some(batch.clone());
            }
            self.drops.expired += batch.len as u64;
            self.ready.pop_front();
        }
        if self
            .shrunk_at
            .is_some_and(|at| now.duration_since(at).is_some_and(|d| d >= SHRINK_FOR))
        {
            self.max_results = MAX_BATCH_RESULTS;
            self.shrunk_at = None;
        }
        let before = self.pending.len();
        self.pending.retain(|result| !expired(result, now));
        self.drops.expired += (before - self.pending.len()) as u64;

        let mut take = self.pending.len().min(self.max_results);
        while take > 0 {
            if let Some(batch) = Batch::new(self.pending.iter().take(take).cloned().collect()) {
                self.pending.drain(..take);
                self.ready.push_back(batch.clone());
                return Some(batch);
            }
            // Over a size cap: fewer results. A result is far smaller than
            // the caps, so this only ever halves a few times.
            take /= 2;
        }
        if !self.pending.is_empty() {
            // Even one result breaks the contract's own caps, which the
            // core's bounds rule out; the server could never take it.
            self.pending.pop_front();
            self.drops.refused += 1;
        }
        None
    }

    /// The server answered 200 for batch `id`: its results are delivered.
    pub fn delivered(&mut self, id: &str) {
        if self.ready.front().is_some_and(|batch| batch.id == id) {
            self.ready.pop_front();
        }
    }

    /// The server refused batch `id` in a way no retry can change: its
    /// results are dropped.
    pub fn refused(&mut self, id: &str) {
        if self.ready.front().is_some_and(|batch| batch.id == id)
            && let Some(batch) = self.ready.pop_front()
        {
            self.drops.refused += batch.len as u64;
        }
    }

    /// The server, or a proxy before it, answered 413 for batch `id`. It
    /// was not taken, so it is split in two halves with new ids, sent in
    /// its place, and batches formed in the next [`SHRINK_FOR`] are no
    /// larger. A single result cannot be split and stays in flight: it is
    /// never dropped for this, only once it is too old.
    pub fn too_large(&mut self, id: &str, now: Timestamp) -> TooLarge {
        let Some(batch) = self.ready.front().filter(|batch| batch.id == id) else {
            return TooLarge::Gone;
        };
        if batch.len <= 1 {
            return TooLarge::Single;
        }
        let half = batch.len.div_ceil(2);
        let (first, second) = batch.results.split_at(half);
        let (Some(first), Some(second)) = (Batch::new(first.to_vec()), Batch::new(second.to_vec()))
        else {
            // Smaller than a batch that encoded, so this cannot happen.
            return TooLarge::Single;
        };
        self.ready.pop_front();
        self.ready.push_front(second);
        self.ready.push_front(first);
        self.max_results = self.max_results.min(half);
        self.shrunk_at = Some(now);
        TooLarge::Split { into: half }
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
    fn a_batch_too_large_is_split_and_nothing_is_lost() {
        let mut buffer = Buffer::new(CAPACITY);
        for i in 0..7 {
            buffer.push(result(i, NOW), ts(NOW));
        }
        let whole = buffer.next_batch(ts(NOW)).unwrap();
        assert_eq!(whole.len, 7);
        assert_eq!(buffer.too_large("another id", ts(NOW)), TooLarge::Gone);
        assert_eq!(
            buffer.too_large(&whole.id, ts(NOW)),
            TooLarge::Split { into: 4 }
        );
        assert_eq!(buffer.len(), 7, "nothing dropped");

        // The halves go next, each with a new id it keeps until delivered.
        let first = buffer.next_batch(ts(NOW)).unwrap();
        assert_ne!(first.id, whole.id);
        assert_eq!(buffer.next_batch(ts(NOW)), Some(first.clone()));
        let monitors = |batch: &Batch| -> Vec<u64> {
            decode(batch).results.iter().map(|r| r.monitor.0).collect()
        };
        assert_eq!(monitors(&first), [0, 1, 2, 3]);
        assert_eq!(decode(&first).batch_id, first.id);
        buffer.delivered(&first.id);
        let second = buffer.next_batch(ts(NOW)).unwrap();
        assert_eq!(monitors(&second), [4, 5, 6]);
        assert_ne!(second.id, whole.id);

        // Results arriving meanwhile wait behind the halves, and later
        // batches are no larger than a half.
        for i in 10..20 {
            buffer.push(result(i, NOW), ts(NOW));
        }
        assert_eq!(buffer.next_batch(ts(NOW)), Some(second.clone()));
        buffer.delivered(&second.id);
        let next = buffer.next_batch(ts(NOW)).unwrap();
        assert_eq!(monitors(&next), [10, 11, 12, 13]);
        buffer.delivered(&next.id);
        assert_eq!(buffer.drops(), Drops::default());

        // An hour on, full-size batches are tried again.
        let later = NOW + SHRINK_FOR.as_millis() as i64;
        for i in 100..120 {
            buffer.push(result(i, later), ts(later));
        }
        let full = buffer.next_batch(ts(later)).unwrap();
        assert_eq!(full.len, 20);
        assert_eq!(buffer.drops().expired, 6, "the six left aged out");
    }

    /// The server keeps a result older than one it already applied as
    /// history only, so the agent sends batches in order, one at a time:
    /// a split batch's older half goes first, and nothing newer goes until
    /// both halves are delivered.
    #[test]
    fn the_halves_of_a_split_go_oldest_first_and_nothing_overtakes_them() {
        let mut buffer = Buffer::new(CAPACITY);
        // Checks finish out of order across monitors.
        for (monitor, started) in [(1, 40), (2, 10), (3, 30), (4, 20), (5, 50), (6, 0)] {
            buffer.push(result(monitor, NOW + started), ts(NOW));
        }
        let whole = buffer.next_batch(ts(NOW)).unwrap();
        let starts = |batch: &Batch| -> Vec<i64> {
            decode(batch)
                .results
                .iter()
                .map(|r| r.started_at.as_unix_millis() - NOW)
                .collect()
        };
        assert_eq!(starts(&whole), [0, 10, 20, 30, 40, 50]);
        assert!(matches!(
            buffer.too_large(&whole.id, ts(NOW)),
            TooLarge::Split { .. }
        ));
        buffer.push(result(7, NOW - 5), ts(NOW));
        let older = buffer.next_batch(ts(NOW)).unwrap();
        assert_eq!(starts(&older), [0, 10, 20]);
        // Until the older half is delivered, it is all that is sent.
        assert_eq!(buffer.next_batch(ts(NOW)), Some(older.clone()));
        buffer.delivered(&older.id);
        let newer = buffer.next_batch(ts(NOW)).unwrap();
        assert_eq!(starts(&newer), [30, 40, 50]);
        assert_eq!(buffer.next_batch(ts(NOW)), Some(newer.clone()));
        buffer.delivered(&newer.id);
        // Only then the result that arrived meanwhile.
        assert_eq!(starts(&buffer.next_batch(ts(NOW)).unwrap()), [-5]);
    }

    #[test]
    fn a_single_result_too_large_stays_until_it_expires() {
        let keep = KEEP_FOR.as_millis() as i64;
        let mut buffer = Buffer::new(CAPACITY);
        buffer.push(result(1, NOW), ts(NOW));
        let mut batch = buffer.next_batch(ts(NOW)).unwrap();
        while let TooLarge::Split { .. } = buffer.too_large(&batch.id, ts(NOW)) {
            batch = buffer.next_batch(ts(NOW)).unwrap();
        }
        assert_eq!(buffer.too_large(&batch.id, ts(NOW)), TooLarge::Single);
        buffer.push(result(2, NOW), ts(NOW));
        // Kept, under the same id, as long as results are kept at all.
        assert_eq!(buffer.next_batch(ts(NOW + keep)), Some(batch.clone()));
        assert_eq!(buffer.len(), 2);
        assert_eq!(buffer.drops(), Drops::default());
        // Then it ages out like any result, and the rest move on.
        let later = buffer.next_batch(ts(NOW + keep + 1));
        assert_eq!(buffer.drops().expired, 2, "both were too old by then");
        assert_eq!(later, None);
        buffer.push(result(3, NOW + keep + 1), ts(NOW + keep + 1));
        let next = buffer.next_batch(ts(NOW + keep + 1)).unwrap();
        assert_ne!(next.id, batch.id);
        assert_eq!(decode(&next).results, vec![result(3, NOW + keep + 1)]);
    }

    #[test]
    fn batch_ids_are_unique_and_valid() {
        let ids: std::collections::HashSet<String> = (0..1000).map(|_| new_batch_id()).collect();
        assert_eq!(ids.len(), 1000);
        assert!(ids.iter().all(|id| valid_batch_id(id) && id.len() == 32));
    }
}
