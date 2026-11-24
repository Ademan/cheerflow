//! Pilot instrumentation (`cheerflow-wallet.md` §3.15): what the service
//! records in the ledger's append-only `events` table beyond the decisions
//! the ledger already logs as it makes them. Every kind, and every field, is
//! listed in `cheerflow-wallet.md` §3.15.1.
//!
//! Anything a stranger can cause cheaply (wraps that are refused or
//! dropped, failures that repeat) is counted in memory and written as one
//! row per interval, so a flood can't grow the ledger faster than that.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Mutex;

use anyhow::Context;
use bark::Wallet;
use bark::ark::VtxoId;
use nostr::types::Timestamp;
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};

use crate::ledger::{Ledger, secs};
use crate::pipeline::{Dropped, Outcome};

/// The most often a `levels` row is written, in seconds, while the levels
/// keep changing.
pub const LEVELS_INTERVAL: u64 = 600;

/// A failure that repeats unchanged is written again at most this often,
/// in seconds, with how many times it happened in between.
pub const REPEAT_FAILURE_AFTER: u64 = 600;

/// The longest reason or error kept in a row, in characters.
const MAX_TEXT: usize = 300;

/// How a request was admitted (`cheerflow-wallet.md` §3.13), for its
/// `invoiced` row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Admission {
    /// Unpaid, unexpired invoices when it arrived.
    pub unpaid: u32,
    /// The proof of work its wrap carried, in bits.
    pub work: u8,
    /// The work required at that level, in bits.
    pub required: u8,
}

impl Admission {
    pub fn to_json(self) -> Value {
        json!({ "unpaid": self.unpaid, "work": self.work, "required": self.required })
    }
}

impl Ledger {
    /// Appends a row to the `events` table.
    pub fn log_event(
        &self,
        kind: &str,
        request_id: Option<&str>,
        detail: &Value,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT INTO events (at, kind, request_id, detail) VALUES (?1, ?2, ?3, ?4)",
            params![secs(now), kind, request_id, detail.to_string()],
        )?;
        Ok(())
    }

    /// The address pool's levels.
    pub fn pool_levels(&self) -> anyhow::Result<PoolLevels> {
        Ok(self.conn.query_row(
            "SELECT count(*) FILTER (WHERE state = 'free'),
                    count(*) FILTER (WHERE state = 'assigned'),
                    count(*) FILTER (WHERE state = 'retired'),
                    max(key_index)
             FROM address_pool",
            [],
            |row| {
                Ok(PoolLevels {
                    free: row.get(0)?,
                    assigned: row.get(1)?,
                    retired: row.get(2)?,
                    highest_index: row.get(3)?,
                })
            },
        )?)
    }
}

/// The address pool's levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolLevels {
    pub free: u32,
    pub assigned: u32,
    pub retired: u32,
    /// The highest key index the pool holds.
    pub highest_index: Option<u32>,
}

/// What became of wraps since the last [`Tally::take`]: counts by outcome,
/// and each refusal's latest reason.
#[derive(Debug, Default)]
pub struct Tally {
    since: Option<u64>,
    counts: BTreeMap<String, u32>,
    reasons: BTreeMap<String, String>,
}

impl Tally {
    pub fn count(&mut self, outcome: &Outcome, now: Timestamp) {
        self.since.get_or_insert(now.as_secs());
        let label = match outcome {
            Outcome::Invoiced(_) => "invoiced".to_owned(),
            Outcome::Refused(refused) => {
                let label = match &refused.reply.body {
                    cheerflow_proto::reply::ReplyBody::Error(error) => {
                        format!("refused:{}", error.code.name())
                    }
                    cheerflow_proto::reply::ReplyBody::Invoice(_) => "refused".to_owned(),
                };
                self.reasons.insert(label.clone(), clip(&refused.reason));
                label
            }
            Outcome::Dropped(dropped) => format!(
                "dropped:{}",
                match dropped {
                    Dropped::Unopened(_) => "unopened",
                    Dropped::Paused => "paused",
                    Dropped::NotForUs => "not_for_us",
                    Dropped::Untimely => "untimely",
                    Dropped::Replayed => "replayed",
                }
            ),
        };
        *self.counts.entry(label).or_default() += 1;
    }

    /// The `admission` row's detail for what was counted, if anything was,
    /// starting a new count.
    pub fn take(&mut self) -> Option<Value> {
        let since = self.since.take()?;
        let counts = std::mem::take(&mut self.counts);
        let reasons = std::mem::take(&mut self.reasons);
        Some(json!({ "since": since, "counts": counts, "reasons": reasons }))
    }
}

