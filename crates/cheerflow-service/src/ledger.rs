//! The ledger: what the service has told viewers and what it has been paid,
//! in its own SQLite file next to Bark's database. The design, including why
//! each table exists, is `ledger-and-recovery.md` in the planning repository.

use std::path::Path;

use anyhow::{Context, bail};
use bitcoin::Network;
use bitcoin::bip32::Fingerprint;
use nostr::key::PublicKey;
use rusqlite::{Connection, OptionalExtension, params};

/// The schema this code writes. Stored in SQLite's `user_version`.
const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = "
-- Identity of this ledger, checked on every start.
CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- Every request answered with an invoice (pipeline step 13).
CREATE TABLE requests (
    request_id     TEXT PRIMARY KEY,
    received_at    INTEGER NOT NULL,
    rumor          TEXT NOT NULL,
    payer_pubkey   TEXT NOT NULL,
    reply_pubkey   TEXT NOT NULL,
    endpoint       TEXT NOT NULL,
    amount         TEXT NOT NULL,
    denomination   TEXT NOT NULL,
    state          TEXT NOT NULL CHECK (state IN ('open', 'paid', 'expired'))
);

CREATE TABLE invoices (
    request_id     TEXT PRIMARY KEY REFERENCES requests,
    rumor          TEXT NOT NULL,
    rumor_id       TEXT NOT NULL UNIQUE,
    sats           INTEGER NOT NULL CHECK (sats > 0),
    quote          TEXT,
    created_at     INTEGER NOT NULL,
    expires_at     INTEGER NOT NULL
);

-- Ark addresses known to be derived in Bark, and who holds them.
CREATE TABLE address_pool (
    key_index      INTEGER PRIMARY KEY,
    address        TEXT NOT NULL UNIQUE,
    state          TEXT NOT NULL CHECK (state IN ('free', 'assigned', 'retired')),
    derived_at     INTEGER NOT NULL
);

-- The payment methods offered to each request.
CREATE TABLE destinations (
    id             INTEGER PRIMARY KEY,
    request_id     TEXT NOT NULL REFERENCES requests,
    method         TEXT NOT NULL CHECK (method IN ('ark', 'lightning')),
    key_index      INTEGER REFERENCES address_pool,
    payment_hash   TEXT UNIQUE,
    bolt11         TEXT,
    state          TEXT NOT NULL CHECK (state IN
                       ('active', 'cancel_requested', 'cancelled', 'expired', 'paid')),
    updated_at     INTEGER NOT NULL,
    CHECK (method != 'ark'
        OR (key_index IS NOT NULL AND payment_hash IS NULL AND bolt11 IS NULL)),
    CHECK (method != 'lightning'
        OR (key_index IS NULL AND payment_hash IS NOT NULL AND bolt11 IS NOT NULL))
);
CREATE INDEX destinations_request ON destinations (request_id);
-- An address is offered to one request only, until recycling exists.
CREATE UNIQUE INDEX destinations_key_index ON destinations (key_index);

-- Every incoming Bark movement, attributed or not: the payment history that
-- consumers (Streamlabs, notifications, receipts) read.
CREATE TABLE payments (
    movement_id    INTEGER PRIMARY KEY,
    method         TEXT NOT NULL CHECK (method IN ('ark', 'lightning')),
    destination_id INTEGER REFERENCES destinations,
    sats           INTEGER NOT NULL,
    bark_status    TEXT NOT NULL CHECK (bark_status IN
                       ('pending', 'successful', 'failed', 'cancelled')),
    first_seen_at  INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL,
    movement       TEXT NOT NULL
);
CREATE INDEX payments_destination ON payments (destination_id);

-- Nostr replies to send at least once.
CREATE TABLE outbox (
    id             INTEGER PRIMARY KEY,
    kind           TEXT NOT NULL CHECK (kind IN ('reply')),
    request_id     TEXT NOT NULL REFERENCES requests,
    payload        TEXT NOT NULL,
    created_at     INTEGER NOT NULL,
    attempts       INTEGER NOT NULL DEFAULT 0,
    last_attempt   INTEGER,
    done_at        INTEGER
);
CREATE INDEX outbox_pending ON outbox (done_at) WHERE done_at IS NULL;

-- Append-only record of decisions.
CREATE TABLE events (
    id             INTEGER PRIMARY KEY,
    at             INTEGER NOT NULL,
    kind           TEXT NOT NULL,
    request_id     TEXT,
    detail         TEXT NOT NULL
);
";

/// What a ledger belongs to. A ledger opened with a different identity is
/// refused: paired with the wrong wallet, it would misattribute everything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub network: Network,
    /// The Bark wallet's fingerprint (`Wallet::fingerprint`).
    pub bark_fingerprint: Fingerprint,
    pub service_pubkey: PublicKey,
}

impl Identity {
    fn entries(&self) -> [(&'static str, String); 3] {
        [
            ("network", self.network.to_string()),
            ("bark_fingerprint", self.bark_fingerprint.to_string()),
            ("service_pubkey", self.service_pubkey.to_hex()),
        ]
    }
}

pub struct Ledger {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "read by the operations still to come")
    )]
    conn: Connection,
}

