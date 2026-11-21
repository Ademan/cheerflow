//! Widget instances (`browser-source.md` §3.2, §4.4): a widget type, a
//! name, a token for its OBS URL, and its settings, in the ledger's
//! `overlay_instances` (schema version 10). Each call opens its own
//! connection, so instances added by another process (`cheerflow overlay`
//! while `serve` runs) are seen at once, and a revision check holds across
//! processes.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use bitcoin::hashes::hex::DisplayHex;
use nostr::types::Timestamp;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use serde_json::Value;

use crate::ledger::{BUSY_TIMEOUT, secs};
use crate::startup::LEDGER_FILE;

/// The most a settings object may take, serialized (also a `CHECK` in the
/// schema).
pub const MAX_SETTINGS: usize = 256 * 1024;

/// An instance as stored.
#[derive(Debug, Clone, PartialEq)]
pub struct Instance {
    /// Short, random and URL-safe.
    pub id: String,
    pub name: String,
    /// The widget type's id, e.g. `cheerflow.alert`.
    pub widget: String,
    /// The secret in its OBS URL.
    pub token: String,
    /// The widget's settings, opaque to the server.
    pub settings: Value,
    /// Bumped on every save.
    pub revision: u64,
    /// The widget version that last saved the settings, if any has.
    pub widget_version: Option<String>,
    /// CSS the shell passes to the widget, for streamers' own tweaks
    /// (`browser-source.md` §8.3).
    pub custom_css: String,
}

/// Why saving settings failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveError {
    /// Another window saved since `revision` was read.
    Conflict {
        revision: u64,
    },
    Invalid(String),
}

/// The instances in one data directory's ledger.
#[derive(Debug, Clone)]
pub struct Instances {
    ledger: PathBuf,
}

const COLUMNS: &str = "id, name, widget, token, settings, revision, widget_version, custom_css";

fn instance(row: &Row) -> rusqlite::Result<(Instance, String)> {
    Ok((
        Instance {
            id: row.get(0)?,
            name: row.get(1)?,
            widget: row.get(2)?,
            token: row.get(3)?,
            settings: Value::Null,
            revision: row.get(5)?,
            widget_version: row.get(6)?,
            custom_css: row.get(7)?,
        },
        row.get(4)?,
    ))
}

fn parsed((mut instance, settings): (Instance, String)) -> anyhow::Result<Instance> {
    instance.settings = serde_json::from_str(&settings)
        .with_context(|| format!("the settings of overlay instance {}", instance.id))?;
    Ok(instance)
}

impl Instances {
    pub fn new(datadir: &Path) -> Instances {
        Instances {
            ledger: datadir.join(LEDGER_FILE),
        }
    }

    /// The ledger, if the service has created it: until then there are no
    /// instances.
    fn open(&self) -> anyhow::Result<Option<Connection>> {
        if !self.ledger.exists() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            &self.ledger,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening the ledger {}", self.ledger.display()))?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        anyhow::ensure!(
            version >= 10,
            "the ledger has no overlay instances (version {version}); start the service once"
        );
        Ok(Some(conn))
    }

    fn conn(&self) -> anyhow::Result<Connection> {
        self.open()?
            .context("no ledger yet: start the service once to create it")
    }

    pub fn list(&self) -> anyhow::Result<Vec<Instance>> {
        let Some(conn) = self.open()? else {
            return Ok(Vec::new());
        };
        let mut statement = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM overlay_instances ORDER BY name, id"
        ))?;
        let rows = statement.query_map([], instance)?;
        rows.map(|row| parsed(row?)).collect()
    }

    /// The instance `id`, if there is one.
    pub fn get(&self, id: &str) -> anyhow::Result<Option<Instance>> {
        let Some(conn) = self.open()? else {
            return Ok(None);
        };
        get(&conn, id)
    }

    /// Creates an instance of `widget` named `name`, with `settings` to
    /// start from. Its alert queue starts at the end of the feed.
    pub fn create(&self, widget: &str, name: &str, settings: Value) -> anyhow::Result<Instance> {
        let conn = self.conn()?;
        let id = random(6);
        conn.execute(
            "INSERT INTO overlay_instances
                 (id, name, widget, token, settings, created_at, alert_seq)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6,
                     (SELECT coalesce(max(seq), 0) FROM overlay_feed))",
            params![
                id,
                name,
                widget,
                random(16),
                settings.to_string(),
                secs(Timestamp::now())
            ],
        )?;
        get(&conn, &id)?.context("the instance just created")
    }

    /// Replaces `id`'s settings, saved by `widget_version` of its widget, if
    /// `revision` is still current.
    pub fn save_settings(
        &self,
        id: &str,
        settings: Value,
        revision: u64,
        widget_version: Option<&str>,
    ) -> anyhow::Result<Result<Instance, SaveError>> {
        if !settings.is_object() {
            return Ok(Err(SaveError::Invalid(
                "settings must be a JSON object".into(),
            )));
        }
        let text = settings.to_string();
        if text.len() > MAX_SETTINGS {
            return Ok(Err(SaveError::Invalid("settings are too large".into())));
        }
        let conn = self.conn()?;
        let saved = conn.execute(
            "UPDATE overlay_instances
             SET settings = ?2, revision = revision + 1, widget_version = ?4
             WHERE id = ?1 AND revision = ?3",
            params![id, text, revision, widget_version],
        )?;
        let Some(instance) = get(&conn, id)? else {
            bail!("no instance {id}");
        };
        if saved == 0 {
            return Ok(Err(SaveError::Conflict {
                revision: instance.revision,
            }));
        }
        Ok(Ok(instance))
    }

    /// Gives `id` a new token: its old URL stops working.
    pub fn rotate(&self, id: &str) -> anyhow::Result<Instance> {
        self.update(id, "token", &random(16))
    }

    pub fn set_custom_css(&self, id: &str, css: &str) -> anyhow::Result<Instance> {
        self.update(id, "custom_css", css)
    }

    fn update(&self, id: &str, column: &str, value: &str) -> anyhow::Result<Instance> {
        let conn = self.conn()?;
        let changed = conn.execute(
            &format!("UPDATE overlay_instances SET {column} = ?2 WHERE id = ?1"),
            params![id, value],
        )?;
        anyhow::ensure!(changed == 1, "no instance {id}");
        get(&conn, id)?.with_context(|| format!("no instance {id}"))
    }

    /// Removes `id`, and its alert queue with it.
    pub fn remove(&self, id: &str) -> anyhow::Result<()> {
        let changed = self
            .conn()?
            .execute("DELETE FROM overlay_instances WHERE id = ?1", params![id])?;
        anyhow::ensure!(changed == 1, "no instance {id}");
        Ok(())
    }
}