/// Failures of the loop's tasks, so one that repeats is written once per
/// [`REPEAT_FAILURE_AFTER`] rather than at every retry.
#[derive(Debug, Default)]
pub struct Failures(Mutex<HashMap<&'static str, Repeating>>);

#[derive(Debug)]
struct Repeating {
    error: String,
    written_at: u64,
    /// Times it failed the same way since it was written.
    repeats: u32,
}

impl Failures {
    /// The `failure` row's detail for this failure, if it's due a row.
    pub fn note(&self, task: &'static str, error: &str, now: Timestamp) -> Option<Value> {
        let error = clip(error);
        let now = now.as_secs();
        let mut known = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match known.get_mut(task) {
            Some(last)
                if last.error == error
                    && now.saturating_sub(last.written_at) < REPEAT_FAILURE_AFTER =>
            {
                last.repeats += 1;
                None
            }
            last => {
                let repeats = match last {
                    Some(last) if last.error == error => last.repeats,
                    _ => 0,
                };
                known.insert(
                    task,
                    Repeating {
                        error: error.clone(),
                        written_at: now,
                        repeats: 0,
                    },
                );
                Some(json!({ "task": task, "error": error, "repeats": repeats }))
            }
        }
    }

    /// Forgets `task`'s failure once it has succeeded, so the next one is
    /// written at once.
    pub fn succeeded(&self, task: &'static str) {
        let mut known = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        known.remove(task);
    }
}

/// Runs of unused keys in Bark's key sequence (`phase-c-findings.md` C5):
/// a key is used once any VTXO, spent or not, was paid to it. The server's
/// recovery scan may stop at a run of 10,000.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyRuns {
    /// How many keys Bark has revealed: indices 0 to `revealed - 1`.
    pub revealed: u32,
    /// How many of them are used.
    pub used: u32,
    /// The highest used index.
    pub last_used: Option<u32>,
    /// Unused keys after the last used one.
    pub trailing: u32,
    /// The longest run of unused keys anywhere, the trailing one included.
    pub longest: u32,
}

impl KeyRuns {
    /// The runs among `revealed` keys, given the used indices.
    pub fn new(used: &BTreeSet<u32>, revealed: u32) -> KeyRuns {
        let used: Vec<u32> = used.range(..revealed).copied().collect();
        let mut longest = 0;
        let mut next = 0;
        for &index in &used {
            longest = longest.max(index - next);
            next = index + 1;
        }
        let trailing = revealed - next;
        KeyRuns {
            revealed,
            used: used.len() as u32,
            last_used: used.last().copied(),
            trailing,
            longest: longest.max(trailing),
        }
    }

    pub fn to_json(self) -> Value {
        json!({
            "revealed": self.revealed,
            "used": self.used,
            "last_used": self.last_used,
            "trailing_run": self.trailing,
            "longest_run": self.longest,
        })
    }
}

/// Which key each of the wallet's VTXOs was paid to, looked up once each.
#[derive(Debug, Default)]
pub struct KeyUse {
    known: HashMap<VtxoId, Option<u32>>,
}

impl KeyUse {
    /// The key runs in `wallet` now.
    pub async fn runs(&mut self, wallet: &Wallet) -> anyhow::Result<KeyRuns> {
        let mut used = BTreeSet::new();
        for vtxo in wallet.all_vtxos().await? {
            let id = vtxo.vtxo.id();
            let index = match self.known.get(&id) {
                Some(index) => *index,
                None => {
                    let index = wallet
                        .pubkey_keypair(&vtxo.vtxo.user_pubkey())
                        .await?
                        .map(|(index, _)| index);
                    self.known.insert(id, index);
                    index
                }
            };
            used.extend(index);
        }
        // Peeking reveals nothing: it's the index after the last revealed.
        let (_, revealed) = wallet.peek_next_keypair().await?;
        Ok(KeyRuns::new(&used, revealed))
    }
}

/// When `levels` rows are due: at most every [`LEVELS_INTERVAL`], and only
/// when something changed.
#[derive(Debug, Default)]
pub struct LevelsLog {
    last: Option<(u64, Value)>,
}

impl LevelsLog {
    pub fn due(&self, now: Timestamp) -> bool {
        self.last
            .as_ref()
            .is_none_or(|(at, _)| now.as_secs().saturating_sub(*at) >= LEVELS_INTERVAL)
    }

    /// Whether `levels` differ from the last written; if so, they're
    /// remembered as written.
    pub fn changed(&mut self, levels: &Value, now: Timestamp) -> bool {
        match &self.last {
            Some((_, last)) if last == levels => {
                self.last = Some((now.as_secs(), levels.clone()));
                false
            }
            _ => {
                self.last = Some((now.as_secs(), levels.clone()));
                true
            }
        }
    }
}

/// One row of the `events` table.
#[derive(Debug, Clone, PartialEq)]
pub struct EventRow {
    pub id: i64,
    pub at: u64,
    pub kind: String,
    pub request_id: Option<String>,
    pub detail: Value,
}