impl Ledger {
    /// Opens the ledger at `path`, creating it for `identity` if it doesn't
    /// exist. An existing ledger must have been created for the same identity.
    pub fn open(path: &Path, identity: &Identity) -> anyhow::Result<Ledger> {
        let conn = Connection::open(path)
            .with_context(|| format!("opening the ledger {}", path.display()))?;
        // As for Bark's database: only the owner may read it.
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ledger::init(conn, identity)
    }

    fn init(mut conn: Connection, identity: &Identity) -> anyhow::Result<Ledger> {
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.pragma_update(None, "journal_mode", "wal")?;
        // A reply goes out only after its request is committed (pipeline step
        // 13), so a commit must survive power loss, not just a crash.
        conn.pragma_update(None, "synchronous", "full")?;

        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match version {
            0 => {
                let tx = conn.transaction()?;
                tx.execute_batch(SCHEMA)?;
                for (key, value) in identity.entries() {
                    tx.execute(
                        "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                        params![key, value],
                    )?;
                }
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                tx.commit()?;
            }
            SCHEMA_VERSION => {
                for (key, expected) in identity.entries() {
                    let found: Option<String> = conn
                        .query_row(
                            "SELECT value FROM meta WHERE key = ?1",
                            params![key],
                            |row| row.get(0),
                        )
                        .optional()?;
                    match found {
                        Some(found) if found == expected => {}
                        Some(found) => bail!("the ledger belongs to {key} {found}, not {expected}"),
                        None => bail!("the ledger has no {key}"),
                    }
                }
            }
            other => {
                bail!("the ledger's schema version is {other}; this build knows {SCHEMA_VERSION}")
            }
        }
        Ok(Ledger { conn })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::str::FromStr;

    use super::*;

    /// A ledger file in a fresh temporary directory, removed on drop.
    struct TempLedger {
        dir: PathBuf,
    }

    impl TempLedger {
        fn new(name: &str) -> TempLedger {
            let dir = std::env::temp_dir()
                .join(format!("cheerflow-ledger-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempLedger { dir }
        }

        fn path(&self) -> PathBuf {
            self.dir.join("cheerflow.sqlite3")
        }
    }

    impl Drop for TempLedger {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn identity() -> Identity {
        Identity {
            network: Network::Regtest,
            bark_fingerprint: Fingerprint::from_str("0a1b2c3d").unwrap(),
            service_pubkey: PublicKey::from_hex(
                "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
            )
            .unwrap(),
        }
    }

    #[test]
    fn creates_then_reopens() {
        let temp = TempLedger::new("reopen");
        drop(Ledger::open(&temp.path(), &identity()).unwrap());
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        let version: i64 = ledger
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn only_the_owner_can_read_it() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempLedger::new("mode");
        Ledger::open(&temp.path(), &identity()).unwrap();
        let mode = std::fs::metadata(temp.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn refuses_another_identity() {
        let temp = TempLedger::new("identity");
        Ledger::open(&temp.path(), &identity()).unwrap();

        let others = [
            Identity {
                network: Network::Signet,
                ..identity()
            },
            Identity {
                bark_fingerprint: Fingerprint::from_str("deadbeef").unwrap(),
                ..identity()
            },
            Identity {
                service_pubkey: PublicKey::from_hex(
                    "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
                )
                .unwrap(),
                ..identity()
            },
        ];
        for other in others {
            assert!(Ledger::open(&temp.path(), &other).is_err(), "{other:?}");
        }
    }

    #[test]
    fn refuses_a_newer_schema() {
        let temp = TempLedger::new("newer");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        ledger
            .conn
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(ledger);
        assert!(Ledger::open(&temp.path(), &identity()).is_err());
    }

    #[test]
    fn destinations_must_match_their_method() {
        let temp = TempLedger::new("destinations");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        ledger
            .conn
            .execute_batch(
                "INSERT INTO requests VALUES ('r', 0, '{}', 'p', 'q', 'e', '5', 'USD', 'open');
                 INSERT INTO address_pool VALUES (7, 'tark1', 'assigned', 0);",
            )
            .unwrap();
        let insert = |method: &str,
                      key_index: Option<i64>,
                      hash: Option<&str>,
                      bolt11: Option<&str>| {
            ledger.conn.execute(
                "INSERT INTO destinations (request_id, method, key_index, payment_hash, bolt11, state, updated_at)
                 VALUES ('r', ?1, ?2, ?3, ?4, 'active', 0)",
                params![method, key_index, hash, bolt11],
            )
        };
        assert!(insert("ark", None, None, None).is_err());
        assert!(insert("ark", Some(7), Some("h"), None).is_err());
        assert!(insert("lightning", None, Some("h"), None).is_err());
        assert!(insert("lightning", Some(7), Some("h"), Some("lnbcrt1")).is_err());
        assert!(
            insert("ark", Some(8), None, None).is_err(),
            "not in the pool"
        );
        insert("ark", Some(7), None, None).unwrap();
        assert!(
            insert("ark", Some(7), None, None).is_err(),
            "assigned twice"
        );
        insert("lightning", None, Some("h"), Some("lnbcrt1")).unwrap();
    }
}
