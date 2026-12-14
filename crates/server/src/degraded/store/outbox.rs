//! One engine owns this session. Recovered rows are available to its
//! startup claim. New rows are held immediately by the engine that raised
//! them. A new session reconstructs holds from the journal, never reusing
//! the previous engine's claim tokens.

use super::*;
use uptimefish_storage::{ExpiredAlert, OUTBOX_REPLAY_WINDOW, OutboxEvent, SupersededAlert};

struct Held {
    owner: SenderId,
    token: ClaimToken,
    reference: Ref,
    key: Key,
    account: AccountId,
}

struct Candidate {
    key: Key,
    reference: Ref,
    incident: Option<Ref>,
    row: OutboxEntry,
}

#[derive(Default)]
pub(super) struct Outbox {
    next: u64,
    waiting: BTreeMap<OutboxId, Candidate>,
    held: HashMap<OutboxId, Held>,
    claims: HashMap<ClaimToken, (SenderId, Option<u64>, OutboxClaim)>,
}

impl Outbox {
    pub(super) fn load(
        overlay: &mut Recovery,
        rows: Vec<OutboxEntry>,
        now: Timestamp,
    ) -> Result<Self> {
        let mut this = Self {
            next: LOCAL,
            ..Self::default()
        };
        for row in rows {
            let id = row.id;
            if id.get() >= LOCAL {
                return Err(StorageError::Invalid(
                    "standby outbox id exceeds reserved range",
                ));
            }
            if row.sent_at.is_some()
                || row.expired_at.is_some()
                || overlay.sent.contains(&id.get())
                || row.created_at.saturating_add(OUTBOX_REPLAY_WINDOW) < now
            {
                continue;
            }
            let reference = Ref::Db(id.get());
            let incident = row.incident.map(|i| Ref::Db(i.get()));
            this.waiting.insert(
                id,
                Candidate {
                    key: Key::random().ok_or(StorageError::Invalid("no journal randomness"))?,
                    reference,
                    incident,
                    row,
                },
            );
        }
        for record in std::mem::take(&mut overlay.pending) {
            let Body::Alert {
                key,
                monitor,
                event,
                incident,
                outbox,
                account,
                name,
                target,
                started_at,
                resolved_at,
                cause,
            } = record.body
            else {
                unreachable!()
            };
            // The live standby snapshot decides whether a database row is
            // still owed. A journal copy alone cannot revive a sent row.
            if matches!(outbox, Ref::Db(_)) {
                continue;
            }
            let incident_id = match incident {
                Some(Ref::Db(id)) => Some(IncidentId(id)),
                Some(Ref::Journal(k)) => Some(IncidentId(
                    *overlay
                        .local_ids
                        .get(&k)
                        .ok_or(StorageError::Invalid("missing journal incident"))?,
                )),
                None => None,
            };
            let event = match (event.as_str(), cause, resolved_at) {
                ("down", Some(cause), None) => OutboxEvent::Down { cause },
                ("recovered", None, Some(resolved_at)) => OutboxEvent::Recovered { resolved_at },
                _ => return Err(StorageError::Invalid("invalid journal alert")),
            };
            let id = this.allocate();
            let row = OutboxEntry {
                id,
                account: AccountId(account),
                monitor,
                incident: incident_id,
                event,
                monitor_name: name,
                monitor_target: target,
                started_at,
                created_at: record.at,
                raised_epoch: None,
                owner: SenderId::new("journal")?,
                owner_epoch: None,
                claim: ClaimToken::new("unclaimed")?,
                claimed_at: record.at,
                claims: 0,
                sent_at: None,
                expired_at: None,
                superseded_at: None,
            };
            this.waiting.insert(
                id,
                Candidate {
                    key,
                    reference: outbox,
                    incident,
                    row,
                },
            );
        }
        Ok(this)
    }

