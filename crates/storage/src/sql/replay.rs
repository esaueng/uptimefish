//! Applying journal records and their receipts in the same transaction.

use super::{
    Conn, LOCK_MONITOR, LOCK_STATE, Store, channels, id_from, incidents, ms, outbox, sql_id,
};
use crate::reconciliation::{INVALID, MonitorReplay, Plan};
use crate::{
    AccountId, ChannelId, ClaimToken, DeliveryKey, IncidentId, NewDelivery, NewOutbox,
    OUTBOX_REPLAY_WINDOW, OutboxEvent, OutboxId, Result, SenderId, StorageError, SubscriberId,
};
use sqlx::types::Json;
use std::collections::HashMap;
use std::fmt::Write;
use uptimefish_core::{Incident, MonitorId, MonitorState, Timestamp};
use uptimefish_spool::{Body, Header, Record, Ref, ResultEntry};

pub(super) async fn cluster(conn: &mut Conn) -> Result<String> {
    let bytes: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT value FROM server_secrets WHERE name = 'cluster_id'")
            .fetch_optional(conn)
            .await?;
    let Some(bytes) = bytes.filter(|id| id.len() == 16) else {
        return Err(StorageError::Invalid("missing or invalid cluster identity"));
    };
    let mut id = String::with_capacity(32);
    for byte in bytes {
        write!(&mut id, "{byte:02x}").expect("writing to a string");
    }
    Ok(id)
}

pub(super) async fn results(
    store: &Store,
    header: &Header,
    batch: &[ResultEntry],
    now: Timestamp,
) -> Result<u64> {
    if batch.len() > 1000 {
        return Err(StorageError::Invalid(
            "too many journal results in one transaction",
        ));
    }
    let mut ordered: Vec<_> = batch.iter().collect();
    ordered.sort_unstable_by_key(|e| (e.segment, e.offset));
    if ordered
        .windows(2)
        .any(|w| (w[0].segment, w[0].offset) == (w[1].segment, w[1].offset))
        || ordered
            .iter()
            .any(|e| e.segment == 0 || e.result.location.is_agent())
    {
        return Err(StorageError::Invalid(
            "invalid journal result position or location",
        ));
    }
    let mut tx = store.begin_write().await?;
    if cluster(&mut tx).await? != header.cluster_id {
        return Err(StorageError::Invalid(
            "journal belongs to a different database",
        ));
    }
    // Lock receipts by position first, then take the same monitor and
    // hourly rollup lock order as ordinary check batches.
    let session = header.session.as_str();
    let mut fresh = Vec::new();
    for entry in ordered {
        let key = format!("{session}:results:{}:{}", entry.segment, entry.offset);
        let claimed = sqlx::query(
            "INSERT INTO spool_applied (key, session, kind, applied_at) \
             VALUES ($1, $2, 'results', $3) ON CONFLICT (key) DO NOTHING",
        )
        .bind(key)
        .bind(session)
        .bind(ms(now))
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() == 1 {
            fresh.push(entry);
        }
    }
    fresh.sort_by_key(|e| (e.result.monitor, e.result.started_at));
    for entry in &fresh {
        let counts = super::results::Counts::in_maintenance(entry.maintenance);
        super::results::append(&mut tx, &entry.result, counts).await?;
    }
    tx.commit().await?;
    Ok(fresh.len() as u64)
}

