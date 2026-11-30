//! The overlay server's view of the ledger, on its own connection to the
//! same file (`browser-source.md` §5.4, §5.5, §6.4): the cheers feed, read
//! by cursor or time as the latest version of each cheer; the shown record,
//! which OBS pages write as they start showing something and catch up from;
//! and the streamer's lasting commands and alert state.

use std::path::Path;

use anyhow::Context;
use nostr::types::Timestamp;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::ledger::{BUSY_TIMEOUT, StreamSession, secs};

/// The most cheers one read returns.
pub const MAX_PAGE: u32 = 1_000;

/// The longest key a widget may record.
pub const MAX_KEY: usize = 200;

pub struct Store {
    conn: Connection,
}

/// A page of the cheers feed.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    /// The latest version of each cheer, in the order those were written.
    pub cheers: Vec<Value>,
    /// Each one's feed position.
    pub positions: Vec<i64>,
    /// The last one's position (the newest position read if none).
    pub cursor: i64,
    /// More follow: read again from `cursor`.
    pub more: bool,
}

/// What the shown record holds for a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub key: String,
    /// The payment it depended on.
    pub seq: i64,
    /// When it fell due.
    pub at: u64,
    pub cheer: Option<String>,
}

/// A cheer the streamer asked to show (`browser-source.md` §5.4.3).
#[derive(Debug, Clone, PartialEq)]
pub struct Show {
    pub id: i64,
    pub issued_at: u64,
    /// The cheer's latest version.
    pub cheer: Value,
}

