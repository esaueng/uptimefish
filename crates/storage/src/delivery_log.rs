//! Logging a delivery so that a lost reply does not count it twice.
//!
//! A write can reach the database and commit, and then its reply can be
//! lost, for example when the Postgres connection drops. The caller sees an
//! error, but the entry is stored. A sender that keeps a sent email it could
//! not log counted for its month (so a failed log does not hand the email
//! back) would then count it twice: once in the log, once as unlogged.
//!
//! [`record_delivery_with_retries`] retries a failed write with the same
//! [`DeliveryKey`](crate::DeliveryKey). Logging is idempotent on the key, so
//! the retry either stores the entry or finds it already stored, and either
//! way succeeds. Only when every try fails does the caller see an error. No
//! I/O happens here beyond the calls the caller passes in.

use std::future::Future;
use std::time::Duration;

use crate::channel::NewDelivery;
use crate::error::{Result, StorageError};

/// The waits before each retry of a failed delivery log write: three tries
/// over about half a second, plus the time the tries take.
pub const DELIVERY_LOG_RETRIES: [Duration; 2] =
    [Duration::from_millis(100), Duration::from_millis(400)];

/// Logs `delivery` with `record`, which writes it once (usually
/// [`Storage::record_delivery`](crate::Storage::record_delivery)). A
/// backend error is retried with the same key after each of
/// [`DELIVERY_LOG_RETRIES`]; once a try succeeds, the entry is stored
/// exactly once, even if an earlier try's reply was lost. A delivery
/// without a key is written once and never retried, since a retry could
/// store it twice. `NotFound`, `Conflict` and `Invalid` are not retried:
/// the database refused the write, so nothing was stored.
///
/// When every try fails, the last error is returned, and the entry may or
/// may not be stored. A storage outage that lasts longer than the retries is
/// an accepted limit: a sender then counts the email as unlogged for its
/// month, which errs toward counting it, by at most one email per such
/// failure, until the month ends.
pub async fn record_delivery_with_retries<T, F, Fut>(
    delivery: &NewDelivery,
    mut record: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut result = record().await;
    if delivery.key.is_none() {
        return result;
    }
    for wait in DELIVERY_LOG_RETRIES {
        if !matches!(result, Err(StorageError::Backend(_))) {
            break;
        }
        tokio::time::sleep(wait).await;
        result = record().await;
    }
    result
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use uptimefish_core::Timestamp;

    use super::*;
    use crate::{AccountId, DeliveryKey, EMAIL_KIND};

    fn delivery(key: Option<DeliveryKey>) -> NewDelivery {
        NewDelivery {
            account: AccountId(1),
            channel: None,
            incident: None,
            channel_kind: EMAIL_KIND.into(),
            event: "down".into(),
            at: Timestamp::from_unix_millis(0),
            ok: true,
            error_code: None,
            key,
            outbox: None,
            lease_epoch: None,
            subscriber: None,
        }
    }

    fn lost() -> StorageError {
        StorageError::Backend("connection reset".into())
    }

    /// Runs `record_delivery_with_retries` against a log that answers with
    /// `replies` in turn, and returns its result and the tries made.
    async fn run(key: Option<DeliveryKey>, replies: Vec<Result<()>>) -> (Result<()>, usize) {
        let replies = Mutex::new(replies.into_iter());
        let tries = Mutex::new(0);
        let result = record_delivery_with_retries(&delivery(key), || async {
            *tries.lock().unwrap() += 1;
            replies.lock().unwrap().next().unwrap_or(Ok(()))
        })
        .await;
        let tries = *tries.lock().unwrap();
        (result, tries)
    }

    const KEY: Option<DeliveryKey> = Some(DeliveryKey::from_bytes([7; 16]));

    #[tokio::test(start_paused = true)]
    async fn a_lost_reply_is_retried_until_one_arrives() {
        let (result, tries) = run(KEY, vec![Err(lost()), Err(lost()), Ok(())]).await;
        assert!(result.is_ok());
        assert_eq!(tries, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn retries_are_bounded() {
        let (result, tries) = run(KEY, vec![Err(lost()), Err(lost()), Err(lost())]).await;
        assert!(matches!(result, Err(StorageError::Backend(_))));
        assert_eq!(tries, 1 + DELIVERY_LOG_RETRIES.len());
    }

    #[tokio::test(start_paused = true)]
    async fn a_delivery_without_a_key_is_written_once() {
        let (result, tries) = run(None, vec![Err(lost())]).await;
        assert!(result.is_err());
        assert_eq!(tries, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_write_is_not_retried() {
        let (result, tries) = run(KEY, vec![Err(StorageError::NotFound)]).await;
        assert!(matches!(result, Err(StorageError::NotFound)));
        assert_eq!(tries, 1);
    }
}