fn get(conn: &Connection, id: &str) -> anyhow::Result<Option<Instance>> {
    if !valid_id(id) {
        return Ok(None);
    }
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM overlay_instances WHERE id = ?1"),
        params![id],
        instance,
    )
    .optional()?
    .map(parsed)
    .transpose()
}

/// Ids are what [`random`] makes: lower-case hex.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// `bytes` (at most 32) random bytes, in hex, from the OS's generator
/// (through a fresh secret key).
pub fn random(bytes: usize) -> String {
    let secret = nostr::key::Keys::generate().secret_key().to_secret_bytes();
    secret[..bytes.min(32)].to_lower_hex_string()
}

/// Compares secrets without leaking, through timing, how much matched.
pub fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

#[cfg(test)]
pub(crate) mod tests {
    use std::str::FromStr;

    use bitcoin::Network;
    use bitcoin::bip32::Fingerprint;
    use nostr::key::PublicKey;
    use serde_json::json;

    use super::*;
    use crate::ledger::{Identity, Ledger};

    /// A data directory with a ledger in it.
    pub(crate) fn datadir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("cheerflow-instances-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let identity = Identity {
            network: Network::Regtest,
            bark_fingerprint: Fingerprint::from_str("0a1b2c3d").unwrap(),
            service_pubkey: PublicKey::from_hex(
                "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
            )
            .unwrap(),
        };
        drop(Ledger::open(&dir.join(LEDGER_FILE), &identity).unwrap());
        dir
    }

    #[test]
    fn none_before_the_ledger_exists() {
        let dir =
            std::env::temp_dir().join(format!("cheerflow-instances-none-{}", std::process::id()));
        let instances = Instances::new(&dir);
        assert!(instances.list().unwrap().is_empty());
        assert_eq!(instances.get("ab").unwrap(), None);
        assert!(instances.create("cheerflow.alert", "A", json!({})).is_err());
        assert!(!dir.join(LEDGER_FILE).exists(), "not created");
    }

    #[test]
    fn creates_lists_saves_and_removes() {
        let dir = datadir("crud");
        let instances = Instances::new(&dir);
        assert!(instances.list().unwrap().is_empty());
        let made = instances
            .create("cheerflow.alert", "Big alerts", json!({ "duration": 8 }))
            .unwrap();
        assert_eq!(made.token.len(), 32);
        assert_eq!(made.widget_version, None);
        assert_eq!(instances.get(&made.id).unwrap().unwrap(), made);
        assert_eq!(instances.list().unwrap(), std::slice::from_ref(&made));

        let saved = instances
            .save_settings(&made.id, json!({ "duration": 5 }), 0, Some("1.2.0"))
            .unwrap()
            .unwrap();
        assert_eq!(saved.revision, 1);
        assert_eq!(saved.settings, json!({ "duration": 5 }));
        assert_eq!(saved.widget_version.as_deref(), Some("1.2.0"));
        assert_eq!(
            instances
                .save_settings(&made.id, json!({ "duration": 6 }), 0, None)
                .unwrap(),
            Err(SaveError::Conflict { revision: 1 })
        );
        assert!(matches!(
            instances
                .save_settings(&made.id, json!([1]), 1, None)
                .unwrap(),
            Err(SaveError::Invalid(_))
        ));
        let huge = json!({ "x": "a".repeat(MAX_SETTINGS) });
        assert!(matches!(
            instances.save_settings(&made.id, huge, 1, None).unwrap(),
            Err(SaveError::Invalid(_))
        ));

        let rotated = instances.rotate(&made.id).unwrap();
        assert_ne!(rotated.token, made.token);
        let styled = instances.set_custom_css(&made.id, "body {}").unwrap();
        assert_eq!(styled.custom_css, "body {}");
        instances.remove(&made.id).unwrap();
        assert_eq!(instances.get(&made.id).unwrap(), None);
        assert!(instances.remove(&made.id).is_err());
        assert!(instances.rotate(&made.id).is_err());
        // Not an id.
        assert_eq!(instances.get("../x").unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secrets_compare_exactly() {
        assert!(same_secret("abc", "abc"));
        assert!(!same_secret("abc", "abd"));
        assert!(!same_secret("abc", "ab"));
    }
}