// Publish the global deadline floor and its per-session receipt together.
// An interrupted archive retries the receipt without moving the floor.
pub(super) async fn finish(store: &Store, header: &Header, at: Timestamp) -> Result<()> {
    let mut tx = store.begin_write().await?;
    if cluster(&mut tx).await? != header.cluster_id {
        return Err(StorageError::Invalid(
            "journal belongs to a different database",
        ));
    }
    let session = header.session.as_str();
    let done = sqlx::query(
        "INSERT INTO spool_applied (key,session,kind,applied_at)
         VALUES ($1,$2,'finished',$3) ON CONFLICT (key) DO NOTHING",
    )
    .bind(format!("{session}:finished"))
    .bind(session)
    .bind(ms(at))
    .execute(&mut *tx)
    .await?;
    if done.rows_affected() == 1 {
        sqlx::query(
            "INSERT INTO spool_applied (key,session,kind,applied_at)
             VALUES ('heartbeats_resume_at',$1,'resume',$2)
             ON CONFLICT (key) DO UPDATE SET session=excluded.session, applied_at=excluded.applied_at
             WHERE spool_applied.applied_at < excluded.applied_at"
        ).bind(session).bind(ms(at)).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

struct Replay<'a> {
    header: &'a Header,
    plan: &'a Plan<'a>,
    now: Timestamp,
}

pub(super) async fn transitions(
    store: &Store,
    header: &Header,
    records: &[Record],
    now: Timestamp,
) -> Result<Vec<MonitorId>> {
    let plan = Plan::parse(header, records)?;
    let replay = Replay {
        header,
        plan: &plan,
        now,
    };
    if cluster(&mut *store.pool.acquire().await?).await? != header.cluster_id {
        return Err(INVALID);
    }
    let mut skipped = Vec::new();
    for (&id, group) in &plan.monitors {
        let mut tx = store.begin_write().await?;
        if cluster(&mut tx).await? != header.cluster_id {
            return Err(INVALID);
        }
        if !replay.monitor(&mut tx, id, group).await? {
            skipped.push(id);
        }
        tx.commit().await?;
    }
    // Original v1 journals can acknowledge a database row without
    // carrying its alert snapshot. The NULL predicate makes retries safe.
    for ids in plan.standalone.chunks(1000) {
        let mut tx = store.begin_write().await?;
        if cluster(&mut tx).await? != header.cluster_id {
            return Err(INVALID);
        }
        for id in ids {
            sqlx::query("UPDATE alert_outbox SET sent_at=$1 WHERE id=$2 AND sent_at IS NULL")
                .bind(ms(plan.sent[id]))
                .bind(sql_id(*id))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
    }
    Ok(skipped)
}

impl Replay<'_> {
    async fn receipt(
        &self,
        conn: &mut Conn,
        key: String,
        kind: &str,
        target: Option<i64>,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO spool_applied (key,session,kind,target_id,applied_at)
            VALUES ($1,$2,$3,$4,$5)",
        )
        .bind(key)
        .bind(self.header.session.as_str())
        .bind(kind)
        .bind(target)
        .bind(ms(self.now))
        .execute(conn)
        .await?;
        Ok(())
    }

    async fn monitor(
        &self,
        conn: &mut Conn,
        id: MonitorId,
        group: &MonitorReplay<'_>,
    ) -> Result<bool> {
        let mid = sql_id(id.get());
        let marker = format!("{}:monitor:{mid}", self.header.session.as_str());
        // The marker also covers state-only updates, which have no random key.
        // Serialize retries even for a monitor that has been deleted.
        let inserted = sqlx::query(
            "INSERT INTO spool_applied (key,session,kind,applied_at)
            VALUES ($1,$2,'monitor',$3) ON CONFLICT (key) DO NOTHING",
        )
        .bind(&marker)
        .bind(self.header.session.as_str())
        .bind(ms(self.now))
        .execute(&mut *conn)
        .await?;
        if inserted.rows_affected() == 0 {
            let kind: String = sqlx::query_scalar("SELECT kind FROM spool_applied WHERE key=$1")
                .bind(marker)
                .fetch_one(conn)
                .await?;
            return Ok(kind != "skipped");
        }
        sqlx::query(LOCK_MONITOR)
            .bind(mid)
            .fetch_optional(&mut *conn)
            .await?;
        let account: Option<i64> =
            sqlx::query_scalar("SELECT account_id FROM monitors WHERE id=$1")
                .bind(mid)
                .fetch_optional(&mut *conn)
                .await?;
        let mut apply = account.is_some();
        if apply && let Some(final_state) = group.state {
            let saved: Option<Json<MonitorState>> = sqlx::query_scalar(LOCK_STATE)
                .bind(mid)
                .fetch_optional(&mut *conn)
                .await?;
            apply = saved.map(|s| s.0) == self.header.base_states.get(&id).copied();
            if apply && saved.is_none() {
                // A first observation can race a missing state row.
                apply = sqlx::query(
                    "INSERT INTO monitor_states (monitor_id,state)
                    VALUES ($1,$2) ON CONFLICT (monitor_id) DO NOTHING",
                )
                .bind(mid)
                .bind(Json(final_state))
                .execute(&mut *conn)
                .await?
                .rows_affected()
                    == 1;
            }
        }
        if !apply {
            sqlx::query("UPDATE spool_applied SET kind='skipped' WHERE key=$1")
                .bind(marker)
                .execute(&mut *conn)
                .await?;
        }
        let targets = self.changes(conn, id, group, apply).await?;
        if apply
            && self.header.base_states.contains_key(&id)
            && let Some(state) = group.state
        {
            incidents::save_state(conn, id, &state).await?;
        }
        let links = self.alerts(conn, group, &targets, account, apply).await?;
        self.deliveries(&mut *conn, group, &links).await?;
        // The first application of each monitor wakes an existing holder,
        // even if another monitor or a later result batch fails. A retry
        // that found the receipt above leaves this revision unchanged.
        let revision: i64 = sqlx::query_scalar(
            "INSERT INTO spool_applied (key,session,kind,target_id,applied_at)
             VALUES ('monitor_revision',$1,'revision',1,$2)
             ON CONFLICT (key) DO UPDATE SET target_id=spool_applied.target_id+1,
             session=excluded.session, applied_at=excluded.applied_at RETURNING target_id",
        )
        .bind(self.header.session.as_str())
        .bind(ms(self.now))
        .fetch_one(&mut *conn)
        .await?;
        if apply && group.state.is_some() {
            sqlx::query(
                "INSERT INTO spool_applied (key,session,kind,target_id,applied_at)
                 VALUES ($1,$2,'revision',$3,$4)
                 ON CONFLICT (key) DO UPDATE SET target_id=excluded.target_id,
                 session=excluded.session, applied_at=excluded.applied_at",
            )
            .bind(format!("revision:{mid}"))
            .bind(self.header.session.as_str())
            .bind(revision)
            .bind(ms(self.now))
            .execute(conn)
            .await?;
        }
        Ok(apply)
    }

    async fn changes(
        &self,
        conn: &mut Conn,
        id: MonitorId,
        group: &MonitorReplay<'_>,
        apply: bool,
    ) -> Result<HashMap<Ref, i64>> {
        let mid = sql_id(id.get());
        // Match the pre-replay history once, before inserting or resolving
        // any rows. Journal writes must never become adoption candidates.
        let mut targets = HashMap::new();
        if let Some((from, through)) = group.bounds() {
            let history = sqlx::query_as(
                "SELECT id, started_at, resolved_at FROM incidents WHERE monitor_id=$1
                 AND ((resolved_at IS NULL AND ($4 OR started_at <= $3))
                      OR (resolved_at >= $2 AND started_at <= $3))
                 ORDER BY id",
            )
            .bind(mid)
            .bind(from)
            .bind(through)
            .bind(apply)
            .fetch_all(&mut *conn)
            .await?;
            targets = group.match_history(history, apply);
        }
        for change in &group.changes {
            let (key, kind, target) = match change.body {
                Body::IncidentOpen {
                    key,
                    started_at,
                    cause,
                    ..
                } => {
                    let reference = Ref::Journal(key);
                    let mut target = targets.get(&reference).copied();
                    if apply && target.is_none() {
                        let row = incidents::open(
                            conn,
                            &Incident {
                                monitor: id,
                                started_at,
                                cause,
                                resolved_at: None,
                            },
                        )
                        .await?;
                        target = Some(sql_id(row.id.get()));
                    }
                    if let Some(row) = target {
                        targets.insert(reference, row);
                    }
                    (key, "incident_open", target)
                }
                Body::IncidentResolve {
                    key,
                    target,
                    resolved_at,
                    ..
                } => {
                    let row = incident_id(conn, mid, target, &targets).await?;
                    if apply && let Some(row) = row {
                        sqlx::query(
                            "UPDATE incidents SET resolved_at=
                            CASE WHEN started_at > $1 THEN started_at ELSE $1 END
                            WHERE id=$2 AND monitor_id=$3 AND resolved_at IS NULL",
                        )
                        .bind(ms(resolved_at))
                        .bind(row)
                        .bind(mid)
                        .execute(&mut *conn)
                        .await?;
                    }
                    (key, "incident_resolve", row)
                }
                _ => return Err(INVALID),
            };
            self.receipt(
                conn,
                key.to_string(),
                if apply && target.is_some() {
                    kind
                } else {
                    "skipped"
                },
                target,
            )
            .await?;
        }
        Ok(targets)
    }

    async fn alerts(
        &self,
        conn: &mut Conn,
        group: &MonitorReplay<'_>,
        targets: &HashMap<Ref, i64>,
        account: Option<i64>,
        apply: bool,
    ) -> Result<HashMap<Ref, Links>> {
        let mut links = HashMap::new();
        for alert in &group.alerts {
            let Body::Alert {
                key,
                monitor,
                ref event,
                incident,
                outbox: reference,
                account: owner,
                ref name,
                ref target,
                started_at,
                resolved_at,
                cause,
            } = alert.body
            else {
                return Err(INVALID);
            };
            let mid = sql_id(monitor.get());
            if account.is_some_and(|a| a != sql_id(owner)) {
                return Err(INVALID);
            }
            let incident = match incident {
                Some(r) => incident_id(conn, mid, r, targets).await?,
                None => None,
            };
            let mut done = self.plan.done.get(&key).copied();
            let row = match reference {
                Ref::Db(db) => {
                    done = done.or_else(|| self.plan.sent.get(&db).copied());
                    sqlx::query_scalar(
                        "SELECT id FROM alert_outbox WHERE id=$1 AND monitor_id=$2 AND event=$3",
                    )
                    .bind(sql_id(db))
                    .bind(mid)
                    .bind(event)
                    .fetch_optional(&mut *conn)
                    .await?
                }
                Ref::Journal(_) => {
                    let prior: Option<i64> = sqlx::query_scalar(
                        "SELECT id FROM alert_outbox
                        WHERE incident_id=$1 AND event=$2 AND monitor_id=$3",
                    )
                    .bind(incident)
                    .bind(event)
                    .bind(mid)
                    .fetch_optional(&mut *conn)
                    .await?;
                    if apply
                        && prior.is_none()
                        && let Some(i) = incident
                    {
                        let draft = NewOutbox {
                            monitor_name: name.clone(),
                            monitor_target: target.clone(),
                            down_since: started_at,
                            created_at: alert.at,
                            raised_epoch: self.header.epoch,
                            owner: SenderId::new(format!(
                                "spool:{}",
                                self.header.session.as_str()
                            ))?,
                            claim: ClaimToken::new(key.to_string())?,
                        };
                        let event = match (event.as_str(), cause, resolved_at) {
                            ("down", Some(cause), None) => OutboxEvent::Down { cause },
                            ("recovered", None, Some(resolved_at)) => {
                                OutboxEvent::Recovered { resolved_at }
                            }
                            _ => return Err(INVALID),
                        };
                        let row = outbox::insert(
                            conn,
                            monitor,
                            Some(IncidentId(id_from(i))),
                            event,
                            started_at,
                            &draft,
                            None, // Replay has no live owner.
                        )
                        .await?;
                        Some(sql_id(row.get()))
                    } else {
                        prior
                    }
                }
            };
            if let Some(row) = row {
                if let Some(at) = done {
                    sqlx::query(
                        "UPDATE alert_outbox SET sent_at=$1 WHERE id=$2 AND sent_at IS NULL",
                    )
                    .bind(ms(at))
                    .bind(row)
                    .execute(&mut *conn)
                    .await?;
                } else if alert.at.saturating_add(OUTBOX_REPLAY_WINDOW) < self.now {
                    sqlx::query(
                        "UPDATE alert_outbox SET expired_at=$1 WHERE id=$2
                        AND sent_at IS NULL AND expired_at IS NULL AND created_at < $3",
                    )
                    .bind(ms(self.now))
                    .bind(row)
                    .bind(ms(self.now).saturating_sub(OUTBOX_REPLAY_WINDOW.as_millis() as i64))
                    .execute(&mut *conn)
                    .await?;
                }
            }
            self.receipt(
                conn,
                key.to_string(),
                if row.is_some() { "alert" } else { "skipped" },
                row,
            )
            .await?;
            links.insert(
                reference,
                Links {
                    owner,
                    incident,
                    row,
                },
            );
        }
        Ok(links)
    }

    async fn deliveries(
        &self,
        conn: &mut Conn,
        group: &MonitorReplay<'_>,
        links: &HashMap<Ref, Links>,
    ) -> Result<()> {
        for delivery in &group.deliveries {
            let Body::Delivery {
                key,
                alert,
                channel,
                subscriber,
                ref kind,
                ref event,
                ok,
                ref error_code,
                epoch,
            } = delivery.body
            else {
                return Err(INVALID);
            };
            let &Links {
                owner,
                incident,
                row,
            } = links.get(&alert).ok_or(INVALID)?;
            let exists = sqlx::query("SELECT 1 FROM accounts WHERE id=$1")
                .bind(sql_id(owner))
                .fetch_optional(&mut *conn)
                .await?
                .is_some();
            if exists {
                let channel: Option<i64> =
                    sqlx::query_scalar("SELECT id FROM channels WHERE id=$1 AND account_id=$2")
                        .bind(channel.map(sql_id))
                        .bind(sql_id(owner))
                        .fetch_optional(&mut *conn)
                        .await?;
                channels::record_delivery(
                    conn,
                    &NewDelivery {
                        account: AccountId(owner),
                        channel: channel.map(|n| ChannelId(id_from(n))),
                        subscriber: subscriber.map(SubscriberId),
                        incident: incident.map(|n| IncidentId(id_from(n))),
                        outbox: row.map(|n| OutboxId(id_from(n))),
                        channel_kind: kind.clone(),
                        event: event.clone(),
                        at: delivery.at,
                        ok,
                        error_code: error_code.clone(),
                        lease_epoch: epoch,
                        key: Some(DeliveryKey::from_bytes(*key.as_bytes())),
                    },
                )
                .await?;
            }
            self.receipt(
                conn,
                key.to_string(),
                if exists { "delivery" } else { "skipped" },
                row,
            )
            .await?;
        }
        Ok(())
    }
}

struct Links {
    owner: u64,
    incident: Option<i64>,
    row: Option<i64>,
}

async fn incident_id(
    conn: &mut Conn,
    mid: i64,
    target: Ref,
    targets: &HashMap<Ref, i64>,
) -> Result<Option<i64>> {
    match target {
        Ref::Journal(_) => Ok(targets.get(&target).copied()),
        Ref::Db(id) => Ok(sqlx::query_scalar(
            "SELECT id FROM incidents WHERE id=$1 AND monitor_id=$2",
        )
        .bind(sql_id(id))
        .bind(mid)
        .fetch_optional(conn)
        .await?),
    }
}
