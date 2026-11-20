//! The overlay server's view of the ledger, on its own connection to the
//! same file: the cheers feed, read by cursor or time, and each alert
//! instance's queue (`browser-source.md` §5.4, §5.5, §6.4).
//!
//! An alert moves `queued` → `sent` → `handled` → `done`, or ends `skipped`
//! (the widget chose not to show it) or `expired` (not handled within the
//! alert age). A `sent` alert whose page went away goes back to `queued`
//! and is sent again; a `handled` one is never resent.

use std::path::Path;

use anyhow::Context;
use nostr::types::Timestamp;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use crate::ledger::{BUSY_TIMEOUT, secs};

/// The most feed entries one read returns.
pub const MAX_PAGE: u32 = 1_000;

pub struct Store {
    conn: Connection,
}

/// A page of the cheers feed.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    /// Cheer objects, oldest first, each with its `id`.
    pub cheers: Vec<Value>,
    /// The last entry's position (the newest position read if none).
    pub cursor: i64,
    /// More entries follow: read again from `cursor`.
    pub more: bool,
}

/// An alert to send.
#[derive(Debug, Clone, PartialEq)]
pub struct Alert {
    pub id: i64,
    pub seq: i64,
    pub replay: bool,
    pub suggest: String,
    pub cheer: Value,
}

/// How an alert that was shown, or not, ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// Shown (started, at least).
    Done,
    /// The widget chose not to show it.
    Skipped,
    /// Sent to open pages, none of which started it in time: not shown.
    Unanswered,
}

impl Store {
    /// Opens the ledger at `path`, which the service has already created
    /// (and migrated).
    pub fn open(path: &Path) -> anyhow::Result<Store> {
        let conn = Connection::open(path)
            .with_context(|| format!("opening the ledger {}", path.display()))?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        anyhow::ensure!(
            version >= 4,
            "the ledger has no overlay tables (version {version})"
        );
        Ok(Store { conn })
    }

    /// The newest feed position, entries and skips alike; 0 if none.
    pub fn last_seq(&self) -> anyhow::Result<i64> {
        Ok(self.conn.query_row(
            "SELECT coalesce(max(seq), 0) FROM overlay_feed",
            [],
            |row| row.get(0),
        )?)
    }

    /// Feed entries after position `after`, or credited at or after `since`
    /// (Unix seconds), at most `limit` (capped at [`MAX_PAGE`]).
    pub fn feed(&self, after: Option<i64>, since: Option<u64>, limit: u32) -> anyhow::Result<Page> {
        let limit = limit.clamp(1, MAX_PAGE);
        let mut statement = self.conn.prepare(
            "SELECT seq, cheer FROM overlay_feed
             WHERE state = 'entry' AND seq > ?1 AND json_extract(cheer, '$.at') >= ?2
             ORDER BY seq LIMIT ?3",
        )?;
        let rows = statement.query_map(
            params![after.unwrap_or(0), since.unwrap_or(0), limit + 1],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )?;
        let mut cheers = Vec::new();
        let mut cursor = after.unwrap_or(0);
        let mut more = false;
        for row in rows {
            let (seq, cheer) = row?;
            if cheers.len() == limit as usize {
                more = true;
                break;
            }
            cheers.push(with_id(seq, &cheer)?);
            cursor = seq;
        }
        if !more && cheers.is_empty() {
            cursor = cursor.max(self.last_seq()?);
        }
        Ok(Page {
            cheers,
            cursor,
            more,
        })
    }

