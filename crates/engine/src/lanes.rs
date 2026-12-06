//! Background jobs that run one at a time per key, in the order queued.
//!
//! Alerts use one lane per monitor, so a monitor's alerts reach its channels
//! in order, and one lane per monitor and channel, so a channel never gets a
//! "recovered" before the "down" it is still retrying. Different keys run
//! concurrently, so a slow channel holds up only its own lane.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

pub(crate) type Job = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Lanes keyed by `K`. A lane's task exists only while it has jobs.
pub(crate) struct Lanes<K> {
    queues: Mutex<HashMap<K, mpsc::UnboundedSender<Job>>>,
}

impl<K: Eq + Hash + Copy + Send + 'static> Lanes<K> {
    pub fn new() -> Self {
        Self {
            queues: Mutex::new(HashMap::new()),
        }
    }

    fn queues(&self) -> MutexGuard<'_, HashMap<K, mpsc::UnboundedSender<Job>>> {
        self.queues.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues `job` on lane `key`, starting the lane's task on `tasks` if it
    /// has none. Jobs stop early once `abandon` is cancelled.
    pub fn push(
        self: &Arc<Self>,
        key: K,
        job: Job,
        tasks: &TaskTracker,
        abandon: &CancellationToken,
    ) {
        let mut queues = self.queues();
        let job = match queues.get(&key) {
            Some(tx) => match tx.send(job) {
                Ok(()) => return,
                // The lane's task was abandoned; start a new one.
                Err(mpsc::error::SendError(job)) => job,
            },
            None => job,
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        // The receiver is alive, so this cannot fail.
        let _ = tx.send(job);
        queues.insert(key, tx);
        drop(queues);

        let lanes = self.clone();
        let abandon = abandon.clone();
        tasks.spawn(async move {
            loop {
                let job = match rx.try_recv() {
                    Ok(job) => job,
                    Err(_) => {
                        // Close the lane under the lock, so a job queued
                        // meanwhile is either seen here or starts a new lane.
                        let mut queues = lanes.queues();
                        match rx.try_recv() {
                            Ok(job) => job,
                            Err(_) => {
                                queues.remove(&key);
                                return;
                            }
                        }
                    }
                };
                tokio::select! {
                    biased;
                    () = abandon.cancelled() => return,
                    () = job => {}
                }
            }
        });
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.queues().len()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn runs_each_lane_in_order_and_lanes_concurrently() {
        let lanes = Arc::new(Lanes::new());
        let tasks = TaskTracker::new();
        let abandon = CancellationToken::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        let job = |name: &'static str, secs: u64| -> Job {
            let log = log.clone();
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(secs)).await;
                log.lock().unwrap().push(name);
            })
        };
        lanes.push(1, job("1a", 10), &tasks, &abandon);
        lanes.push(1, job("1b", 1), &tasks, &abandon);
        lanes.push(2, job("2a", 2), &tasks, &abandon);
        tasks.close();
        tasks.wait().await;
        assert_eq!(*log.lock().unwrap(), ["2a", "1a", "1b"]);
        // Idle lanes are gone.
        assert_eq!(lanes.len(), 0);

        // A lane that emptied starts again for a new job.
        let tasks = TaskTracker::new();
        lanes.push(1, job("1c", 0), &tasks, &abandon);
        tasks.close();
        tasks.wait().await;
        assert_eq!(log.lock().unwrap().last(), Some(&"1c"));
    }

    #[tokio::test(start_paused = true)]
    async fn abandoning_stops_queued_jobs() {
        let lanes = Arc::new(Lanes::new());
        let tasks = TaskTracker::new();
        let abandon = CancellationToken::new();
        let ran = Arc::new(Mutex::new(0));
        for _ in 0..3 {
            let ran = ran.clone();
            lanes.push(
                1,
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    *ran.lock().unwrap() += 1;
                }),
                &tasks,
                &abandon,
            );
        }
        tokio::time::sleep(Duration::from_secs(90)).await;
        abandon.cancel();
        tasks.close();
        tasks.wait().await;
        assert_eq!(*ran.lock().unwrap(), 1);
    }
}