/// An instance's alerts, as the streamer left them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AlertState {
    pub paused: bool,
    /// Nothing due at or before this alerts.
    pub cleared_at: Option<u64>,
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
            version >= 11,
            "the ledger has no versioned cheers (version {version})"
        );
        Ok(Store { conn })
    }

    /// The last `limit` stream sessions, newest first.
    pub fn sessions(&self, limit: u32) -> anyhow::Result<Vec<StreamSession>> {
        crate::ledger::sessions(&self.conn, limit)
    }

    /// The newest feed position; 0 if none.
    pub fn last_seq(&self) -> anyhow::Result<i64> {
        Ok(self.conn.query_row(
            "SELECT coalesce(max(seq), 0) FROM overlay_cheers",
            [],
            |row| row.get(0),
        )?)
    }

    /// The latest version of each cheer written after position `after`,
    /// whose latest payment was at or after `since` (Unix seconds), at most
    /// `limit` (capped at [`MAX_PAGE`]), in the order they were written.
    pub fn feed(&self, after: Option<i64>, since: Option<u64>, limit: u32) -> anyhow::Result<Page> {
        let limit = limit.clamp(1, MAX_PAGE);
        let mut statement = self.conn.prepare(
            "SELECT o.seq, o.cheer FROM overlay_cheers o
             WHERE o.seq > ?1 AND o.last_paid_at >= ?2
               AND o.seq = (SELECT max(seq) FROM overlay_cheers WHERE request_id = o.request_id)
             ORDER BY o.seq LIMIT ?3",
        )?;
        let rows = statement.query_map(
            params![after.unwrap_or(0), since.unwrap_or(0), limit + 1],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )?;
        let mut cheers = Vec::new();
        let mut positions = Vec::new();
        let mut cursor = after.unwrap_or(0);
        let mut more = false;
        for row in rows {
            let (seq, cheer) = row?;
            if cheers.len() == limit as usize {
                more = true;
                break;
            }
            cheers.push(parse(&cheer)?);
            positions.push(seq);
            cursor = seq;
        }
        if !more {
            cursor = cursor.max(self.last_seq()?);
        }
        Ok(Page {
            cheers,
            positions,
            cursor,
            more,
        })
    }

    /// The `limit` cheers (capped at [`MAX_PAGE`]) changed most recently,
    /// newest first, each its latest version.
    pub fn latest(&self, limit: u32) -> anyhow::Result<Vec<Value>> {
        let mut statement = self.conn.prepare(
            "SELECT o.cheer FROM overlay_cheers o
             WHERE o.seq = (SELECT max(seq) FROM overlay_cheers WHERE request_id = o.request_id)
             ORDER BY o.seq DESC LIMIT ?1",
        )?;
        let rows = statement.query_map(params![limit.clamp(1, MAX_PAGE)], |row| {
            row.get::<_, String>(0)
        })?;
        rows.map(|row| parse(&row?)).collect()
    }

    /// The latest version of cheer `id`, if there is one.
    pub fn cheer(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let cheer: Option<String> = self
            .conn
            .query_row(
                "SELECT cheer FROM overlay_cheers WHERE cheer_id = ?1 ORDER BY seq DESC LIMIT 1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        cheer.map(|cheer| parse(&cheer)).transpose()
    }

    /// Records that an OBS page of `instance` started showing `key`,
    /// keeping the highest `seq` for the key.
    pub fn record_shown(&self, instance: &str, shown: &Shown) -> anyhow::Result<()> {
        anyhow::ensure!(
            (1..=MAX_KEY).contains(&shown.key.len()),
            "a key of 1 to {MAX_KEY} bytes"
        );
        self.conn.execute(
            "INSERT INTO overlay_shown (instance, key, seq, at, cheer) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (instance, key) DO UPDATE
                 SET seq = excluded.seq, at = excluded.at, cheer = excluded.cheer
                 WHERE excluded.seq > overlay_shown.seq",
            params![instance, shown.key, shown.seq, shown.at, shown.cheer],
        )?;
        Ok(())
    }

    /// `instance`'s shown record, after pruning what fell due more than
    /// `age` seconds before `now`.
    pub fn shown(&self, instance: &str, now: Timestamp, age: u64) -> anyhow::Result<Vec<Shown>> {
        let oldest = secs(now) - age as i64;
        self.conn
            .execute("DELETE FROM overlay_shown WHERE at < ?1", params![oldest])?;
        let mut statement = self.conn.prepare(
            "SELECT key, seq, at, cheer FROM overlay_shown WHERE instance = ?1 ORDER BY at",
        )?;
        let rows = statement.query_map(params![instance], |row| {
            Ok(Shown {
                key: row.get(0)?,
                seq: row.get(1)?,
                at: row.get(2)?,
                cheer: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Asks `instance` to show cheer `cheer_id`.
    pub fn add_show(&self, instance: &str, cheer_id: &str, now: Timestamp) -> anyhow::Result<Show> {
        let cheer = self
            .cheer(cheer_id)?
            .with_context(|| format!("no cheer {cheer_id}"))?;
        self.conn.execute(
            "INSERT INTO overlay_commands (instance, kind, cheer_id, issued_at)
             VALUES (?1, 'show', ?2, ?3)",
            params![instance, cheer_id, secs(now)],
        )?;
        Ok(Show {
            id: self.conn.last_insert_rowid(),
            issued_at: now.as_secs(),
            cheer,
        })
    }

    /// The shows `instance` was asked for within `age` seconds of `now`,
    /// oldest first, each with its cheer's latest version.
    pub fn shows(&self, instance: &str, now: Timestamp, age: u64) -> anyhow::Result<Vec<Show>> {
        let oldest = secs(now) - age as i64;
        self.conn.execute(
            "DELETE FROM overlay_commands WHERE issued_at < ?1",
            params![oldest],
        )?;
        let mut statement = self.conn.prepare(
            "SELECT id, issued_at, cheer_id FROM overlay_commands
             WHERE instance = ?1 AND kind = 'show' ORDER BY id",
        )?;
        let rows: Vec<(i64, u64, String)> = statement
            .query_map(params![instance], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<Result<_, _>>()?;
        let mut shows = Vec::new();
        for (id, issued_at, cheer_id) in rows {
            if let Some(cheer) = self.cheer(&cheer_id)? {
                shows.push(Show {
                    id,
                    issued_at,
                    cheer,
                });
            }
        }
        Ok(shows)
    }

    /// How the streamer left `instance`'s alerts.
    pub fn alert_state(&self, instance: &str) -> anyhow::Result<AlertState> {
        Ok(self
            .conn
            .query_row(
                "SELECT alerts_paused, cleared_at FROM overlay_instances WHERE id = ?1",
                params![instance],
                |row| {
                    Ok(AlertState {
                        paused: row.get(0)?,
                        cleared_at: row.get(1)?,
                    })
                },
            )
            .optional()?
            .unwrap_or_default())
    }

    /// Pauses or resumes `instance`'s alerts.
    pub fn set_paused(&self, instance: &str, paused: bool) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE overlay_instances SET alerts_paused = ?2 WHERE id = ?1",
            params![instance, paused],
        )?;
        Ok(())
    }

    /// Drops everything due for `instance` and not yet started: nothing
    /// due at or before `now` alerts, and its waiting shows go.
    pub fn clear(&self, instance: &str, now: Timestamp) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE overlay_instances SET cleared_at = ?2 WHERE id = ?1",
            params![instance, secs(now)],
        )?;
        self.conn.execute(
            "DELETE FROM overlay_commands WHERE instance = ?1 AND issued_at <= ?2",
            params![instance, secs(now)],
        )?;
        Ok(())
    }
}

fn parse(cheer: &str) -> anyhow::Result<Value> {
    serde_json::from_str(cheer).context("a stored cheer")
}
