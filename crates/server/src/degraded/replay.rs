//! Validate before writing, commit bounded result batches, then archive.
//! The caller holds the spool lock throughout and has stopped its writer.
use std::fs::{self, File};
use std::path::Path;
use uptimefish_api::{Clock, SystemClock};
use uptimefish_spool::{Finish, Header, ReadError, Record, Session, SessionId, Spool, SpoolError};
use uptimefish_storage::{Storage, StorageError};

pub(super) const REPLAYING: &str = "REPLAYING";

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    Spool(#[from] SpoolError),
    #[error(transparent)]
    Read(#[from] ReadError),
    #[error("journal database operation failed")]
    Storage(#[from] StorageError),
    #[error("journal filesystem operation failed")]
    Io(#[from] std::io::Error),
    #[error("session {0} is not pending")]
    Missing(SessionId),
    #[error("session {0} is archived but the target database has no completion receipt")]
    MissingReceipt(SessionId),
    #[error("session {0} belongs to a different database")]
    Foreign(SessionId),
}

pub(crate) fn status(root: &Path) -> Result<String, Error> {
    let dir = root.join("sessions");
    if !dir.try_exists()? {
        return Ok("No pending sessions".into());
    }
    // No writer lock: status can inspect the immutable header during an outage.
    let mut ids = Vec::new();
    for item in fs::read_dir(dir)? {
        let item = item?;
        if let Some(Ok(id)) = item.file_name().to_str().map(str::parse::<SessionId>) {
            ids.push(id);
        }
    }
    ids.sort_by(|a, b| (a.started_at(), a.as_str()).cmp(&(b.started_at(), b.as_str())));
    let mut lines = vec![format!("{} pending sessions", ids.len())];
    for id in ids {
        let session = Session::open(&root.join("sessions").join(id.as_str()))?;
        let state = if session.dir().join(REPLAYING).try_exists()? {
            "replaying"
        } else if session.is_sealed() {
            "sealed"
        } else {
            "unsealed"
        };
        lines.push(format!("{id} {state}"));
    }
    Ok(lines.join("\n"))
}

fn target(session: &Session, cluster: &str, force: bool) -> Result<Header, Error> {
    let mut header = session.header().clone();
    if header.cluster_id != cluster {
        if !force {
            return Err(Error::Foreign(session.id().clone()));
        }
        tracing::warn!(session=%session.id(),"operator overrode journal lineage");
        header.cluster_id = cluster.to_owned();
    }
    Ok(header)
}

pub(crate) async fn discard(
    spool: &Spool,
    storage: &dyn Storage,
    id: &SessionId,
    force: bool,
) -> Result<String, Error> {
    if !spool.pending()?.contains(id) {
        let archived = spool.root().join("discarded").join(id.as_str());
        if archived.try_exists()? {
            target(
                &Session::open(&archived)?,
                &storage.spool_cluster_id().await?,
                force,
            )?;
            return Ok(format!(
                "{id} already discarded. Previously committed database changes remain."
            ));
        }
        return Err(Error::Missing(id.clone()));
    }
    target(&spool.read(id)?, &storage.spool_cluster_id().await?, force)?;
    spool.finish(id, Finish::Discarded)?;
    Ok(format!(
        "Discarded {id}. Previously committed database changes remain."
    ))
}

fn checked<T>(item: Result<T, ReadError>, skip: bool, log: bool) -> Result<Option<T>, Error> {
    match item {
        Ok(value) => Ok(Some(value)),
        Err(error @ (ReadError::Corrupt { .. } | ReadError::Decode { .. })) if skip => {
            if log {
                tracing::warn!(%error,"skipping corrupt journal line");
            }
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

fn transitions(session: &Session, skip: bool, log: bool) -> Result<Vec<Record>, Error> {
    let mut records = Vec::new();
    let mut input = session.transitions()?;
    for item in &mut input {
        if let Some(record) = checked(item, skip, log)? {
            records.push(record);
        }
    }
    if log && let Some(offset) = input.torn_tail() {
        tracing::warn!(session=%session.id(),offset,"ignoring incomplete transition tail");
    }
    Ok(records)
}

fn validate(session: &Session, skip: bool) -> Result<(usize, usize), Error> {
    let records = transitions(session, skip, true)?;
    uptimefish_storage::validate_transitions(session.header(), &records)?;
    let mut count = 0;
    let mut input = session.results()?;
    for item in &mut input {
        if let Some(entry) = checked(item, skip, true)? {
            if entry.result.location.is_agent() {
                return Err(StorageError::Invalid("agent result in local journal").into());
            }
            count += 1;
        }
    }
    if let Some((segment, offset)) = input.torn_tail() {
        tracing::warn!(session=%session.id(),segment,offset,"ignoring incomplete result tail");
    }
    Ok((records.len(), count))
}

pub(crate) async fn run(
    spool: &Spool,
    storage: &dyn Storage,
    selected: Option<&SessionId>,
    dry_run: bool,
    skip: bool,
    force: bool,
) -> Result<String, Error> {
    let cluster = storage.spool_cluster_id().await?;
    let mut ids = spool.pending()?;
    if let Some(id) = selected {
        if !ids.contains(id) {
            // Spool::open re-syncs both sides of an interrupted archive.
            let archived = spool.root().join("replayed").join(id.as_str());
            if !dry_run && archived.join(REPLAYING).try_exists()? {
                target(&Session::open(&archived)?, &cluster, force)?;
                // A restored backup can have the right lineage but lack this session.
                if !storage.replay_finished(id).await? {
                    return Err(Error::MissingReceipt(id.clone()));
                }
                return Ok(format!("{id} already replayed"));
            }
            return Err(Error::Missing(id.clone()));
        }
        ids.retain(|other| other == id);
    }
    let mut lines = Vec::new();

    // Check every selected session before the first write. Never keep an
    // entire result segment in memory or trust a dry run from an earlier call.
    for id in &ids {
        let session = spool.read(id)?;
        if session.header().cluster_id != cluster && !force {
            return Err(Error::Foreign(id.clone()));
        }
        let (records, results) = validate(&session, skip)?;
        lines.push(format!(
            "{id} validated {records} transitions and {results} results"
        ));
    }
    if dry_run {
        lines.push("Dry run complete. No changes applied.".into());
    } else {
        for id in ids {
            let session = spool.read(&id)?;
            let header = target(&session, &cluster, force)?;
            // Even an unsealed crash journal must become immutable before
            // its first receipt. An interrupted replay can only be retried.
            // A dead writer may have left complete records in the OS
            // cache. Persist every segment before committing any receipt.
            // Sealing already synced the files, which may now be read-only.
            if !session.is_sealed() {
                for entry in fs::read_dir(session.dir())? {
                    let entry = entry?;
                    if entry.path().extension().is_some_and(|ext| ext == "jsonl") {
                        File::options().write(true).open(entry.path())?.sync_all()?;
                    }
                }
            }
            File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(session.dir().join(REPLAYING))?
                .sync_all()?;
            #[cfg(unix)]
            File::open(session.dir())?.sync_all()?;
            let records = transitions(&session, skip, false)?;
            let skipped = storage
                .replay_transitions(&header, &records, SystemClock.now())
                .await?;
            for monitor in &skipped {
                tracing::warn!(session=%id,%monitor,"primary state retained during replay");
            }
            let mut batch = Vec::with_capacity(1000);
            for item in session.results()? {
                if let Some(entry) = checked(item, skip, false)? {
                    batch.push(entry);
                }
                if batch.len() == 1000 {
                    storage
                        .replay_results(&header, &batch, SystemClock.now())
                        .await?;
                    batch.clear();
                }
            }
            if !batch.is_empty() {
                storage
                    .replay_results(&header, &batch, SystemClock.now())
                    .await?;
            }
            storage.finish_replay(&header, SystemClock.now()).await?;
            spool.finish(&id, Finish::Replayed)?;
            lines.push(format!(
                "Replayed {id}. Retained primary state for {} monitors.",
                skipped.len()
            ));
        }
    }
    if lines.is_empty() {
        lines.push("No pending sessions".into());
    }
    Ok(lines.join("\n"))
}