impl EventRow {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "at": self.at,
            "kind": self.kind,
            "request_id": self.request_id,
            "detail": self.detail,
        })
    }

    /// Leaves out what a viewer wrote: the text of a review edit (a name or
    /// a message).
    pub fn redact(&mut self) {
        if self.kind == "review"
            && let Some(value) = self.detail.get_mut("value")
        {
            *value = Value::String("(left out)".to_owned());
        }
    }
}

/// Reads the `events` rows of the ledger at `path` after row `after`, at or
/// after `since` (Unix seconds), of the given kinds (all if none), oldest
/// first. Opens it read-only, so it can run beside the service.
pub fn read_events(
    path: &Path,
    after: i64,
    since: u64,
    kinds: &[String],
) -> anyhow::Result<Vec<EventRow>> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening the ledger {}", path.display()))?;
    conn.busy_timeout(crate::ledger::BUSY_TIMEOUT)?;
    let mut statement = conn.prepare(
        "SELECT id, at, kind, request_id, detail FROM events
         WHERE id > ?1 AND at >= ?2 ORDER BY id",
    )?;
    let rows = statement.query_map(params![after, since], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, u64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    let mut events = Vec::new();
    for row in rows {
        let (id, at, kind, request_id, detail) = row?;
        if !kinds.is_empty() && !kinds.contains(&kind) {
            continue;
        }
        events.push(EventRow {
            id,
            at,
            kind,
            request_id,
            detail: serde_json::from_str(&detail).unwrap_or(Value::String(detail)),
        });
    }
    Ok(events)
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_TEXT) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn used(indices: &[u32]) -> BTreeSet<u32> {
        indices.iter().copied().collect()
    }

    #[test]
    fn key_runs() {
        // Nothing revealed.
        let runs = KeyRuns::new(&used(&[]), 0);
        assert_eq!((runs.trailing, runs.longest, runs.last_used), (0, 0, None));
        // Revealed, none used: one run of everything.
        let runs = KeyRuns::new(&used(&[]), 5);
        assert_eq!((runs.trailing, runs.longest), (5, 5));
        // 0 used, 1–3 unused, 4 used, 5–6 unused.
        let runs = KeyRuns::new(&used(&[0, 4]), 7);
        assert_eq!(
            runs,
            KeyRuns {
                revealed: 7,
                used: 2,
                last_used: Some(4),
                trailing: 2,
                longest: 3,
            }
        );
        // A run before the first used key counts.
        let runs = KeyRuns::new(&used(&[6]), 7);
        assert_eq!((runs.trailing, runs.longest), (0, 6));
        // An index beyond what's revealed is ignored.
        let runs = KeyRuns::new(&used(&[1, 9]), 3);
        assert_eq!((runs.used, runs.trailing, runs.longest), (1, 1, 1));
    }

    #[test]
    fn failures_repeat_once_per_interval() {
        let failures = Failures::default();
        let at = Timestamp::from_secs;
        assert!(failures.note("pool", "down", at(1_000)).is_some());
        assert!(failures.note("pool", "down", at(1_030)).is_none());
        assert!(failures.note("pool", "down", at(1_060)).is_none());
        // Another task is separate.
        assert!(failures.note("outbox", "down", at(1_060)).is_some());
        // A different error is written at once.
        let changed = failures.note("pool", "worse", at(1_090)).unwrap();
        assert_eq!(changed["repeats"], 0);
        // The same, after the interval, with the repeats in between.
        assert!(failures.note("pool", "worse", at(1_120)).is_none());
        let again = failures
            .note("pool", "worse", at(1_090 + REPEAT_FAILURE_AFTER))
            .unwrap();
        assert_eq!(again["repeats"], 1);
        // Once it succeeds, the next failure is written at once.
        failures.succeeded("pool");
        assert!(failures.note("pool", "worse", at(1_700)).is_some());
    }

    #[test]
    fn levels_only_when_due_and_changed() {
        let mut log = LevelsLog::default();
        let at = Timestamp::from_secs;
        assert!(log.due(at(0)));
        assert!(log.changed(&json!({ "free": 1 }), at(0)));
        assert!(!log.due(at(LEVELS_INTERVAL - 1)));
        assert!(log.due(at(LEVELS_INTERVAL)));
        assert!(!log.changed(&json!({ "free": 1 }), at(LEVELS_INTERVAL)));
        assert!(!log.due(at(LEVELS_INTERVAL + 1)));
        assert!(log.changed(&json!({ "free": 2 }), at(2 * LEVELS_INTERVAL)));
    }

    #[test]
    fn clips_long_text() {
        assert_eq!(clip("short"), "short");
        let long = "é".repeat(MAX_TEXT + 5);
        assert_eq!(clip(&long).chars().count(), MAX_TEXT + 1);
    }
}
