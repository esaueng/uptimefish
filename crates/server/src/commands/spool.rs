//! Offline operator commands share the same replay path as the supervisor.
use super::{CommandError, Config, Database};
use crate::config::{DATA_DIR, DatabaseUrl};
use crate::degraded::replay;
use std::path::Path;
use uptimefish_spool::{SessionId, Spool};
use uptimefish_storage::SqliteStore;

#[derive(Debug, clap::Subcommand)]
pub enum SpoolCommand {
    /// List pending sessions, oldest first. No database required.
    Status,
    /// Apply pending sessions to an already migrated database.
    Replay {
        /// Validate the journal without applying or archiving it.
        #[arg(long)]
        dry_run: bool,
        /// Limit replay to this session.
        #[arg(long)]
        session: Option<SessionId>,
        /// Log and omit corrupt lines. I/O and consistency errors still stop replay.
        #[arg(long)]
        skip_corrupt: bool,
        /// Allow a different database lineage. Verify the target first.
        #[arg(long)]
        force: bool,
    },
    /// Archive one pending journal without applying its history or alerts.
    Discard {
        #[arg(long)]
        session: SessionId,
        /// Allow discarding a journal from another database lineage.
        #[arg(long)]
        force: bool,
    },
}

/// Inspect the local journal without loading service credentials.
pub fn spool_status() -> Result<String, CommandError> {
    replay::status(&Path::new(DATA_DIR).join("spool"))
        .map_err(|e| CommandError::Invalid(e.to_string()))
}

/// Operate on the service's local journal directory.
pub async fn spool(config: &Config, action: SpoolCommand) -> Result<String, CommandError> {
    run(&config.database, &Path::new(DATA_DIR).join("spool"), action).await
}