    // Keep the account and original creation time with database deliveries
    // even if the standby no longer owes the row after a restart.
    pub(super) fn standby_alerts<'a>(
        &'a self,
        overlay: &'a Recovery,
    ) -> impl Iterator<Item = (Timestamp, Body)> + 'a {
        self.waiting.values().filter_map(|c| {
            if !matches!(c.reference, Ref::Db(_)) || overlay.accounts.contains_key(&c.reference) {
                return None;
            }
            let row = &c.row;
            let (cause, resolved_at) = match row.event {
                OutboxEvent::Down { cause } => (Some(cause), None),
                OutboxEvent::Recovered { resolved_at } => (None, Some(resolved_at)),
            };
            Some((
                row.created_at,
                Body::Alert {
                    key: c.key,
                    monitor: row.monitor,
                    event: row.event.name().into(),
                    incident: c.incident,
                    outbox: c.reference,
                    account: row.account.get(),
                    name: row.monitor_name.clone(),
                    target: row.monitor_target.clone(),
                    started_at: row.started_at,
                    resolved_at,
                    cause,
                },
            ))
        })
    }

    fn allocate(&mut self) -> OutboxId {
        self.next += 1;
        OutboxId(self.next)
    }

    pub(super) fn raise(
        &mut self,
        key: Key,
        reference: Ref,
        draft: &NewOutbox,
        account: AccountId,
    ) -> OutboxId {
        let id = self.allocate();
        self.held.insert(
            id,
            Held {
                owner: draft.owner.clone(),
                token: draft.claim.clone(),
                reference,
                key,
                account,
            },
        );
        id
    }

    pub(super) fn held(&self, id: OutboxId, owner: &SenderId, token: &ClaimToken) -> bool {
        self.held
            .get(&id)
            .is_some_and(|h| &h.owner == owner && &h.token == token)
    }

    pub(super) fn lookup(&self, id: OutboxId) -> Result<(Ref, AccountId)> {
        self.held
            .get(&id)
            .map(|h| (h.reference, h.account))
            .ok_or(StorageError::NotFound)
    }

    pub(super) fn finish(
        &mut self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
    ) -> Option<Body> {
        if !self.held(id, owner, token) {
            return None;
        }
        let held = self.held.remove(&id)?;
        Some(match held.reference {
            Ref::Db(outbox_id) => Body::OutboxSent { outbox_id },
            Ref::Journal(_) => Body::AlertDone { alert: held.key },
        })
    }

    pub(super) fn claim(
        &mut self,
        owner: &SenderId,
        epoch: Option<u64>,
        token: &ClaimToken,
        now: Timestamp,
        limit: u32,
        overlay: &Recovery,
    ) -> Result<OutboxClaim> {
        if let Some((sender, lease, claim)) = self.claims.get(token) {
            if sender != owner || *lease != epoch {
                return Err(StorageError::Conflict(ConflictKind::ClaimToken));
            }
            return Ok(claim.clone());
        }
        if self.held.values().any(|h| &h.token == token) {
            return Err(StorageError::Conflict(ConflictKind::ClaimToken));
        }
        let mut claim = OutboxClaim::default();
        // The engine drains full pages before starting probes. A short
        // page defers the remainder, so count only alerts it can send.
        while claim.claimed.len() < limit as usize {
            let Some((id, candidate)) = self.waiting.pop_first() else {
                break;
            };
            let Candidate {
                key,
                reference,
                incident,
                mut row,
            } = candidate;
            if row.created_at.saturating_add(OUTBOX_REPLAY_WINDOW) < now {
                claim.expired.push(ExpiredAlert {
                    id,
                    monitor: row.monitor,
                    event: row.event.name(),
                    created_at: row.created_at,
                });
                continue;
            }
            if matches!(row.event, OutboxEvent::Down { .. })
                && incident.is_some_and(|i| overlay.resolved.contains(&i))
                && let Some(incident) = row.incident
            {
                claim.superseded.push(SupersededAlert {
                    id,
                    monitor: row.monitor,
                    incident,
                    created_at: row.created_at,
                });
                continue;
            }
            row.owner = owner.clone();
            row.owner_epoch = epoch;
            row.claim = token.clone();
            row.claimed_at = now;
            row.claims = row.claims.saturating_add(1);
            self.held.insert(
                id,
                Held {
                    owner: owner.clone(),
                    token: token.clone(),
                    reference,
                    key,
                    account: row.account,
                },
            );
            claim.claimed.push(row);
        }
        claim.more_pending = !self.waiting.is_empty();
        self.claims
            .insert(token.clone(), (owner.clone(), epoch, claim.clone()));
        Ok(claim)
    }
}