    /// The newest `limit` feed entries (capped at [`MAX_PAGE`]), newest
    /// first, each with its `id`.
    pub fn latest(&self, limit: u32) -> anyhow::Result<Vec<Value>> {
        let mut statement = self.conn.prepare(
            "SELECT seq, cheer FROM overlay_feed WHERE state = 'entry'
             ORDER BY seq DESC LIMIT ?1",
        )?;
        let rows = statement.query_map(params![limit.clamp(1, MAX_PAGE)], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut cheers = Vec::new();
        for row in rows {
            let (seq, cheer) = row?;
            cheers.push(with_id(seq, &cheer)?);
        }
        Ok(cheers)
    }

    /// Makes sure `instance` has a queue. A new one starts at the end of
    /// the feed.
    pub fn register(&self, instance: &str) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO overlay_instances (instance, alert_seq)
             VALUES (?1, (SELECT coalesce(max(seq), 0) FROM overlay_feed))",
            params![instance],
        )?;
        Ok(())
    }

    /// Queues for `instance` the feed entries offered to alert widgets that
    /// entered the feed since it last looked, unless already past their
    /// alert age. Returns how many were queued.
    pub fn enqueue(&mut self, instance: &str, now: Timestamp) -> anyhow::Result<u32> {
        self.register(instance)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let from: i64 = tx.query_row(
            "SELECT alert_seq FROM overlay_instances WHERE instance = ?1",
            params![instance],
            |row| row.get(0),
        )?;
        let queued = tx.execute(
            "INSERT INTO overlay_alerts (instance, seq, replay, state, queued_at, expires_at)
             SELECT ?1, seq, 0, 'queued', ?3, alert_expires_at FROM overlay_feed
             WHERE seq > ?2 AND state = 'entry' AND offered AND alert_expires_at > ?3
             ORDER BY seq",
            params![instance, from, secs(now)],
        )?;
        tx.execute(
            "UPDATE overlay_instances
             SET alert_seq = (SELECT coalesce(max(seq), 0) FROM overlay_feed)
             WHERE instance = ?1",
            params![instance],
        )?;
        tx.commit()?;
        Ok(queued as u32)
    }

    /// Queues cheer `seq` for `instance` again, as a replay, for `age`
    /// seconds.
    pub fn replay(
        &self,
        instance: &str,
        seq: i64,
        now: Timestamp,
        age: u64,
    ) -> anyhow::Result<i64> {
        let found: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM overlay_feed WHERE seq = ?1 AND state = 'entry')",
            params![seq],
            |row| row.get(0),
        )?;
        anyhow::ensure!(found, "no cheer {seq} in the feed");
        self.conn.execute(
            "INSERT INTO overlay_alerts (instance, seq, replay, state, queued_at, expires_at)
             VALUES (?1, ?2, 1, 'queued', ?3, ?4)",
            params![instance, seq, secs(now), secs(now) + age as i64],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// After a restart: alerts that were on their way go back to the queue;
    /// alerts a page had started showing count as done, never resent.
    pub fn recover(&self, now: Timestamp) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE overlay_alerts SET state = 'queued' WHERE state = 'sent'",
            [],
        )?;
        self.conn.execute(
            "UPDATE overlay_alerts SET state = 'done', ended_at = ?1, reason = 'interrupted'
             WHERE state = 'handled'",
            params![secs(now)],
        )?;
        Ok(())
    }

    /// The next alert for `instance`, oldest first, after expiring queued
    /// ones past their age.
    pub fn next(&self, instance: &str, now: Timestamp) -> anyhow::Result<Option<Alert>> {
        self.conn.execute(
            "UPDATE overlay_alerts SET state = 'expired', ended_at = ?2
             WHERE instance = ?1 AND state = 'queued' AND expires_at <= ?2",
            params![instance, secs(now)],
        )?;
        let row = self
            .conn
            .query_row(
                "SELECT a.id, a.seq, a.replay, f.suggest, f.cheer
                 FROM overlay_alerts a JOIN overlay_feed f ON f.seq = a.seq
                 WHERE a.instance = ?1 AND a.state = 'queued'
                 ORDER BY a.id LIMIT 1",
                params![instance],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()?;
        row.map(|(id, seq, replay, suggest, cheer)| {
            Ok(Alert {
                id,
                seq,
                replay,
                suggest,
                cheer: with_id(seq, &cheer)?,
            })
        })
        .transpose()
    }

    /// How many alerts wait for `instance`, not counting expired ones.
    pub fn queued(&self, instance: &str, now: Timestamp) -> anyhow::Result<u32> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM overlay_alerts
             WHERE instance = ?1 AND state IN ('queued', 'sent') AND expires_at > ?2",
            params![instance, secs(now)],
            |row| row.get(0),
        )?)
    }

    /// How many of `instance`'s alerts went unanswered since `since`.
    pub fn unanswered(&self, instance: &str, since: Timestamp) -> anyhow::Result<u32> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM overlay_alerts
             WHERE instance = ?1 AND state = 'unanswered' AND ended_at >= ?2",
            params![instance, secs(since)],
            |row| row.get(0),
        )?)
    }

    pub fn sent(&self, id: i64, now: Timestamp) -> anyhow::Result<()> {
        self.set(id, "sent", &["queued"], "sent_at", now)
    }

    /// A page started showing it: it is never sent again.
    pub fn handled(&self, id: i64, now: Timestamp) -> anyhow::Result<()> {
        self.set(id, "handled", &["queued", "sent"], "handled_at", now)
    }

    /// The page went away before handling it: send it again.
    pub fn requeue(&self, id: i64) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE overlay_alerts SET state = 'queued' WHERE id = ?1 AND state = 'sent'",
            params![id],
        )?;
        Ok(())
    }

    pub fn end(
        &self,
        id: i64,
        ending: Ending,
        reason: Option<&str>,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        let state = match ending {
            Ending::Done => "done",
            Ending::Skipped => "skipped",
            Ending::Unanswered => "unanswered",
        };
        self.conn.execute(
            "UPDATE overlay_alerts SET state = ?2, ended_at = ?3, reason = ?4
             WHERE id = ?1 AND state IN ('queued', 'sent', 'handled')",
            params![id, state, secs(now), reason],
        )?;
        Ok(())
    }

    /// Ends every waiting alert of `instance` (the streamer cleared the
    /// queue). Returns how many.
    pub fn clear(&self, instance: &str, now: Timestamp) -> anyhow::Result<u32> {
        Ok(self.conn.execute(
            "UPDATE overlay_alerts SET state = 'skipped', ended_at = ?2, reason = 'cleared'
             WHERE instance = ?1 AND state IN ('queued', 'sent')",
            params![instance, secs(now)],
        )? as u32)
    }

    fn set(
        &self,
        id: i64,
        state: &str,
        from: &[&str],
        column: &str,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        let from = from
            .iter()
            .map(|state| format!("'{state}'"))
            .collect::<Vec<_>>()
            .join(", ");
        self.conn.execute(
            &format!(
                "UPDATE overlay_alerts SET state = ?2, {column} = ?3
                 WHERE id = ?1 AND state IN ({from})"
            ),
            params![id, state, secs(now)],
        )?;
        Ok(())
    }
}

/// A stored cheer with its `id`, its feed position.
fn with_id(seq: i64, cheer: &str) -> anyhow::Result<Value> {
    let mut cheer: Value = serde_json::from_str(cheer).context("a stored cheer")?;
    cheer["id"] = Value::String(format!("c_{seq}"));
    Ok(cheer)
}