async fn run(url: &DatabaseUrl, root: &Path, action: SpoolCommand) -> Result<String, CommandError> {
    if matches!(action, SpoolCommand::Status) {
        return replay::status(root).map_err(|e| CommandError::Invalid(e.to_string()));
    }
    if !root.join("sessions").is_dir() {
        return Err(CommandError::Invalid("no standby spool directory".into()));
    }
    let spool = Spool::open(root).map_err(|e| CommandError::Invalid(e.to_string()))?;
    let db = match url {
        DatabaseUrl::Sqlite(path) => SqliteStore::open_verified(
            path,
            matches!(action, SpoolCommand::Replay { dry_run: true, .. }),
        )
        .await
        .map(Database::Sqlite),
        _ => Database::open(url, false).await,
    }
    .map_err(CommandError::Database)?;
    let storage = db.storage();
    let result = match action {
        SpoolCommand::Status => unreachable!(),
        SpoolCommand::Discard { session, force } => {
            replay::discard(&spool, &*storage, &session, force).await
        }
        SpoolCommand::Replay {
            dry_run,
            session,
            skip_corrupt,
            force,
        } => {
            replay::run(
                &spool,
                &*storage,
                session.as_ref(),
                dry_run,
                skip_corrupt,
                force,
            )
            .await
        }
    };
    db.close().await;
    result.map_err(|e| CommandError::Invalid(crate::report(&e)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;
    use uptimefish_core::{CheckResult, LocationId, MonitorId, Outcome, Timestamp};
    use uptimefish_spool::{Body, Header, Limits, Standby, SystemDisk};
    use uptimefish_storage::Storage;

    fn replay(dry_run: bool, skip_corrupt: bool) -> SpoolCommand {
        SpoolCommand::Replay {
            session: None,
            dry_run,
            skip_corrupt,
            force: false,
        }
    }

    async fn seed(root: &Path, cluster: &str, at: i64) -> SessionId {
        let spool = Spool::open(root).unwrap();
        let time = Timestamp::from_unix_millis(at);
        let header = Header::new(
            "b",
            Some(5),
            time,
            "test",
            cluster,
            Standby {
                replay_lsn: "0/1".into(),
                replay_at: time,
            },
        )
        .unwrap();
        let writer = spool
            .create(
                &header,
                Limits {
                    min_free_bytes: 0,
                    min_free_percent: 0,
                    ..Limits::default()
                },
                SystemDisk,
            )
            .unwrap();
        writer
            .append(
                time,
                Body::Gap {
                    reason: "test".into(),
                },
            )
            .await
            .unwrap();
        for i in 0..1001 {
            writer
                .append_result(&CheckResult {
                    monitor: MonitorId(500),
                    location: LocationId(2),
                    started_at: Timestamp::from_unix_millis(at + i),
                    elapsed: Duration::ZERO,
                    outcome: Outcome::Up { status: None },
                    tls_days_remaining: None,
                })
                .unwrap();
        }
        writer.seal().await.unwrap();
        header.session
    }

    #[tokio::test]
    async fn validate_all_before_writing_and_archive_only_selected_session() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.db");
        let url = DatabaseUrl::Sqlite(path.clone());
        let db = SqliteStore::open(&path).await.unwrap();
        let cluster = db.spool_cluster_id().await.unwrap();
        let root = tmp.path().join("spool");
        let second = seed(&root, "different", 2000).await;
        let first = seed(&root, &cluster, 1000).await;
        let status = run(&url, &root, SpoolCommand::Status).await.unwrap();
        assert!(status.find(first.as_str()).unwrap() < status.find(second.as_str()).unwrap());
        assert!(run(&url, &root, replay(false, false)).await.is_err());
        assert!(
            run(
                &url,
                &root,
                SpoolCommand::Discard {
                    session: second.clone(),
                    force: false
                }
            )
            .await
            .is_err()
        );
        assert_eq!(db.heartbeats_resume_at().await.unwrap(), None);
        run(
            &url,
            &root,
            SpoolCommand::Discard {
                session: second.clone(),
                force: true,
            },
        )
        .await
        .unwrap();
        assert!(root.join("discarded").join(second.as_str()).is_dir());
        let discard = |force| SpoolCommand::Discard {
            session: second.clone(),
            force,
        };
        assert!(run(&url, &root, discard(false)).await.is_err());
        assert!(
            run(&url, &root, discard(true))
                .await
                .unwrap()
                .contains("already discarded")
        );
        let dir = root.join("sessions").join(first.as_str());
        let dry = run(&url, &root, replay(true, false)).await.unwrap();
        assert!(dry.contains("1001 results"));
        assert!(!dir.join("REPLAYING").exists());
        assert_eq!(db.heartbeats_resume_at().await.unwrap(), None);
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        let count = || async {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM spool_applied WHERE kind='results'")
                .fetch_one(&pool)
                .await
                .unwrap()
        };
        assert_eq!(count().await, 0);
        // Fail just after commit to exercise retry after an archive collision.
        let archive = root.join("replayed").join(first.as_str());
        fs::create_dir_all(&archive).unwrap();
        assert!(run(&url, &root, replay(false, false)).await.is_err());
        let resume = db.heartbeats_resume_at().await.unwrap().unwrap();
        assert!(dir.join("REPLAYING").is_file());
        assert_eq!(count().await, 1001);
        fs::remove_dir(&archive).unwrap();
        run(
            &url,
            &root,
            SpoolCommand::Replay {
                session: Some(first.clone()),
                dry_run: false,
                skip_corrupt: false,
                force: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(db.heartbeats_resume_at().await.unwrap(), Some(resume));
        assert_eq!(count().await, 1001);
        assert!(archive.join("SEALED").is_file());
        assert!(!dir.exists());
        let retry = run(
            &url,
            &root,
            SpoolCommand::Replay {
                session: Some(first.clone()),
                dry_run: false,
                skip_corrupt: false,
                force: false,
            },
        )
        .await
        .unwrap();
        assert!(retry.contains("already replayed"));
        assert_eq!(db.heartbeats_resume_at().await.unwrap(), Some(resume));
        // Simulate a restore that kept the cluster ID but predates this receipt.
        sqlx::query("DELETE FROM spool_applied WHERE kind='finished'")
            .execute(&pool)
            .await
            .unwrap();
        let error = run(
            &url,
            &root,
            SpoolCommand::Replay {
                session: Some(first),
                dry_run: false,
                skip_corrupt: false,
                force: false,
            },
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("no completion receipt"));
        assert!(archive.join("SEALED").exists());
    }

    #[tokio::test]
    async fn corrupt_result_requires_explicit_skip_and_missing_database_is_never_created() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.db");
        let url = DatabaseUrl::Sqlite(path.clone());
        let root = tmp.path().join("spool");
        drop(Spool::open(&root).unwrap());
        assert!(run(&url, &root, replay(true, false)).await.is_err());
        assert!(!path.exists());
        let db = SqliteStore::open(&path).await.unwrap();
        let id = seed(&root, &db.spool_cluster_id().await.unwrap(), 1000).await;
        let file = root
            .join("sessions")
            .join(id.as_str())
            .join("results-000001.jsonl");
        let mut data = fs::read(&file).unwrap();
        data[0] ^= 1;
        fs::write(&file, &data).unwrap();
        assert!(run(&url, &root, replay(false, false)).await.is_err());
        assert!(db.heartbeats_resume_at().await.unwrap().is_none());
        let output = run(&url, &root, replay(false, true)).await.unwrap();
        assert!(output.contains("1000 results"));
        assert_eq!(
            fs::read(
                root.join("replayed")
                    .join(id.as_str())
                    .join("results-000001.jsonl")
            )
            .unwrap(),
            data
        );
    }

    #[tokio::test]
    async fn dry_run_leaves_uncheckpointed_sqlite_pages_in_the_wal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("spool");
        let source = tmp.path().join("source.db");
        let db = SqliteStore::open(&source).await.unwrap();
        let cluster = db.spool_cluster_id().await.unwrap();
        seed(&root, &cluster, 1000).await;
        let path = tmp.path().join("snapshot.db");
        let wal = tmp.path().join("snapshot.db-wal");
        fs::copy(&source, &path).unwrap();
        fs::copy(tmp.path().join("source.db-wal"), &wal).unwrap();
        db.close().await;
        let before = fs::read(&path).unwrap();
        let pages = fs::read(&wal).unwrap();
        assert!(!pages.is_empty());
        run(
            &DatabaseUrl::Sqlite(path.clone()),
            &root,
            replay(true, false),
        )
        .await
        .unwrap();
        assert_eq!(fs::read(path).unwrap(), before);
        assert_eq!(fs::read(wal).unwrap(), pages);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sealed_replay_accepts_read_only_segments() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("spool");
        let path = tmp.path().join("test.db");
        let db = SqliteStore::open(&path).await.unwrap();
        let id = seed(&root, &db.spool_cluster_id().await.unwrap(), 1000).await;
        let dir = root.join("sessions").join(id.as_str());
        for name in ["transitions.jsonl", "results-000001.jsonl"] {
            fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o400)).unwrap();
        }
        run(&DatabaseUrl::Sqlite(path), &root, replay(false, false))
            .await
            .unwrap();
        assert!(db.replay_finished(&id).await.unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unsealed_replay_requires_writable_segments_before_receipts() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("spool");
        let path = tmp.path().join("test.db");
        let db = SqliteStore::open(&path).await.unwrap();
        let id = seed(&root, &db.spool_cluster_id().await.unwrap(), 1000).await;
        let dir = root.join("sessions").join(id.as_str());
        fs::remove_file(dir.join("SEALED")).unwrap();
        for name in ["transitions.jsonl", "results-000001.jsonl"] {
            let file = dir.join(name);
            let original = fs::metadata(&file).unwrap().permissions();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o400)).unwrap();
            let result = run(
                &DatabaseUrl::Sqlite(path.clone()),
                &root,
                replay(false, false),
            )
            .await;
            fs::set_permissions(&file, original).unwrap();
            assert!(result.is_err());
            assert!(!dir.join("REPLAYING").exists());
            assert_eq!(db.heartbeats_resume_at().await.unwrap(), None);
        }
    }
}
