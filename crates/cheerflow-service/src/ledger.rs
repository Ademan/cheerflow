//! The ledger: what the service has told viewers and what it has been paid,
//! in its own SQLite file next to Bark's database. The design, including why
//! each table exists, is `ledger-and-recovery.md` in the planning repository.

use std::path::Path;

use anyhow::{Context, bail};
use bitcoin::Network;
use bitcoin::bip32::Fingerprint;
use cheerflow_proto::amount::{Amount, Denomination, Sats};
use cheerflow_proto::currency::Currency;
use cheerflow_proto::endpoint::VtxoLimits;
use cheerflow_proto::method::Method;
use cheerflow_proto::receipt::{Payment, ReceiptStatus};
use cheerflow_proto::reply::{Quote, Reply, ReplyBody};
use cheerflow_proto::request::ReceivedRequest;
use nostr::event::{EventId, UnsignedEvent};
use nostr::key::PublicKey;
use nostr::nips::nip01::Coordinate;
use nostr::types::{RelayUrl, Timestamp};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;

use crate::credit::{self, Tally};
use crate::delivery::streamlabs::{self, Decision};
use crate::delivery::{self, Undelivered};
use crate::instrument::Admission;

/// The schema this code writes. Stored in SQLite's `user_version`.
const SCHEMA_VERSION: i64 = 19;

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
    -- The Ark VTXO limits of the endpoint the request named, in sats; NULL
    -- max_vtxos: no cap.
    min_vtxo       INTEGER NOT NULL,
    max_vtxos      INTEGER CHECK (max_vtxos > 0),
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
    -- The `min` this method's payments must reach, in sats, fixed when the
    -- request is invoiced.
    min_sats       INTEGER NOT NULL DEFAULT 0,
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

-- `payments` and `vtxos`: schema version 13 (PAYMENTS).

-- How each attributed payment counted toward its request
-- (`cheerflow-wallet.md` §3.9): one row per Lightning payment or Ark VTXO,
-- decided once, in the order they arrived. Receipts and Streamlabs read it.
CREATE TABLE credits (
    id             INTEGER PRIMARY KEY,
    request_id     TEXT NOT NULL REFERENCES requests,
    method         TEXT NOT NULL CHECK (method IN ('ark', 'lightning')),
    -- The payment hash, or the VTXO's outpoint.
    payment_id     TEXT NOT NULL UNIQUE,
    sats           INTEGER NOT NULL,
    counted        INTEGER NOT NULL CHECK (counted IN (0, 1)),
    -- The request's counted total and status after this payment.
    total_sats     INTEGER NOT NULL,
    status         TEXT NOT NULL CHECK (status IN ('below_min', 'accepted')),
    -- This payment first met `min`: the cheer is delivered, with its message.
    alert          INTEGER NOT NULL CHECK (alert IN (0, 1)),
    -- What the request is credited as after this payment, in its own
    -- denomination; NULL if out of range.
    credited       TEXT,
    credited_at    INTEGER NOT NULL
);
CREATE INDEX credits_request ON credits (request_id);

-- Nostr replies to send at least once: invoices and errors ('reply'), and
-- payment acknowledgements.
CREATE TABLE outbox (
    id             INTEGER PRIMARY KEY,
    kind           TEXT NOT NULL CHECK (kind IN ('reply', 'acknowledgement')),
    request_id     TEXT NOT NULL REFERENCES requests,
    -- The credit an acknowledgement is for.
    credit_id      INTEGER UNIQUE REFERENCES credits,
    -- An acknowledgement's rumor, with its signed receipt, stored when first
    -- built so every resend is the same. NULL until then, and for replies,
    -- whose rumor is the invoice's.
    rumor          TEXT,
    payload        TEXT NOT NULL,
    created_at     INTEGER NOT NULL,
    attempts       INTEGER NOT NULL DEFAULT 0,
    last_attempt   INTEGER,
    done_at        INTEGER,
    CHECK ((kind = 'acknowledgement') = (credit_id IS NOT NULL)),
    CHECK (kind = 'acknowledgement' OR rumor IS NULL)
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

/// Schema version 2: what each credit became on a sink, such as
/// Streamlabs (`cheerflow-wallet.md` §3.10.2, `phase-c-findings.md` C10).
const DELIVERIES: &str = "
-- One row per credit and sink, once decided: posted (with everything the
-- post sends, fixed when prepared) or skipped. A credit with no row is
-- undecided, e.g. below min while its request can still reach it.
CREATE TABLE deliveries (
    id             INTEGER PRIMARY KEY,
    credit_id      INTEGER NOT NULL REFERENCES credits,
    sink           TEXT NOT NULL,
    request_id     TEXT NOT NULL REFERENCES requests,
    state          TEXT NOT NULL CHECK (state IN
                       ('pending', 'posting', 'posted', 'failed', 'review', 'skipped')),
    -- Why it was skipped, or why it alerts or doesn't.
    reason         TEXT NOT NULL,
    name           TEXT,
    message        TEXT,
    identifier     TEXT,
    currency       TEXT,
    -- In minor units of `currency`, and as Streamlabs takes it (\"5.00\").
    amount_minor   INTEGER CHECK (amount_minor > 0),
    amount         TEXT,
    -- The request's counted sats this donation covers.
    sats           INTEGER,
    alert          INTEGER CHECK (alert IN (0, 1)),
    -- The rate the sats were converted at, as in `invoices.quote`; NULL when
    -- the amount is the request's own credited fiat.
    quote          TEXT,
    prepared_at    INTEGER NOT NULL,
    -- The `created_at` sent with the post, to find it again after an
    -- ambiguous failure.
    sent_created_at INTEGER,
    attempts       INTEGER NOT NULL DEFAULT 0,
    last_attempt   INTEGER,
    last_error     TEXT,
    -- The sink's id for the donation, once known.
    remote_id      TEXT,
    posted_at      INTEGER,
    -- When it was found still unposted an hour after it was prepared: in the
    -- review queue (cheerflow-wallet.md §3.17), while retries continue.
    stuck_since    INTEGER,
    UNIQUE (sink, credit_id),
    CHECK ((state = 'skipped') = (amount_minor IS NULL)),
    CHECK (state = 'skipped' OR (name IS NOT NULL AND message IS NOT NULL
        AND identifier IS NOT NULL AND currency IS NOT NULL AND amount IS NOT NULL
        AND sats IS NOT NULL AND alert IS NOT NULL))
);
CREATE INDEX deliveries_request ON deliveries (request_id, sink);
CREATE INDEX deliveries_open ON deliveries (sink, state)
    WHERE state IN ('pending', 'posting');
";

/// Schema version 3: deliveries can be stuck.
const STUCK: &str = "ALTER TABLE deliveries ADD COLUMN stuck_since INTEGER;";

/// Schema version 4: the overlay's cheers feed (`browser-source.md` §5.3,
/// §6.4). Its instances and their alert queues are version 10's.
const OVERLAY: &str = "
-- What each credit became on the overlay: one row per credit, once decided.
-- Entries are the cheers feed, in `seq` order: the order they entered it,
-- never reused, so a later entry always has a later cursor.
CREATE TABLE overlay_feed (
    seq            INTEGER PRIMARY KEY AUTOINCREMENT,
    credit_id      INTEGER NOT NULL UNIQUE REFERENCES credits,
    request_id     TEXT NOT NULL REFERENCES requests,
    state          TEXT NOT NULL CHECK (state IN ('entry', 'skipped')),
    reason         TEXT NOT NULL,
    -- The request's counted sats this entry covers.
    sats           INTEGER,
    -- The share of the request's credited amount this entry covers, in minor
    -- units of the requested currency; NULL for BTC requests.
    credited_minor INTEGER,
    -- The service's suggestion, and whether alert widgets are offered it
    -- (the request was fresh when it entered the feed) and until when.
    suggest        TEXT CHECK (suggest IN ('alert', 'name_only', 'none')),
    offered        INTEGER CHECK (offered IN (0, 1)),
    alert_expires_at INTEGER,
    -- The cheer object as widgets get it, without its id, JSON.
    cheer          TEXT,
    decided_at     INTEGER NOT NULL,
    CHECK ((state = 'entry') = (cheer IS NOT NULL))
);
CREATE INDEX overlay_feed_request ON overlay_feed (request_id);

";

/// Schema version 10: widget instances (`browser-source.md` §3.2, §4.4),
/// which were one JSON file each in `overlay/instances/`, and each one's
/// alert queue (§5.4), now tied to it. A version 4 to 9 ledger's queues are
/// dropped, not carried over: before 0.1.0 there's nothing to upgrade, and
/// the instance files aren't imported.
const OVERLAY_INSTANCES: &str = "
-- An instance of a widget type: a name, the token in its OBS URL, and the
-- widget's settings. Widget types are files (overlay/widgets/), so `widget`
-- names one without a foreign key: an instance of a removed type is broken
-- until it's removed.
CREATE TABLE overlay_instances (
    -- Short, random, lower-case hex.
    id             TEXT PRIMARY KEY,
    name           TEXT NOT NULL,
    -- The widget type's id, e.g. 'cheerflow.alert'.
    widget         TEXT NOT NULL,
    -- The secret in its OBS URL.
    token          TEXT NOT NULL UNIQUE,
    -- The widget's settings, opaque to the server: a JSON object.
    settings       TEXT NOT NULL CHECK (json_valid(settings)
                       AND json_type(settings) = 'object'
                       AND length(settings) <= 262144),
    -- Bumped on every save; a save from a stale revision is refused.
    revision       INTEGER NOT NULL DEFAULT 0 CHECK (revision >= 0),
    -- The widget version that last saved the settings; NULL until a save.
    widget_version TEXT,
    -- The streamer's own CSS, passed to the widget (§8.3).
    custom_css     TEXT NOT NULL DEFAULT '',
    created_at     INTEGER NOT NULL,
    -- How far its alert queue has taken entries from the feed. A new
    -- instance starts at the end, so it doesn't replay history.
    alert_seq      INTEGER NOT NULL
);

-- Each alert instance's queue: feed entries offered to it, and replays.
CREATE TABLE overlay_alerts (
    id             INTEGER PRIMARY KEY,
    instance       TEXT NOT NULL REFERENCES overlay_instances ON DELETE CASCADE,
    seq            INTEGER NOT NULL REFERENCES overlay_feed,
    replay         INTEGER NOT NULL CHECK (replay IN (0, 1)),
    -- queued: waiting; sent: on its way to a page, not yet handled;
    -- handled: a page started showing it, never resent; then done, skipped
    -- (the widget chose not to show it), expired (too old to show before a
    -- page took it) or unanswered (sent to open pages, none started it in
    -- the widget's time: not shown, not resent; the streamer can replay it).
    state          TEXT NOT NULL CHECK (state IN
                       ('queued', 'sent', 'handled', 'done', 'skipped', 'expired',
                        'unanswered')),
    queued_at      INTEGER NOT NULL,
    expires_at     INTEGER NOT NULL,
    sent_at        INTEGER,
    handled_at     INTEGER,
    ended_at       INTEGER,
    reason         TEXT
);
CREATE INDEX overlay_alerts_open ON overlay_alerts (instance, state)
    WHERE state IN ('queued', 'sent', 'handled');

";

/// Schema version 5: what the streamer decided in the review queue
/// (`cheerflow-wallet.md` §3.17). An unmatched payment is `attached` (its
/// `destination_id` is then the request's Ark destination) or `kept`
/// undelivered; a refused or stuck delivery is `marked_posted` (the streamer
/// found it on the sink) or `dropped` (not to be posted).
///
/// `payments` has had its own `review` and `reviewed_at` since version 13.
const REVIEW: &str = "
ALTER TABLE deliveries ADD COLUMN review TEXT CHECK (review IN ('marked_posted', 'dropped'));
ALTER TABLE deliveries ADD COLUMN reviewed_at INTEGER;
";

/// Schema version 6: the relays a request's replies go to, as rows rather
/// than JSON in each outbox row. They are the endpoint's relays when the
/// request arrived, the same for every reply to it.
const REQUEST_RELAYS: &str = "
CREATE TABLE request_relays (
    request_id     TEXT NOT NULL REFERENCES requests,
    url            TEXT NOT NULL,
    PRIMARY KEY (request_id, url)
);
INSERT OR IGNORE INTO request_relays (request_id, url)
    SELECT o.request_id, j.value
    FROM outbox o, json_each(o.payload, '$.relays') j
    WHERE o.kind = 'reply'
    ORDER BY o.id, j.key;
ALTER TABLE outbox DROP COLUMN payload;
";

/// Schema version 7: the endpoints' settings (`crate::endpoints`), kept so
/// a run without flags publishes the same endpoint, and every relay an
/// endpoint has been published to, so a changed endpoint still reaches the
/// relays that old links name.
const ENDPOINTS: &str = "
-- One row per endpoint this installation publishes, by its `d` tag ('' for
-- the default).
CREATE TABLE endpoints (
    identifier     TEXT PRIMARY KEY,
    -- ISO 4217 code: the display currency; NULL for BTC only.
    currency       TEXT,
    -- The streamer's name, for Lightning invoice memos.
    name           TEXT NOT NULL DEFAULT ''
);

-- The endpoint's `min` and `max` tags.
CREATE TABLE endpoint_limits (
    identifier     TEXT NOT NULL REFERENCES endpoints,
    kind           TEXT NOT NULL CHECK (kind IN ('min', 'max')),
    -- The protocol's decimal string, in `denomination`.
    amount         TEXT NOT NULL,
    denomination   TEXT NOT NULL,
    -- NULL for every method.
    method         TEXT CHECK (method IN ('lightning', 'ark'))
);
CREATE UNIQUE INDEX endpoint_limits_one
    ON endpoint_limits (identifier, kind, IFNULL(method, ''));

-- Every relay an endpoint has listed. A removed relay keeps its row: the
-- endpoint is still published there, for links that name it.
CREATE TABLE endpoint_relays (
    identifier     TEXT NOT NULL REFERENCES endpoints,
    url            TEXT NOT NULL,
    added_at       INTEGER NOT NULL,
    -- NULL while the endpoint lists it.
    removed_at     INTEGER,
    -- When it last took the endpoint.
    published_at   INTEGER,
    PRIMARY KEY (identifier, url)
);
";

/// Schema version 8: the app's own setup state (`cheerflow-wallet.md`
/// §3.1.1), read and written as [`crate::user_value`]s. One row.
const APP_SETUP: &str = "
CREATE TABLE app_setup (
    id                INTEGER PRIMARY KEY CHECK (id = 1),
    -- When the streamer said they saved their recovery words; NULL until
    -- then.
    words_saved_at    INTEGER,
    -- When first-run overlay setup ran (the alert box was created, or
    -- instances already existed); NULL until then. Removing the alert box
    -- doesn't clear it, so it isn't created again.
    alert_created_at  INTEGER
);
INSERT INTO app_setup (id) VALUES (1);
";

/// Schema version 9: the app's own settings, beside the endpoints'
/// (`cheerflow-wallet.md` §3.16), read and written as
/// [`crate::user_value`]s. One row; NULL is the default.
const APP_SETTINGS: &str = "
CREATE TABLE app_settings (
    id                            INTEGER PRIMARY KEY CHECK (id = 1),
    -- Refresh out-of-round funds once paused above this many sats (§3.12).
    refresh_on_pause_sats         INTEGER CHECK (refresh_on_pause_sats > 0),
    -- Refresh them while accepting above this many sats.
    refresh_while_accepting_sats  INTEGER CHECK (refresh_while_accepting_sats > 0)
);
INSERT INTO app_settings (id) VALUES (1);
";

/// Schema version 11: cheers on stream (`browser-source.md` §5.3, §5.4,
/// §6.4). The feed becomes one versioned cheer per request, and the alert
/// queues give way to the shown record and the streamer's commands: pages
/// decide what to show. An older ledger's feed and queues are dropped, not
/// carried over (before 0.1.0 there's nothing to upgrade); instances stay.
const CHEERS_ON_STREAM: &str = "
DROP TABLE overlay_alerts;
DROP TABLE overlay_feed;

-- Instances as in version 10, without the alert queue's position, and with
-- the streamer's alert state. Rebuilt, keeping every instance.
CREATE TABLE overlay_instances_11 (
    id             TEXT PRIMARY KEY,
    name           TEXT NOT NULL,
    widget         TEXT NOT NULL,
    token          TEXT NOT NULL UNIQUE,
    settings       TEXT NOT NULL CHECK (json_valid(settings)
                       AND json_type(settings) = 'object'
                       AND length(settings) <= 262144),
    revision       INTEGER NOT NULL DEFAULT 0 CHECK (revision >= 0),
    widget_version TEXT,
    custom_css     TEXT NOT NULL DEFAULT '',
    created_at     INTEGER NOT NULL,
    -- The streamer paused its alerts.
    alerts_paused  INTEGER NOT NULL DEFAULT 0 CHECK (alerts_paused IN (0, 1)),
    -- The streamer cleared its alerts: nothing due at or before this alerts.
    cleared_at     INTEGER
);
INSERT INTO overlay_instances_11
    (id, name, widget, token, settings, revision, widget_version, custom_css, created_at)
SELECT id, name, widget, token, settings, revision, widget_version, custom_css, created_at
FROM overlay_instances;
DROP TABLE overlay_instances;
ALTER TABLE overlay_instances_11 RENAME TO overlay_instances;

-- The cheers feed: every version of every cheer, in the order written. The
-- latest version of a request is its cheer; `seq` is the feed's cursor,
-- never reused, so a later version always has a later cursor.
CREATE TABLE overlay_cheers (
    seq            INTEGER PRIMARY KEY AUTOINCREMENT,
    request_id     TEXT NOT NULL REFERENCES requests,
    -- The cheer's id, as widgets know it: an opaque handle for the request.
    cheer_id       TEXT NOT NULL,
    version        INTEGER NOT NULL CHECK (version > 0),
    -- Every credit of the request up to this one is in it.
    last_credit    INTEGER NOT NULL REFERENCES credits,
    -- The request's credited amount so far, in minor units of the
    -- requested currency; NULL for BTC requests, or none yet.
    credited_minor INTEGER,
    -- Written once the invoice had expired, with its grace.
    expired        INTEGER NOT NULL CHECK (expired IN (0, 1)),
    -- When its latest payment was credited, for reading the feed by time.
    last_paid_at   INTEGER NOT NULL,
    -- The cheer object as widgets get it, JSON.
    cheer          TEXT NOT NULL CHECK (json_valid(cheer)),
    written_at     INTEGER NOT NULL,
    UNIQUE (request_id, version)
);
CREATE INDEX overlay_cheers_request ON overlay_cheers (request_id, seq);
CREATE INDEX overlay_cheers_id ON overlay_cheers (cheer_id);

-- What OBS pages showed (§5.4.2): per instance and key, the highest `seq`
-- (the payment it depended on) shown, so a reload doesn't show it again.
-- Pruned at the alert age.
CREATE TABLE overlay_shown (
    instance       TEXT NOT NULL REFERENCES overlay_instances ON DELETE CASCADE,
    key            TEXT NOT NULL CHECK (length(key) BETWEEN 1 AND 200),
    seq            INTEGER NOT NULL,
    -- When it fell due.
    at             INTEGER NOT NULL,
    -- The cheer it's about, if any: a reference, not part of the key.
    cheer          TEXT,
    PRIMARY KEY (instance, key)
);
CREATE INDEX overlay_shown_cheer ON overlay_shown (cheer);

-- The streamer's lasting commands (§5.4.3): a cheer to show. Pages get
-- them live, and from `hello` until the alert age after they were issued.
CREATE TABLE overlay_commands (
    id             INTEGER PRIMARY KEY,
    instance       TEXT NOT NULL REFERENCES overlay_instances ON DELETE CASCADE,
    kind           TEXT NOT NULL CHECK (kind IN ('show')),
    cheer_id       TEXT NOT NULL,
    issued_at      INTEGER NOT NULL
);
CREATE INDEX overlay_commands_instance ON overlay_commands (instance, issued_at);
";

/// Schema version 12: which unit the balance shows first
/// ([`crate::user_value::BalanceFirst`]). NULL is the default, the
/// streamer's currency.
const BALANCE_FIRST: &str = "
ALTER TABLE app_settings ADD COLUMN balance_first TEXT CHECK (balance_first IN ('local', 'sats'));
";

/// Schema version 13: payments known by their own ids, not Bark's movement
/// ids (`payment-ids-proposal.md` in the planning repository). A new Bark
/// database numbers its movements from 1 again, so a movement id can't say
/// whether a payment is new.
///
/// An older ledger's `payments` and `vtxos` are dropped and made again, not
/// carried across (no upgrades before 0.1.0). The next pass records Bark's
/// history again; credits are known by VTXO or payment hash, so none is
/// made twice. Payments the streamer attached or kept in the review queue
/// come back to it.
const PAYMENTS: &str = "
-- Every incoming payment Bark recorded, attributed or not: the payment
-- history that consumers (Streamlabs, notifications, receipts) read. A
-- payment is known by ids no wallet database reuses: a Lightning payment by
-- its payment hash, an Ark payment by the VTXOs it arrived as (`vtxos`).
-- One Ark movement paying several of our addresses is a payment for each.
CREATE TABLE payments (
    id             INTEGER PRIMARY KEY,
    method         TEXT NOT NULL CHECK (method IN ('ark', 'lightning')),
    -- The Ark address or Lightning payment hash; empty for an Ark payment
    -- to a key Bark couldn't match to an address.
    received_on    TEXT NOT NULL CHECK (method = 'ark' OR received_on != ''),
    destination_id INTEGER REFERENCES destinations,
    sats           INTEGER NOT NULL,
    -- Moves only from pending to a final status.
    bark_status    TEXT NOT NULL CHECK (bark_status IN
                       ('pending', 'successful', 'failed', 'cancelled')),
    first_seen_at  INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL,
    -- Where Bark recorded it, for the record only: the movement's id in
    -- Bark's database at the time (not unique: another database numbers its
    -- movements again), and the movement as Bark gave it.
    movement_id    INTEGER NOT NULL,
    movement       TEXT NOT NULL,
    -- What the streamer decided in the review queue (version 5).
    review         TEXT CHECK (review IN ('attached', 'kept')),
    reviewed_at    INTEGER
);
CREATE UNIQUE INDEX payments_lightning ON payments (received_on) WHERE method = 'lightning';
CREATE INDEX payments_destination ON payments (destination_id);

-- The VTXOs each Ark payment arrived as: the payment's ids, and what Ark
-- payments are credited by.
CREATE TABLE vtxos (
    -- `<txid>:<vout>`
    vtxo_id        TEXT PRIMARY KEY,
    payment        INTEGER NOT NULL REFERENCES payments,
    sats           INTEGER NOT NULL
);
CREATE INDEX vtxos_payment ON vtxos (payment);
";

/// Version 14: backups (`restore-proposal.md` §1).
const BACKUPS: &str = "
-- How many rows have changed in the tables a backup is for: every table but
-- those in `BACKUP_EXEMPT`, counted by triggers ([`BACKUP_EXEMPT`]), so
-- writes from any connection count. A backup is due once it has moved.
CREATE TABLE backup_changes (
    id             INTEGER PRIMARY KEY CHECK (id = 1),
    n              INTEGER NOT NULL
);
INSERT INTO backup_changes (id, n) VALUES (1, 0);

-- Every backup attempt.
CREATE TABLE backups (
    id             INTEGER PRIMARY KEY,
    at             INTEGER NOT NULL,
    -- `backup_changes.n` when the ledger was copied.
    changes        INTEGER NOT NULL,
    why            TEXT NOT NULL CHECK (why IN ('changed', 'daily', 'quit')),
    -- The files written, as a JSON array of paths.
    files          TEXT NOT NULL,
    -- Why it failed; NULL if every file was written.
    error          TEXT
);
";

/// Version 15: where else backups go, and what the app says after a
/// restore (`restore-proposal.md` §2, `backups-proposal.md` §2.5), read and
/// written as [`crate::user_value`]s.
const BACKUP_SETUP: &str = "
-- A second folder backups are written to, as an absolute path; NULL for
-- none.
ALTER TABLE app_settings ADD COLUMN backup_folder TEXT;
-- When the streamer said they don't want a second folder; NULL until then.
ALTER TABLE app_setup ADD COLUMN backup_folder_declined_at INTEGER;
-- When this ledger was restored from a backup, until the streamer has read
-- what to do next; NULL otherwise.
ALTER TABLE app_setup ADD COLUMN restored_at INTEGER;
";

/// Version 16: stream sessions (`stream-sessions-proposal.md`), and the
/// two settings for them, read and written as [`crate::user_value`]s.
const STREAM_SESSIONS: &str = "
-- A stream: started and ended by OBS's events or the streamer, separate
-- from accepting and paused. At most one is open (ended_at NULL).
CREATE TABLE stream_sessions (
    id             INTEGER PRIMARY KEY,
    started_at     INTEGER NOT NULL,
    ended_at       INTEGER CHECK (ended_at IS NULL OR ended_at >= started_at),
    started_by     TEXT NOT NULL CHECK (started_by IN ('obs', 'app')),
    ended_by       TEXT CHECK (ended_by IN ('obs', 'app', 'startup')),
    CHECK ((ended_at IS NULL) = (ended_by IS NULL))
);
CREATE UNIQUE INDEX stream_sessions_open ON stream_sessions ((ended_at IS NULL))
    WHERE ended_at IS NULL;
-- Start and end sessions with OBS's streaming events; NULL is the default,
-- on.
ALTER TABLE app_settings ADD COLUMN sessions_follow_obs INTEGER
    CHECK (sessions_follow_obs IN (0, 1));
-- Accept cheers when a stream starts; NULL is the default, on.
ALTER TABLE app_settings ADD COLUMN accept_on_stream_start INTEGER
    CHECK (accept_on_stream_start IN (0, 1));
";

/// A stream session (`stream-sessions-proposal.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamSession {
    pub id: i64,
    pub started_at: u64,
    /// `None` while it's open.
    pub ended_at: Option<u64>,
}

/// A session continued by a start within the gap, waiting for the
/// streamer to keep it or split it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContinuedSession {
    pub session: StreamSession,
    /// When, and by what, it had ended.
    pub ended_at: u64,
    pub ended_by: String,
    /// When it was continued.
    pub resumed_at: u64,
}

/// What started or ended a stream session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionBy {
    /// OBS's streaming events, from a browser source.
    Obs,
    /// The streamer, in the app.
    App,
    /// Found open and stale when Cheerflow started (ends only).
    Startup,
}

impl SessionBy {
    pub fn name(self) -> &'static str {
        match self {
            SessionBy::Obs => "obs",
            SessionBy::App => "app",
            SessionBy::Startup => "startup",
        }
    }
}

const SESSION_COLUMNS: &str = "SELECT id, started_at, ended_at FROM stream_sessions";

fn session_from_row(row: &rusqlite::Row) -> rusqlite::Result<StreamSession> {
    Ok(StreamSession {
        id: row.get(0)?,
        started_at: row.get::<_, i64>(1)? as u64,
        ended_at: row.get::<_, Option<i64>>(2)?.map(|at| at as u64),
    })
}

/// The last `limit` stream sessions on `conn`, newest first: for the
/// ledger, and for the overlay's own connection.
pub(crate) fn sessions(conn: &Connection, limit: u32) -> anyhow::Result<Vec<StreamSession>> {
    let mut statement = conn.prepare(&format!("{SESSION_COLUMNS} ORDER BY id DESC LIMIT ?1"))?;
    let sessions = statement
        .query_map(params![limit], session_from_row)?
        .collect::<Result<_, _>>()?;
    Ok(sessions)
}

/// Version 17: how a continued stream session had ended, so the streamer
/// can still split it after a restart (`phase-e-findings.md` E32).
const CONTINUED_SESSIONS: &str = "
-- When a start within the gap continued this session, and how it had
-- ended; NULL unless it's open, continued, and the streamer hasn't chosen.
ALTER TABLE stream_sessions ADD COLUMN resumed_at INTEGER;
ALTER TABLE stream_sessions ADD COLUMN previous_ended_at INTEGER;
ALTER TABLE stream_sessions ADD COLUMN previous_ended_by TEXT
    CHECK (previous_ended_by IN ('obs', 'app', 'startup'));
";

/// Schema version 18: delivering acknowledgements to each relay.
/// Schema version 19: the streamer's word filter (`crate::filter`), one
/// entry per line; NULL is the built-in list.
const WORD_FILTER: &str = "
ALTER TABLE app_settings ADD COLUMN blocked_words TEXT;
";

const RELAY_DELIVERY: &str = "
-- An acknowledgement's signed wrap, stored before it's first sent: every
-- resend is the same event, so a relay that has it already says so rather
-- than keeping another copy, and its expiration counts from the first send.
ALTER TABLE outbox ADD COLUMN wrap TEXT;
-- Each relay's answer to an acknowledgement. It's done with once every
-- relay has accepted or refused it, or once it's too old to send.
CREATE TABLE outbox_relays (
    outbox_id      INTEGER NOT NULL REFERENCES outbox,
    url            TEXT NOT NULL,
    state          TEXT NOT NULL DEFAULT 'waiting'
        CHECK (state IN ('waiting', 'accepted', 'refused')),
    attempts       INTEGER NOT NULL DEFAULT 0,
    -- Why it refused.
    reason         TEXT,
    answered_at    INTEGER,
    PRIMARY KEY (outbox_id, url)
);
";

/// Tables whose changes don't make a backup due: the log, which grows with
/// every status and pass; the outbox and the overlay's commands, which are
/// in flight and done with in seconds; and the backups' own bookkeeping.
const BACKUP_EXEMPT: [&str; 6] = [
    "events",
    "outbox",
    "outbox_relays",
    "overlay_commands",
    "backups",
    "backup_changes",
];

/// Why a backup was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupWhy {
    /// The ledger changed, and has been quiet since.
    Changed,
    /// A day since the last one, changed or not.
    Daily,
    /// The service is stopping.
    Quit,
}

impl BackupWhy {
    pub fn name(self) -> &'static str {
        match self {
            BackupWhy::Changed => "changed",
            BackupWhy::Daily => "daily",
            BackupWhy::Quit => "quit",
        }
    }
}

/// One backup attempt, for [`Ledger::record_backup`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupAttempt {
    pub at: u64,
    /// [`Ledger::backup_changes`] when the ledger was copied.
    pub changes: i64,
    pub why: BackupWhy,
    pub files: Vec<String>,
    pub error: Option<String>,
}

/// [`Ledger::backup_status`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackupStatus {
    /// When the last backup that worked was taken, and the changes it holds.
    pub last_ok: Option<(u64, i64)>,
    /// When the last attempt was, and why it failed, if it did.
    pub last_attempt: Option<(u64, Option<String>)>,
}

/// Makes a trigger for each insert, update and delete on every table a
/// backup is for, counting into `backup_changes`. Made on every open, so a
/// table added, or dropped and made again, by a migration is counted too.
fn count_backup_changes(conn: &mut Connection) -> anyhow::Result<()> {
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_master
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for table in tables
        .iter()
        .filter(|table| !BACKUP_EXEMPT.contains(&table.as_str()))
    {
        // Table names come from the schema, not from outside.
        anyhow::ensure!(
            table
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "unexpected table name {table}"
        );
        for op in ["INSERT", "UPDATE", "DELETE"] {
            tx.execute_batch(&format!(
                "CREATE TRIGGER IF NOT EXISTS backup_changes_{table}_{op} AFTER {op} ON {table}
                 BEGIN UPDATE backup_changes SET n = n + 1 WHERE id = 1; END;"
            ))?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// How long a connection waits for another (the overlay's) to finish
/// writing before giving up.
pub const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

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
    pub(crate) conn: Connection,
}

/// An Ark address in the pool, ready to offer to a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolAddress {
    pub key_index: u32,
    pub address: String,
}

/// What Bark says became of a movement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarkStatus {
    Pending,
    Successful,
    Failed,
    Cancelled,
}

impl BarkStatus {
    fn name(self) -> &'static str {
        match self {
            BarkStatus::Pending => "pending",
            BarkStatus::Successful => "successful",
            BarkStatus::Failed => "failed",
            BarkStatus::Cancelled => "cancelled",
        }
    }
}

/// Where a destination stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestinationState {
    Active,
    /// Its request is paid; its Lightning receive is to be cancelled.
    CancelRequested,
    Cancelled,
    /// Its request expired unpaid.
    Expired,
    Paid,
}

impl DestinationState {
    fn parse(name: &str) -> anyhow::Result<DestinationState> {
        Ok(match name {
            "active" => DestinationState::Active,
            "cancel_requested" => DestinationState::CancelRequested,
            "cancelled" => DestinationState::Cancelled,
            "expired" => DestinationState::Expired,
            "paid" => DestinationState::Paid,
            _ => bail!("unknown destination state {name}"),
        })
    }
}

/// A reply waiting in the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingReply {
    pub id: i64,
    pub request_id: String,
    /// The rumor, JSON, exactly as recorded: the invoice's, or an
    /// acknowledgement's once built. `None` for an acknowledgement not yet
    /// built.
    pub rumor: Option<String>,
    /// For an acknowledgement, the credit it's for.
    pub acknowledges: Option<i64>,
    /// The key to wrap the reply to.
    pub reply_key: String,
    pub relays: Vec<String>,
    pub attempts: u32,
    /// An acknowledgement's signed wrap, JSON, once built.
    pub wrap: Option<String>,
    /// Until when it's worth sending: for an invoice, while it has the
    /// margin left; for an acknowledgement, the window after its credit.
    pub until: Timestamp,
}

/// Where an acknowledgement stands with one relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToRelay {
    Waiting,
    Accepted,
    Refused(String),
}

/// One relay's row for an acknowledgement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayDelivery {
    pub url: String,
    pub state: ToRelay,
    pub attempts: u32,
}

/// An acknowledgement done with: every relay answered, or it got too old to
/// send. Relays that refused it say why; `unanswered` never answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settled {
    pub outbox_id: i64,
    pub request_id: String,
    pub accepted: Vec<String>,
    pub refused: Vec<(String, String)>,
    pub unanswered: Vec<String>,
}

/// An incoming Bark movement, as reconcile reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingMovement {
    pub id: u32,
    pub status: BarkStatus,
    pub received_on: Vec<ReceivedOn>,
    /// When Bark created it, Unix seconds: when the wallet first saw the
    /// payment.
    pub created_at: Option<u64>,
    /// The movement as Bark gave it, JSON.
    pub json: String,
}

/// Where an incoming movement says it was paid, and how much.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedOn {
    pub method: Method,
    /// The Ark address or the Lightning payment hash (hex), if Bark gave one.
    pub on: Option<String>,
    pub sats: u64,
    /// For Ark, the VTXOs it arrived as.
    pub vtxos: Vec<ReceivedVtxo>,
}

/// An Ark VTXO received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedVtxo {
    /// `<txid>:<vout>`
    pub id: String,
    pub sats: u64,
}

/// How a payment, a Lightning payment or an Ark VTXO, was credited to its
/// request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credit {
    pub id: i64,
    pub request_id: String,
    pub method: Method,
    /// The payment hash, or the VTXO's outpoint.
    pub payment_id: String,
    pub sats: u64,
    pub counted: bool,
    /// The request's counted total after this payment.
    pub total: u64,
    /// The request's status after this payment.
    pub status: ReceiptStatus,
    /// This payment first met `min`: deliver the cheer, with its message.
    pub alert: bool,
    /// What the request is credited as after this payment; `None` if out
    /// of range.
    pub credited: Option<Amount>,
}

/// What a payment acknowledgement says, from the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcknowledgementParts {
    pub request: EventId,
    pub payer: PublicKey,
    pub reply_key: PublicKey,
    /// Every payment credited so far, in the order they were credited.
    pub payments: Vec<Payment>,
    /// The request's counted total and status after the last of them.
    pub total: Sats,
    pub status: ReceiptStatus,
    /// When the last of them was credited.
    pub at: Timestamp,
}

/// A request about to be answered with an invoice: everything pipeline step
/// 13 records.
pub struct NewRequest<'a> {
    pub received: &'a ReceivedRequest,
    /// The request rumor's JSON, exactly as decrypted.
    pub rumor: &'a str,
    pub received_at: Timestamp,
    /// The invoice reply, exactly as it will be sent. Its Ark addresses must
    /// be free in the pool.
    pub reply: &'a Reply,
    /// Where the reply goes: the endpoint's relays.
    pub relays: &'a [RelayUrl],
    /// The `min` each offered method's payments must reach; none for a
    /// method not listed.
    pub min_sats: &'a [(Method, Sats)],
    /// The Ark VTXO limits of the endpoint the request named.
    pub vtxo_limits: VtxoLimits,
    /// How it was admitted, for the log.
    pub admission: Admission,
}

impl Ledger {
    /// Opens the ledger at `path`, creating it for `identity` if it doesn't
    /// exist. An existing ledger must have been created for the same identity.
    pub fn open(path: &Path, identity: &Identity) -> anyhow::Result<Ledger> {
        let conn = Connection::open(path)
            .with_context(|| format!("opening the ledger {}", path.display()))?;
        // As for Bark's database: only the owner may read it. On Windows the
        // file takes the data directory's permissions, the user's own.
        #[cfg(unix)]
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
        // The overlay server writes to the same file on its own connection.
        conn.busy_timeout(BUSY_TIMEOUT)?;

        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match version {
            0 => {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute_batch(SCHEMA)?;
                tx.execute_batch(DELIVERIES)?;
                tx.execute_batch(OVERLAY)?;
                tx.execute_batch(OVERLAY_INSTANCES)?;
                tx.execute_batch(REVIEW)?;
                tx.execute_batch(REQUEST_RELAYS)?;
                tx.execute_batch(ENDPOINTS)?;
                tx.execute_batch(APP_SETUP)?;
                tx.execute_batch(APP_SETTINGS)?;
                tx.execute_batch(CHEERS_ON_STREAM)?;
                tx.execute_batch(BALANCE_FIRST)?;
                tx.execute_batch(PAYMENTS)?;
                tx.execute_batch(BACKUPS)?;
                tx.execute_batch(BACKUP_SETUP)?;
                tx.execute_batch(STREAM_SESSIONS)?;
                tx.execute_batch(CONTINUED_SESSIONS)?;
                tx.execute_batch(RELAY_DELIVERY)?;
                tx.execute_batch(WORD_FILTER)?;
                for (key, value) in identity.entries() {
                    tx.execute(
                        "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                        params![key, value],
                    )?;
                }
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                tx.commit()?;
            }
            1..=SCHEMA_VERSION => {
                if version < SCHEMA_VERSION {
                    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    match version {
                        // DELIVERIES already has `stuck_since`.
                        1 => tx.execute_batch(DELIVERIES)?,
                        2 => tx.execute_batch(STUCK)?,
                        _ => {}
                    }
                    if version < 4 {
                        tx.execute_batch(OVERLAY)?;
                    }
                    if version < 5 {
                        tx.execute_batch(REVIEW)?;
                    }
                    if version < 6 {
                        tx.execute_batch(REQUEST_RELAYS)?;
                    }
                    if version < 7 {
                        tx.execute_batch(ENDPOINTS)?;
                    }
                    if version < 8 {
                        tx.execute_batch(APP_SETUP)?;
                    }
                    if version < 9 {
                        tx.execute_batch(APP_SETTINGS)?;
                    }
                    if version < 10 {
                        if version >= 4 {
                            tx.execute_batch(
                                "DROP TABLE overlay_alerts; DROP TABLE overlay_instances;",
                            )?;
                        }
                        tx.execute_batch(OVERLAY_INSTANCES)?;
                    }
                    if version < 11 {
                        tx.execute_batch(CHEERS_ON_STREAM)?;
                    }
                    if version < 12 {
                        tx.execute_batch(BALANCE_FIRST)?;
                    }
                    if version < 13 {
                        tx.execute_batch("DROP TABLE vtxos; DROP TABLE payments;")?;
                        tx.execute_batch(PAYMENTS)?;
                    }
                    if version < 14 {
                        tx.execute_batch(BACKUPS)?;
                    }
                    if version < 15 {
                        tx.execute_batch(BACKUP_SETUP)?;
                    }
                    if version < 16 {
                        tx.execute_batch(STREAM_SESSIONS)?;
                    }
                    if version < 17 {
                        tx.execute_batch(CONTINUED_SESSIONS)?;
                    }
                    if version < 18 {
                        tx.execute_batch(RELAY_DELIVERY)?;
                    }
                    if version < 19 {
                        tx.execute_batch(WORD_FILTER)?;
                    }
                    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                    tx.commit()?;
                }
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
        count_backup_changes(&mut conn)?;
        Ok(Ledger { conn })
    }

    /// The highest key index the address pool has held, handed out or not.
    pub fn highest_pooled_key(&self) -> anyhow::Result<Option<u32>> {
        Ok(self
            .conn
            .query_row("SELECT max(key_index) FROM address_pool", [], |row| {
                row.get(0)
            })?)
    }

    /// Whether any payment has been recorded.
    pub fn has_payments(&self) -> anyhow::Result<bool> {
        Ok(self
            .conn
            .query_row("SELECT EXISTS (SELECT 1 FROM payments)", [], |row| {
                row.get(0)
            })?)
    }

    /// How many rows have changed in the tables a backup is for.
    pub fn backup_changes(&self) -> anyhow::Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT n FROM backup_changes WHERE id = 1", [], |row| {
                row.get(0)
            })?)
    }

    /// Copies the ledger to `to`, a new file, as one consistent point in
    /// time, compacted and with no `-wal` beside it. Only the owner may read
    /// it, as for the ledger.
    pub fn snapshot(&self, to: &Path) -> anyhow::Result<()> {
        // `VACUUM INTO` takes an empty file, so it's made first, private (on
        // Windows, with its folder's permissions).
        {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            options
                .open(to)
                .with_context(|| format!("couldn't create {}", to.display()))?;
        }
        let path = to.to_str().context("a snapshot's path must be UTF-8")?;
        self.conn.execute("VACUUM INTO ?1", params![path])?;
        Ok(())
    }

    /// Records a backup attempt: `error` is `None` if every file was
    /// written.
    pub fn record_backup(&self, attempt: &BackupAttempt) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT INTO backups (at, changes, why, files, error) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                attempt.at as i64,
                attempt.changes,
                attempt.why.name(),
                serde_json::to_string(&attempt.files)?,
                attempt.error,
            ],
        )?;
        Ok(())
    }

    /// The last backup that worked and the last attempt, if any.
    pub fn backup_status(&self) -> anyhow::Result<BackupStatus> {
        let last_ok = self
            .conn
            .query_row(
                "SELECT at, changes FROM backups WHERE error IS NULL ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get::<_, i64>(0)? as u64, row.get(1)?)),
            )
            .optional()?;
        let last_attempt = self
            .conn
            .query_row(
                "SELECT at, error FROM backups ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get::<_, i64>(0)? as u64, row.get(1)?)),
            )
            .optional()?;
        Ok(BackupStatus {
            last_ok,
            last_attempt,
        })
    }

    /// Starts a stream session at `at`, if none is open; the open one
    /// otherwise.
    pub fn start_session(&self, at: Timestamp, by: SessionBy) -> anyhow::Result<StreamSession> {
        if let Some(open) = self.current_session()? {
            return Ok(open);
        }
        self.conn.execute(
            "INSERT INTO stream_sessions (started_at, started_by) VALUES (?1, ?2)",
            params![secs(at), by.name()],
        )?;
        self.current_session()?
            .context("the session just started isn't open")
    }

    /// Ends the open stream session at `at` (or when it started, if
    /// earlier), and returns it; `None` if none was open.
    pub fn end_session(
        &self,
        at: Timestamp,
        by: SessionBy,
    ) -> anyhow::Result<Option<StreamSession>> {
        let Some(open) = self.current_session()? else {
            return Ok(None);
        };
        let at = at.as_secs().max(open.started_at);
        // Ending it settles a continue the streamer didn't choose about.
        self.conn.execute(
            "UPDATE stream_sessions
             SET ended_at = ?1, ended_by = ?2,
                 resumed_at = NULL, previous_ended_at = NULL, previous_ended_by = NULL
             WHERE id = ?3",
            params![at as i64, by.name(), open.id],
        )?;
        Ok(Some(StreamSession {
            ended_at: Some(at),
            ..open
        }))
    }

    /// Opens the ended session `id` again at `at`, if none is open,
    /// remembering how it had ended, so the streamer can still split it
    /// ([`Ledger::split_session`]), even after a restart.
    pub fn resume_session(&self, id: i64, at: u64) -> anyhow::Result<ContinuedSession> {
        anyhow::ensure!(
            self.current_session()?.is_none(),
            "a stream session is already open"
        );
        let changed = self.conn.execute(
            "UPDATE stream_sessions
             SET previous_ended_at = ended_at, previous_ended_by = ended_by, resumed_at = ?2,
                 ended_at = NULL, ended_by = NULL
             WHERE id = ?1 AND ended_at IS NOT NULL",
            params![id, at as i64],
        )?;
        anyhow::ensure!(changed == 1, "session {id} hasn't ended");
        self.continued_session()?
            .context("the resumed session isn't open")
    }

    /// The open session, if a start within the gap continued it and the
    /// streamer hasn't chosen yet.
    pub fn continued_session(&self) -> anyhow::Result<Option<ContinuedSession>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, started_at, previous_ended_at, previous_ended_by, resumed_at
                 FROM stream_sessions WHERE ended_at IS NULL AND resumed_at IS NOT NULL",
                [],
                |row| {
                    Ok(ContinuedSession {
                        session: StreamSession {
                            id: row.get(0)?,
                            started_at: row.get::<_, i64>(1)? as u64,
                            ended_at: None,
                        },
                        ended_at: row.get::<_, i64>(2)? as u64,
                        ended_by: row.get(3)?,
                        resumed_at: row.get::<_, i64>(4)? as u64,
                    })
                },
            )
            .optional()?)
    }

    /// The streamer keeps a continued session as it is. Whether one was
    /// waiting.
    pub fn keep_session(&self) -> anyhow::Result<bool> {
        Ok(self.conn.execute(
            "UPDATE stream_sessions
             SET resumed_at = NULL, previous_ended_at = NULL, previous_ended_by = NULL
             WHERE ended_at IS NULL AND resumed_at IS NOT NULL",
            [],
        )? == 1)
    }

    /// Splits a continued session again, in one transaction: it ends as it
    /// had, and a new one, by `by`, starts when it was continued. `None` if
    /// none is waiting.
    pub fn split_session(&mut self, by: SessionBy) -> anyhow::Result<Option<StreamSession>> {
        let Some(continued) = self.continued_session()? else {
            return Ok(None);
        };
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE stream_sessions
             SET ended_at = ?2, ended_by = ?3,
                 resumed_at = NULL, previous_ended_at = NULL, previous_ended_by = NULL
             WHERE id = ?1",
            params![
                continued.session.id,
                continued.ended_at as i64,
                continued.ended_by
            ],
        )?;
        tx.execute(
            "INSERT INTO stream_sessions (started_at, started_by) VALUES (?1, ?2)",
            params![continued.resumed_at as i64, by.name()],
        )?;
        tx.commit()?;
        self.current_session()
    }

    /// When the service last did anything it logs, or took a backup: for
    /// guessing when it stopped.
    pub fn last_activity(&self) -> anyhow::Result<Option<u64>> {
        let at: Option<i64> = self.conn.query_row(
            "SELECT max(at) FROM (SELECT max(at) AS at FROM events UNION ALL SELECT max(at) FROM backups)",
            [],
            |row| row.get(0),
        )?;
        Ok(at.map(|at| at as u64))
    }

    /// The open stream session, if any.
    pub fn current_session(&self) -> anyhow::Result<Option<StreamSession>> {
        Ok(self
            .conn
            .query_row(
                &format!("{SESSION_COLUMNS} WHERE ended_at IS NULL"),
                [],
                session_from_row,
            )
            .optional()?)
    }

    /// The last `limit` stream sessions, newest first, the open one
    /// included.
    pub fn sessions(&self, limit: u32) -> anyhow::Result<Vec<StreamSession>> {
        sessions(&self.conn, limit)
    }

    /// Adds an address that Bark has derived to the pool, free.
    pub fn add_to_pool(&self, key_index: u32, address: &str, now: Timestamp) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT INTO address_pool (key_index, address, state, derived_at)
             VALUES (?1, ?2, 'free', ?3)",
            params![key_index, address, secs(now)],
        )?;
        Ok(())
    }

    /// The free address with the lowest index, if any. It stays free until a
    /// request that offers it is recorded.
    pub fn free_address(&self) -> anyhow::Result<Option<PoolAddress>> {
        let found = self
            .conn
            .query_row(
                "SELECT key_index, address FROM address_pool WHERE state = 'free'
                 ORDER BY key_index LIMIT 1",
                [],
                |row| {
                    Ok(PoolAddress {
                        key_index: row.get(0)?,
                        address: row.get(1)?,
                    })
                },
            )
            .optional()?;
        Ok(found)
    }

    /// How many pool addresses are free.
    pub fn free_count(&self) -> anyhow::Result<u32> {
        let count = self.conn.query_row(
            "SELECT count(*) FROM address_pool WHERE state = 'free'",
            [],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// How many invoices are unpaid and not yet expired at `now`: what the
    /// admission cap counts (`cheerflow-wallet.md` §3.13).
    pub fn unpaid_invoices(&self, now: Timestamp) -> anyhow::Result<u32> {
        let count = self.conn.query_row(
            "SELECT count(*) FROM requests r JOIN invoices i USING (request_id)
             WHERE r.state = 'open' AND i.expires_at >= ?1",
            params![secs(now)],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// Whether a request has been answered with an invoice (pipeline step 6).
    pub fn is_answered(&self, request: &EventId) -> anyhow::Result<bool> {
        let found = self
            .conn
            .query_row(
                "SELECT 1 FROM requests WHERE request_id = ?1",
                params![request.to_hex()],
                |_| Ok(()),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// Records a request and the invoice answering it, in one transaction
    /// (pipeline step 13): the request, the invoice rumor, its destinations,
    /// their addresses leaving the pool, the reply in the outbox and an
    /// event. Nothing is recorded if any of it fails, including when the
    /// request was already answered or an address isn't free.
    pub fn record_request(&mut self, new: &NewRequest<'_>) -> anyhow::Result<()> {
        let request = &new.received.request;
        let ReplyBody::Invoice(invoice) = &new.reply.body else {
            bail!("only invoices are recorded");
        };
        if new.reply.request != new.received.id {
            bail!("the invoice answers another request");
        }
        // The quote the amount was priced with.
        let quote = match request.amount.denomination() {
            Denomination::Btc => None,
            Denomination::Fiat(currency) => {
                let quote = invoice
                    .quotes
                    .iter()
                    .find(|quote| quote.currency == currency)
                    .context("the invoice has no quote in the requested currency")?;
                Some(quote_json(quote))
            }
        };
        let rumor = new.reply.to_rumor();
        let rumor_id = rumor.id.context("the invoice rumor has no id")?;
        let request_id = new.received.id.to_hex();
        let now = secs(new.reply.created_at);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO requests (request_id, received_at, rumor, payer_pubkey, reply_pubkey,
                                   endpoint, amount, denomination, min_vtxo, max_vtxos, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'open')",
            params![
                request_id,
                secs(new.received_at),
                new.rumor,
                request.payer.to_hex(),
                request.reply_key.to_hex(),
                coordinate(&request.endpoint),
                request.amount.to_value_string(),
                request.amount.denomination().code(),
                new.vtxo_limits.min.get(),
                new.vtxo_limits.max,
            ],
        )
        .with_context(|| format!("recording request {request_id}"))?;
        tx.execute(
            "INSERT INTO invoices (request_id, rumor, rumor_id, sats, quote, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                request_id,
                rumor.as_json(),
                rumor_id.to_hex(),
                invoice.amount.get(),
                quote,
                now,
                secs(invoice.expiration),
            ],
        )?;

        let min_sats = |method: Method| {
            new.min_sats
                .iter()
                .find(|(m, _)| *m == method)
                .map_or(0, |(_, sats)| sats.get())
        };
        let mut key_indices = Vec::new();
        for destination in &invoice.ark {
            let key_index = assign(&tx, &destination.address)?;
            tx.execute(
                "INSERT INTO destinations (request_id, method, key_index, min_sats, state,
                                           updated_at)
                 VALUES (?1, 'ark', ?2, ?3, 'active', ?4)",
                params![request_id, key_index, min_sats(Method::Ark), now],
            )?;
            key_indices.push(key_index);
        }
        let payment_hash = invoice
            .bolt11
            .as_ref()
            .map(|bolt11| bolt11.invoice().payment_hash().to_string());
        if let (Some(bolt11), Some(payment_hash)) = (&invoice.bolt11, &payment_hash) {
            tx.execute(
                "INSERT INTO destinations (request_id, method, payment_hash, bolt11, min_sats,
                                           state, updated_at)
                 VALUES (?1, 'lightning', ?2, ?3, ?4, 'active', ?5)",
                params![
                    request_id,
                    payment_hash,
                    bolt11.as_str(),
                    min_sats(Method::Lightning),
                    now
                ],
            )?;
        }

        for relay in new.relays {
            tx.execute(
                "INSERT OR IGNORE INTO request_relays (request_id, url) VALUES (?1, ?2)",
                params![request_id, relay.as_str()],
            )?;
        }
        tx.execute(
            "INSERT INTO outbox (kind, request_id, created_at) VALUES ('reply', ?1, ?2)",
            params![request_id, now],
        )?;
        tx.execute(
            "INSERT INTO events (at, kind, request_id, detail) VALUES (?1, 'invoiced', ?2, ?3)",
            params![
                now,
                request_id,
                json!({
                    "sats": invoice.amount.get(),
                    "ark": key_indices,
                    "lightning": payment_hash,
                    "admission": new.admission.to_json(),
                })
                .to_string(),
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The state of the Lightning destination with this payment hash, or
    /// `None` if the ledger has none.
    pub fn lightning_state(&self, payment_hash: &str) -> anyhow::Result<Option<DestinationState>> {
        let state: Option<String> = self
            .conn
            .query_row(
                "SELECT state FROM destinations WHERE payment_hash = ?1",
                params![payment_hash],
                |row| row.get(0),
            )
            .optional()?;
        state.as_deref().map(DestinationState::parse).transpose()
    }

    /// The payment hashes of Lightning destinations whose receive is to be
    /// cancelled.
    pub fn cancel_requested(&self) -> anyhow::Result<Vec<String>> {
        let mut statement = self.conn.prepare(
            "SELECT payment_hash FROM destinations
             WHERE method = 'lightning' AND state = 'cancel_requested'",
        )?;
        let hashes = statement
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(hashes)
    }

    /// Records that Bark no longer has a pending receive for this payment
    /// hash: cancelled by the app, or gone. A destination waiting for its
    /// cancel becomes cancelled; any other is left as it is.
    pub fn receive_cancelled(&mut self, payment_hash: &str, now: Timestamp) -> anyhow::Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let request_id: Option<String> = tx
            .query_row(
                "UPDATE destinations SET state = 'cancelled', updated_at = ?2
                 WHERE payment_hash = ?1 AND state = 'cancel_requested'
                 RETURNING request_id",
                params![payment_hash, secs(now)],
                |row| row.get(0),
            )
            .optional()?;
        tx.execute(
            "INSERT INTO events (at, kind, request_id, detail)
             VALUES (?1, 'receive_cancelled', ?2, ?3)",
            params![
                secs(now),
                request_id,
                json!({ "payment_hash": payment_hash }).to_string()
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Records that Bark refused to cancel a receive, typically because its
    /// payment is already arriving (C1).
    pub fn receive_cancel_failed(
        &self,
        payment_hash: &str,
        error: &str,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT INTO events (at, kind, request_id, detail)
             VALUES (?1, 'receive_cancel_failed',
                     (SELECT request_id FROM destinations WHERE payment_hash = ?2), ?3)",
            params![
                secs(now),
                payment_hash,
                json!({ "payment_hash": payment_hash, "error": error }).to_string()
            ],
        )?;
        Ok(())
    }

    /// Expires open requests whose invoice expired more than `grace` seconds
    /// before `now`, with their active destinations (`ledger-and-recovery.md`
    /// §6 step 6). Returns how many requests expired.
    pub fn expire(&mut self, now: Timestamp, grace: u64) -> anyhow::Result<u32> {
        let cutoff = secs(now) - grace as i64;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let expired: Vec<String> = tx
            .prepare(
                "UPDATE requests SET state = 'expired'
                 WHERE state = 'open' AND request_id IN
                     (SELECT request_id FROM invoices WHERE expires_at < ?1)
                 RETURNING request_id",
            )?
            .query_map(params![cutoff], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        for request_id in &expired {
            tx.execute(
                "UPDATE destinations SET state = 'expired', updated_at = ?2
                 WHERE request_id = ?1 AND state = 'active'",
                params![request_id, secs(now)],
            )?;
            tx.execute(
                "INSERT INTO events (at, kind, request_id, detail) VALUES (?1, 'expired', ?2, '{}')",
                params![secs(now), request_id],
            )?;
        }
        tx.commit()?;
        Ok(expired.len() as u32)
    }

    /// Replies not yet sent, oldest first: invoices still valid for at least
    /// `margin` seconds after `now`, and acknowledgements of credits made at
    /// most `window` seconds before `now`. An invoice closer to expiry isn't
    /// worth sending: the request expires unanswered (crash point C). An
    /// older acknowledgement would be past the time relays are asked to keep
    /// it for.
    pub fn pending_replies(
        &self,
        now: Timestamp,
        margin: u64,
        window: u64,
    ) -> anyhow::Result<Vec<PendingReply>> {
        let mut statement = self.conn.prepare(
            "SELECT o.id, o.request_id,
                    CASE o.kind WHEN 'reply' THEN i.rumor ELSE o.rumor END,
                    o.credit_id, r.reply_pubkey, o.attempts, o.wrap,
                    CASE o.kind WHEN 'reply' THEN i.expires_at - ?3
                                ELSE c.credited_at + ?4 END
             FROM outbox o
             JOIN invoices i ON i.request_id = o.request_id
             JOIN requests r ON r.request_id = o.request_id
             LEFT JOIN credits c ON c.id = o.credit_id
             WHERE o.done_at IS NULL
               AND ((o.kind = 'reply' AND i.expires_at >= ?1)
                    OR (o.kind = 'acknowledgement' AND c.credited_at >= ?2))
             ORDER BY o.id",
        )?;
        let (now, margin, window) = (secs(now), margin as i64, window as i64);
        let rows =
            statement.query_map(params![now + margin, now - window, margin, window], |row| {
                Ok((
                    (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?),
                    (row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?),
                ))
            })?;
        let mut relays_of = self
            .conn
            .prepare("SELECT url FROM request_relays WHERE request_id = ?1 ORDER BY rowid")?;
        let mut replies = Vec::new();
        for row in rows {
            #[allow(clippy::type_complexity)]
            let ((id, request_id, rumor, acknowledges), (reply_key, attempts, wrap, until)): (
                (i64, String, Option<String>, Option<i64>),
                (String, u32, Option<String>, i64),
            ) = row?;
            let relays: Vec<String> = relays_of
                .query_map(params![request_id], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            anyhow::ensure!(!relays.is_empty(), "request {request_id} has no relays");
            replies.push(PendingReply {
                id,
                request_id,
                rumor,
                acknowledges,
                reply_key,
                relays,
                attempts,
                wrap,
                until: Timestamp::from_secs(until.max(0) as u64),
            });
        }
        Ok(replies)
    }

    /// What the acknowledgement of credit `credit_id` says: every payment
    /// credited to its request up to and including that one, and the
    /// request's total and status after it.
    pub fn acknowledgement(&self, credit_id: i64) -> anyhow::Result<AcknowledgementParts> {
        let (request_id, payer, reply_key, total, status, at): (
            String,
            String,
            String,
            u64,
            String,
            u64,
        ) = self
            .conn
            .query_row(
                "SELECT c.request_id, r.payer_pubkey, r.reply_pubkey, c.total_sats, c.status,
                        c.credited_at
                 FROM credits c JOIN requests r ON r.request_id = c.request_id
                 WHERE c.id = ?1",
                params![credit_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .with_context(|| format!("reading credit {credit_id}"))?;
        let mut statement = self.conn.prepare(
            "SELECT method, sats, payment_id, counted FROM credits
             WHERE request_id = ?1 AND id <= ?2 ORDER BY id",
        )?;
        let payments = statement
            .query_map(params![request_id, credit_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            })?
            .map(|row| {
                let (method, sats, id, counted) = row?;
                let method = Method::from_name(&method).context("an unknown method")?;
                let sats = Sats::new(sats).context("a payment out of range")?;
                Ok(Payment::new(method, sats, id, counted))
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(AcknowledgementParts {
            request: EventId::from_hex(&request_id)?,
            payer: PublicKey::from_hex(&payer)?,
            reply_key: PublicKey::from_hex(&reply_key)?,
            payments,
            total: Sats::new(total).context("a total out of range")?,
            status: match status.as_str() {
                "accepted" => ReceiptStatus::Accepted,
                "below_min" => ReceiptStatus::BelowMin,
                _ => bail!("unknown credit status {status}"),
            },
            at: Timestamp::from_secs(at),
        })
    }

    /// Stores an acknowledgement's rumor when first built, so resends send
    /// the same one. Keeps a rumor already stored.
    pub fn store_rumor(&self, outbox_id: i64, rumor: &str) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE outbox SET rumor = ?2
             WHERE id = ?1 AND kind = 'acknowledgement' AND rumor IS NULL",
            params![outbox_id, rumor],
        )?;
        Ok(())
    }

    /// Stores an acknowledgement's signed wrap before it's first sent, so
    /// resends are the same event. Keeps a wrap already stored.
    pub fn store_wrap(&self, outbox_id: i64, wrap: &str) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE outbox SET wrap = ?2
             WHERE id = ?1 AND kind = 'acknowledgement' AND wrap IS NULL",
            params![outbox_id, wrap],
        )?;
        Ok(())
    }

    /// Where acknowledgement `outbox_id` stands with each of `relays`,
    /// starting a row, waiting, for any that hasn't one.
    pub fn acknowledgement_relays(
        &self,
        outbox_id: i64,
        relays: &[String],
    ) -> anyhow::Result<Vec<RelayDelivery>> {
        let mut insert = self
            .conn
            .prepare("INSERT OR IGNORE INTO outbox_relays (outbox_id, url) VALUES (?1, ?2)")?;
        let mut select = self.conn.prepare(
            "SELECT state, reason, attempts FROM outbox_relays WHERE outbox_id = ?1 AND url = ?2",
        )?;
        let mut deliveries = Vec::new();
        for url in relays {
            insert.execute(params![outbox_id, url])?;
            let (state, reason, attempts): (String, Option<String>, u32) = select
                .query_row(params![outbox_id, url], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
            let state = match state.as_str() {
                "waiting" => ToRelay::Waiting,
                "accepted" => ToRelay::Accepted,
                "refused" => ToRelay::Refused(reason.unwrap_or_default()),
                other => bail!("unknown relay state {other}"),
            };
            deliveries.push(RelayDelivery {
                url: url.clone(),
                state,
                attempts,
            });
        }
        Ok(deliveries)
    }

    /// Counts a try at sending acknowledgement `outbox_id` to `relay`.
    pub fn relay_attempt(&self, outbox_id: i64, relay: &str, now: Timestamp) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE outbox SET attempts = attempts + 1, last_attempt = ?2 WHERE id = ?1",
            params![outbox_id, secs(now)],
        )?;
        self.conn.execute(
            "UPDATE outbox_relays SET attempts = attempts + 1 WHERE outbox_id = ?1 AND url = ?2",
            params![outbox_id, relay],
        )?;
        Ok(())
    }

    /// Records `relay`'s answer to acknowledgement `outbox_id`: it took it,
    /// or refused it with `refused`. A relay's first answer stands.
    pub fn relay_answered(
        &self,
        outbox_id: i64,
        relay: &str,
        refused: Option<&str>,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        let state = if refused.is_some() {
            "refused"
        } else {
            "accepted"
        };
        self.conn.execute(
            "UPDATE outbox_relays SET state = ?3, reason = ?4, answered_at = ?5
             WHERE outbox_id = ?1 AND url = ?2 AND state = 'waiting'",
            params![outbox_id, relay, state, refused, secs(now)],
        )?;
        Ok(())
    }

    /// Marks acknowledgement `outbox_id` done with, every relay having
    /// answered, and logs which took it.
    pub fn acknowledgement_done(&self, outbox_id: i64, now: Timestamp) -> anyhow::Result<Settled> {
        self.settle(outbox_id, now)
    }

    /// Gives up on acknowledgements of credits made more than `window`
    /// seconds before `now` that some relay never answered: too old to send.
    pub fn give_up_acknowledgements(
        &self,
        now: Timestamp,
        window: u64,
    ) -> anyhow::Result<Vec<Settled>> {
        let ids: Vec<i64> = self
            .conn
            .prepare(
                "SELECT o.id FROM outbox o JOIN credits c ON c.id = o.credit_id
                 WHERE o.kind = 'acknowledgement' AND o.done_at IS NULL
                   AND c.credited_at < ?1
                 ORDER BY o.id",
            )?
            .query_map(params![secs(now) - window as i64], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        ids.into_iter().map(|id| self.settle(id, now)).collect()
    }

    fn settle(&self, outbox_id: i64, now: Timestamp) -> anyhow::Result<Settled> {
        let request_id: String = self.conn.query_row(
            "UPDATE outbox SET done_at = ?2 WHERE id = ?1 RETURNING request_id",
            params![outbox_id, secs(now)],
            |row| row.get(0),
        )?;
        let mut settled = Settled {
            outbox_id,
            request_id: request_id.clone(),
            accepted: Vec::new(),
            refused: Vec::new(),
            unanswered: Vec::new(),
        };
        let mut statement = self.conn.prepare(
            "SELECT r.url, d.state, d.reason FROM request_relays r
             LEFT JOIN outbox_relays d ON d.outbox_id = ?1 AND d.url = r.url
             WHERE r.request_id = ?2 ORDER BY r.rowid",
        )?;
        let rows = statement.query_map(params![outbox_id, request_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (url, state, reason) = row?;
            match state.as_deref() {
                Some("accepted") => settled.accepted.push(url),
                Some("refused") => settled.refused.push((url, reason.unwrap_or_default())),
                _ => settled.unanswered.push(url),
            }
        }
        let kind = if settled.unanswered.is_empty() {
            "reply_sent"
        } else {
            "reply_given_up"
        };
        let detail = json!({
            "acknowledgement": outbox_id,
            "relays": settled.accepted,
            "refused": settled.refused,
            "unanswered": settled.unanswered,
        });
        self.conn.execute(
            "INSERT INTO events (at, kind, request_id, detail) VALUES (?1, ?2, ?3, ?4)",
            params![secs(now), kind, request_id, detail.to_string()],
        )?;
        Ok(settled)
    }

    /// Records that every relay refused a reply: it's done with, unsent.
    pub fn reply_refused(&self, id: i64, relays: &[String], now: Timestamp) -> anyhow::Result<()> {
        let request_id: String = self.conn.query_row(
            "UPDATE outbox SET done_at = ?2 WHERE id = ?1 RETURNING request_id",
            params![id, secs(now)],
            |row| row.get(0),
        )?;
        self.conn.execute(
            "INSERT INTO events (at, kind, request_id, detail) VALUES (?1, 'reply_refused', ?2, ?3)",
            params![secs(now), request_id, json!({ "refused": relays }).to_string()],
        )?;
        Ok(())
    }

    /// Records that a reply reached at least one relay.
    pub fn reply_sent(&self, id: i64, relays: &[String], now: Timestamp) -> anyhow::Result<()> {
        self.reply_attempt(id, now, true, json!({ "relays": relays }))
    }

    /// Records that no relay accepted a reply; it stays in the outbox.
    pub fn reply_failed(&self, id: i64, error: &str, now: Timestamp) -> anyhow::Result<()> {
        self.reply_attempt(id, now, false, json!({ "error": error }))
    }

    fn reply_attempt(
        &self,
        id: i64,
        now: Timestamp,
        sent: bool,
        detail: serde_json::Value,
    ) -> anyhow::Result<()> {
        let request_id: String = self.conn.query_row(
            "UPDATE outbox SET attempts = attempts + 1, last_attempt = ?2,
                               done_at = CASE WHEN ?3 THEN ?2 ELSE done_at END
             WHERE id = ?1 RETURNING request_id",
            params![id, secs(now), sent],
            |row| row.get(0),
        )?;
        let kind = if sent { "reply_sent" } else { "reply_failed" };
        self.conn.execute(
            "INSERT INTO events (at, kind, request_id, detail) VALUES (?1, ?2, ?3, ?4)",
            params![secs(now), kind, request_id, detail.to_string()],
        )?;
        Ok(())
    }

    /// Records an incoming Bark movement in the payment history, attributing
    /// each part to the destination it paid, if any (`ledger-and-recovery.md`
    /// §6 step 5). When a request's successful payments cover its invoice, the
    /// request is paid and its unpaid Lightning receive is marked for
    /// cancelling (C1). Returns how many parts were new or changed.
    ///
    /// A part is known by its own ids (`payment-ids-proposal.md`): a
    /// Lightning payment by its payment hash, an Ark payment by its VTXOs,
    /// whatever movement id Bark gives it. A known payment moves only from
    /// pending to a final status, in the movement it was first seen in.
    /// Anything else is an anomaly, recorded once as a `payment_anomaly` event
    /// and changing nothing: a part with no ids, a known id in another
    /// movement, a final status changing, or a part only some of whose VTXOs
    /// are known. Recording the same movement again changes nothing.
    pub fn record_movement(
        &mut self,
        movement: &IncomingMovement,
        now: Timestamp,
    ) -> anyhow::Result<u32> {
        let now = secs(now);
        let status = movement.status.name();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut changed = 0;
        for part in &movement.received_on {
            let on = part.on.as_deref().unwrap_or("");
            let ids: Vec<&str> = match part.method {
                Method::Lightning => part.on.as_deref().into_iter().collect(),
                Method::Ark => part.vtxos.iter().map(|vtxo| vtxo.id.as_str()).collect(),
            };
            let anomaly = |reason: &str, payment: Option<i64>| {
                payment_anomaly(
                    &tx,
                    now,
                    json!({
                        "reason": reason,
                        "movement": movement.id,
                        "bark_created_at": movement.created_at,
                        "method": part.method.name(),
                        "received_on": on,
                        "ids": ids,
                        "status": status,
                        "payment": payment,
                    }),
                )
            };
            if ids.is_empty() {
                anomaly("no_ids", None)?;
                continue;
            }
            let known = known_payments(&tx, part.method, &ids)?;
            let destination = match known.as_slice() {
                [] => {
                    let destination = match &part.on {
                        Some(on) => find_destination(&tx, part.method, on)?,
                        None => None,
                    };
                    let payment: i64 = tx.query_row(
                        "INSERT INTO payments (method, received_on, destination_id, sats,
                                               bark_status, first_seen_at, updated_at,
                                               movement_id, movement)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8)
                         RETURNING id",
                        params![
                            part.method.name(),
                            on,
                            destination,
                            part.sats,
                            status,
                            now,
                            movement.id,
                            movement.json,
                        ],
                        |row| row.get(0),
                    )?;
                    for vtxo in &part.vtxos {
                        tx.execute(
                            "INSERT INTO vtxos (vtxo_id, payment, sats) VALUES (?1, ?2, ?3)",
                            params![vtxo.id, payment, vtxo.sats],
                        )?;
                    }
                    destination
                }
                [(payment, count)] if *count == ids.len() => {
                    let (stored, destination, first_movement): (String, Option<i64>, u32) = tx
                        .query_row(
                            "SELECT bark_status, destination_id, movement_id FROM payments
                             WHERE id = ?1",
                            params![payment],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                        )?;
                    if first_movement != movement.id {
                        anomaly("another_movement", Some(*payment))?;
                        continue;
                    }
                    if stored == status {
                        continue;
                    }
                    if stored != "pending" {
                        anomaly("final_status_changed", Some(*payment))?;
                        // A late success is still a success: Bark finishes a
                        // receive as successful only once its VTXOs are
                        // stored. Any other change leaves the payment as it
                        // was, credited or not.
                        let late_success = status == "successful"
                            && matches!(stored.as_str(), "failed" | "cancelled");
                        if !late_success {
                            continue;
                        }
                    }
                    tx.execute(
                        "UPDATE payments SET bark_status = ?2, updated_at = ?3, movement = ?4
                         WHERE id = ?1",
                        params![payment, status, now, movement.json],
                    )?;
                    destination
                }
                _ => {
                    anomaly("partly_known", None)?;
                    continue;
                }
            };
            changed += 1;
            let mut detail = json!({
                "movement": movement.id,
                "received_on": on,
                "method": part.method.name(),
                "sats": part.sats,
                "status": status,
                "destination": destination,
                "bark_created_at": movement.created_at,
            });
            // Issue to payment (`cheerflow-wallet.md` §3.15), from when the
            // wallet first saw it.
            if let Some(destination) = destination {
                let (invoiced_at, expires_at): (i64, i64) = tx.query_row(
                    "SELECT i.created_at, i.expires_at
                     FROM destinations d JOIN invoices i USING (request_id) WHERE d.id = ?1",
                    params![destination],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                let seen = movement
                    .created_at
                    .map_or(now, |created| (created as i64).min(now));
                detail["invoiced_at"] = json!(invoiced_at);
                detail["expires_at"] = json!(expires_at);
                detail["after_invoice"] = json!(seen - invoiced_at);
                detail["late"] = json!(seen > expires_at);
            }
            tx.execute(
                "INSERT INTO events (at, kind, request_id, detail)
                 VALUES (?1, 'payment', (SELECT request_id FROM destinations WHERE id = ?2), ?3)",
                params![now, destination, detail.to_string()],
            )?;
            if let (BarkStatus::Successful, Some(destination)) = (movement.status, destination) {
                settle(&tx, destination, now)?;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Whether an Ark receive's VTXOs are all recorded, from this movement,
    /// with this status: recording it again would change nothing, so
    /// reconcile needn't read them from Bark.
    pub fn ark_receive_recorded(
        &self,
        movement_id: u32,
        status: BarkStatus,
        vtxo_ids: &[String],
    ) -> anyhow::Result<bool> {
        let mut statement = self.conn.prepare(
            "SELECT 1 FROM vtxos v JOIN payments p ON p.id = v.payment
             WHERE v.vtxo_id = ?1 AND p.movement_id = ?2 AND p.bark_status = ?3",
        )?;
        for id in vtxo_ids {
            if !statement.exists(params![id, movement_id, status.name()])? {
                return Ok(false);
            }
        }
        Ok(!vtxo_ids.is_empty())
    }

    /// Credits every successful, attributed payment not yet credited, in the
    /// order they arrived (`cheerflow-wallet.md` §3.9): each Lightning
    /// payment, and each VTXO of an Ark payment. Returns the new credits.
    pub fn credit(&mut self, now: Timestamp) -> anyhow::Result<Vec<Credit>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let uncredited: Vec<(String, String, String, u64)> = tx
            .prepare(
                "SELECT request_id, method, payment_id, sats FROM (
                     SELECT d.request_id, p.method, p.received_on AS payment_id, p.sats,
                            p.first_seen_at, p.id AS payment
                     FROM payments p JOIN destinations d ON d.id = p.destination_id
                     WHERE p.method = 'lightning' AND p.bark_status = 'successful'
                     UNION ALL
                     SELECT d.request_id, p.method, v.vtxo_id, v.sats,
                            p.first_seen_at, p.id
                     FROM vtxos v
                     JOIN payments p ON p.id = v.payment
                     JOIN destinations d ON d.id = p.destination_id
                     WHERE p.method = 'ark' AND p.bark_status = 'successful'
                 )
                 WHERE payment_id NOT IN (SELECT payment_id FROM credits)
                 ORDER BY first_seen_at, payment, payment_id",
            )?
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<Result<_, _>>()?;

        let mut ids = Vec::new();
        for (request_id, method, payment_id, sats) in uncredited {
            let method = Method::from_name(&method).context("an unknown method")?;
            let min: u64 = tx.query_row(
                "SELECT max(min_sats) FROM destinations WHERE request_id = ?1 AND method = ?2",
                params![request_id, method.name()],
                |row| row.get(0),
            )?;
            let (amount, denomination, invoiced, min_vtxo, max_vtxos): (
                String,
                String,
                u64,
                u64,
                Option<u32>,
            ) = tx.query_row(
                "SELECT r.amount, r.denomination, i.sats, r.min_vtxo, r.max_vtxos
                 FROM requests r JOIN invoices i ON i.request_id = r.request_id
                 WHERE r.request_id = ?1",
                params![request_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )?;
            let vtxo_limits = VtxoLimits {
                min: Sats::new(min_vtxo).context("a min_vtxo out of range")?,
                max: max_vtxos,
            };
            let sats_paid = Sats::new(sats).context("a payment out of range")?;
            let decision = tally(&tx, &request_id)?.credit(method, sats_paid, min, vtxo_limits);
            let requested = Amount::parse(&amount, &denomination)
                .with_context(|| format!("request {request_id}'s amount"))?;
            let credited = Sats::new(decision.tally.total)
                .zip(Sats::new(invoiced))
                .and_then(|(paid, invoiced)| credit::credited(&requested, paid, invoiced));
            let status = status_name(decision.tally.status());
            let id: i64 = tx.query_row(
                "INSERT INTO credits (request_id, method, payment_id, sats, counted, total_sats,
                                      status, alert, credited, credited_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 RETURNING id",
                params![
                    request_id,
                    method.name(),
                    payment_id,
                    sats,
                    decision.counted,
                    decision.tally.total,
                    status,
                    decision.alert,
                    credited.as_ref().map(Amount::to_value_string),
                    secs(now),
                ],
                |row| row.get(0),
            )?;
            tx.execute(
                "INSERT INTO events (at, kind, request_id, detail) VALUES (?1, 'credited', ?2, ?3)",
                params![
                    secs(now),
                    request_id,
                    json!({
                        "payment": payment_id,
                        "method": method.name(),
                        "sats": sats,
                        "counted": decision.counted,
                        "total": decision.tally.total,
                        "min": decision.tally.min,
                        "status": status,
                        "alert": decision.alert,
                    })
                    .to_string(),
                ],
            )?;
            // Acknowledge it, to the relays the invoice went to.
            tx.execute(
                "INSERT INTO outbox (kind, request_id, credit_id, created_at)
                 VALUES ('acknowledgement', ?1, ?2, ?3)",
                params![request_id, id, secs(now)],
            )?;
            ids.push(id);
        }
        let credits = ids
            .into_iter()
            .map(|id| read_credits(&tx, "c.id = ?1", params![id]).map(|mut c| c.remove(0)))
            .collect::<anyhow::Result<_>>()?;
        tx.commit()?;
        Ok(credits)
    }

    /// A request's credits, in the order they were made.
    pub fn credits(&self, request_id: &str) -> anyhow::Result<Vec<Credit>> {
        read_credits(&self.conn, "c.request_id = ?1", params![request_id])
    }

    /// Whether some credit has no delivery to `sink` yet, so preparing may
    /// need a rate.
    pub fn has_undelivered(&self, sink: &str) -> anyhow::Result<bool> {
        Ok(self.conn.query_row(
            &format!("SELECT EXISTS (SELECT 1 FROM credits c WHERE {UNDELIVERED})"),
            params![sink],
            |row| row.get(0),
        )?)
    }

    /// Decides every credit with no delivery to `sink` yet, in the order
    /// they were made (`delivery::streamlabs::decide`), and records each decision that
    /// isn't to wait: a donation to post, `pending`, or a skip. `quote` is
    /// the current rate for the settings' fallback currency, if one could be
    /// had. Returns every decision, by credit id.
    pub fn prepare_deliveries(
        &mut self,
        sink: &str,
        settings: &delivery::Settings,
        quote: Option<&Quote>,
        now: Timestamp,
        grace: u64,
    ) -> anyhow::Result<Vec<(i64, Decision)>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ids: Vec<i64> = tx
            .prepare(&format!(
                "SELECT c.id FROM credits c WHERE {UNDELIVERED} ORDER BY c.id"
            ))?
            .query_map(params![sink], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let mut decisions = Vec::new();
        for id in ids {
            let undelivered = undelivered(&tx, sink, id, now, grace)?;
            let decision = streamlabs::decide(&undelivered, settings, quote, now);
            let request_id = &undelivered.credit.request_id;
            match &decision {
                Decision::Wait(_) => {}
                Decision::Skip(reason) => {
                    tx.execute(
                        "INSERT INTO deliveries (credit_id, sink, request_id, state, reason,
                                                 prepared_at)
                         VALUES (?1, ?2, ?3, 'skipped', ?4, ?5)",
                        params![id, sink, request_id, reason, secs(now)],
                    )?;
                }
                Decision::Post(donation) => {
                    tx.execute(
                        "INSERT INTO deliveries (credit_id, sink, request_id, state, reason, name,
                                                 message, identifier, currency, amount_minor,
                                                 amount, sats, alert, quote, prepared_at)
                         VALUES (?1, ?2, ?3, 'pending', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                                 ?13, ?14)",
                        params![
                            id,
                            sink,
                            request_id,
                            donation.reason,
                            donation.name,
                            donation.message,
                            donation.identifier,
                            donation.currency.code(),
                            donation.amount_minor,
                            donation.amount(),
                            donation.sats,
                            donation.alert,
                            donation.rate.as_ref().map(quote_json),
                            secs(now),
                        ],
                    )?;
                }
            }
            if !matches!(decision, Decision::Wait(_)) {
                let detail = match &decision {
                    Decision::Post(donation) => json!({
                        "sink": sink,
                        "credit": id,
                        "post": donation.amount(),
                        "currency": donation.currency.code(),
                        "alert": donation.alert,
                        "reason": donation.reason,
                    }),
                    Decision::Skip(reason) => json!({ "sink": sink, "credit": id, "skip": reason }),
                    Decision::Wait(_) => unreachable!(),
                };
                tx.execute(
                    "INSERT INTO events (at, kind, request_id, detail)
                     VALUES (?1, 'delivery', ?2, ?3)",
                    params![secs(now), request_id, detail.to_string()],
                )?;
            }
            decisions.push((id, decision));
        }
        tx.commit()?;
        Ok(decisions)
    }
}

impl Ledger {
    /// Donations to `sink` not yet settled: `pending`, and `posting` ones
    /// whose outcome is unknown, oldest first.
    pub fn open_posts(&self, sink: &str) -> anyhow::Result<Vec<OpenPost>> {
        let mut statement = self.conn.prepare(
            "SELECT d.id, d.state, d.name, d.message, d.identifier, d.currency, d.amount,
                    d.alert, d.sent_created_at, r.received_at, d.last_attempt
             FROM deliveries d JOIN requests r ON r.request_id = d.request_id
             WHERE d.sink = ?1 AND d.state IN ('pending', 'posting')
             ORDER BY d.id",
        )?;
        let rows = statement.query_map(params![sink], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, bool>(7)?,
                row.get::<_, Option<u64>>(8)?,
                row.get::<_, u64>(9)?,
                row.get::<_, Option<u64>>(10)?,
            ))
        })?;
        let mut posts = Vec::new();
        for row in rows {
            let (
                id,
                state,
                name,
                message,
                identifier,
                currency,
                amount,
                alert,
                sent,
                received,
                last,
            ) = row?;
            posts.push(OpenPost {
                id,
                posting: state == "posting",
                name,
                message,
                identifier,
                currency: Currency::from_code(&currency).context("a delivery's currency")?,
                amount,
                alert,
                sent_created_at: sent.map(Timestamp::from_secs),
                request_received_at: Timestamp::from_secs(received),
                last_attempt: last.map(Timestamp::from_secs),
            });
        }
        Ok(posts)
    }

    /// Records the intent to post donation `id` before posting it: its
    /// state becomes `posting`, with the `created_at` it is sent with and
    /// whether it alerts after all. The `created_at` is distinct from every
    /// other sent to `sink`, so the donation can be found again: the one it
    /// was given before, if any, else the later of `now` and one second
    /// after the latest.
    pub fn start_post(
        &mut self,
        sink: &str,
        id: i64,
        alert: bool,
        now: Timestamp,
    ) -> anyhow::Result<Timestamp> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let given: Option<u64> = tx.query_row(
            "SELECT sent_created_at FROM deliveries WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )?;
        let created_at = match given {
            Some(given) => given,
            None => {
                let latest: Option<u64> = tx.query_row(
                    "SELECT max(sent_created_at) FROM deliveries WHERE sink = ?1",
                    params![sink],
                    |row| row.get(0),
                )?;
                latest.map_or(now.as_secs(), |latest| now.as_secs().max(latest + 1))
            }
        };
        tx.execute(
            "UPDATE deliveries
             SET state = 'posting', sent_created_at = ?2, attempts = attempts + 1,
                 last_attempt = ?3,
                 reason = CASE WHEN alert AND NOT ?4 THEN 'old' ELSE reason END,
                 alert = alert AND ?4
             WHERE id = ?1 AND state IN ('pending', 'posting')",
            params![id, created_at, secs(now), alert],
        )?;
        tx.commit()?;
        Ok(Timestamp::from_secs(created_at))
    }

    /// Records how posting donation `id` ended.
    pub fn end_post(
        &mut self,
        id: i64,
        outcome: &PostOutcome,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        let (state, remote_id, error) = match outcome {
            PostOutcome::Posted(remote_id) => ("posted", Some(remote_id.as_str()), None),
            PostOutcome::Retry(error) => ("pending", None, Some(error.as_str())),
            PostOutcome::Unknown(error) => ("posting", None, Some(error.as_str())),
            PostOutcome::Failed(error) => ("failed", None, Some(error.as_str())),
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let request_id: String = tx.query_row(
            "UPDATE deliveries
             SET state = ?2, remote_id = coalesce(?3, remote_id), last_error = ?4,
                 posted_at = CASE WHEN ?2 = 'posted' THEN ?5 ELSE posted_at END
             WHERE id = ?1
             RETURNING request_id",
            params![id, state, remote_id, error, secs(now)],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO events (at, kind, request_id, detail) VALUES (?1, 'post', ?2, ?3)",
            params![
                secs(now),
                request_id,
                json!({ "delivery": id, "state": state, "remote_id": remote_id, "error": error })
                    .to_string(),
            ],
        )?;
        tx.commit()?;
        Ok(())
    }
}

impl Ledger {
    /// Marks donations to `sink` still not posted `limit` seconds after they
    /// were prepared as stuck, once. Returns how many were newly marked.
    pub fn flag_stuck(&mut self, sink: &str, now: Timestamp, limit: u64) -> anyhow::Result<u32> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stuck: Vec<(i64, String)> = tx
            .prepare(
                "UPDATE deliveries SET stuck_since = ?2
                 WHERE sink = ?1 AND state IN ('pending', 'posting') AND stuck_since IS NULL
                   AND prepared_at <= ?3
                 RETURNING id, request_id",
            )?
            .query_map(params![sink, secs(now), secs(now) - limit as i64], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<Result<_, _>>()?;
        for (id, request_id) in &stuck {
            tx.execute(
                "INSERT INTO events (at, kind, request_id, detail) VALUES (?1, 'stuck', ?2, ?3)",
                params![secs(now), request_id, json!({ "delivery": id }).to_string()],
            )?;
        }
        tx.commit()?;
        Ok(stuck.len() as u32)
    }
}

/// A donation to post, or to find again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPost {
    pub id: i64,
    /// Posting was started; whether the sink created it is unknown.
    pub posting: bool,
    pub name: String,
    pub message: String,
    pub identifier: String,
    pub currency: Currency,
    /// As the sink takes it, e.g. `"5.00"`.
    pub amount: String,
    pub alert: bool,
    pub sent_created_at: Option<Timestamp>,
    pub request_received_at: Timestamp,
    pub last_attempt: Option<Timestamp>,
}

/// How an attempt to post a donation, or to find it again, ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostOutcome {
    /// The sink has it, with this id.
    Posted(String),
    /// Certainly not created, and worth trying again: back to `pending`.
    Retry(String),
    /// Maybe created: stays `posting`, to be looked for before any retry.
    Unknown(String),
    /// Refused by the sink: not retried; for the review queue.
    Failed(String),
}

/// Credits `c` with no delivery to sink `?1`.
pub(crate) const UNDELIVERED: &str =
    "NOT EXISTS (SELECT 1 FROM deliveries d WHERE d.credit_id = c.id AND d.sink = ?1)";

/// What deciding credit `credit_id`'s delivery to `sink` needs.
pub(crate) fn undelivered(
    tx: &Transaction<'_>,
    sink: &str,
    credit_id: i64,
    now: Timestamp,
    grace: u64,
) -> anyhow::Result<Undelivered> {
    let mut undelivered = undelivered_credit(tx, credit_id, now, grace)?;
    let request_id = &undelivered.credit.request_id;
    let posted_sats: u64 = tx.query_row(
        "SELECT coalesce(sum(sats), 0) FROM deliveries
         WHERE request_id = ?1 AND sink = ?2 AND state != 'skipped'",
        params![request_id, sink],
        |row| row.get(0),
    )?;
    let posted: Option<(String, u64)> = tx
        .query_row(
            "SELECT currency, sum(amount_minor) FROM deliveries
             WHERE request_id = ?1 AND sink = ?2 AND state != 'skipped'
             GROUP BY currency ORDER BY min(id) LIMIT 1",
            params![request_id, sink],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    undelivered.posted_sats = posted_sats;
    undelivered.posted = posted
        .map(|(code, minor)| {
            Currency::from_code(&code)
                .map(|currency| (currency, minor))
                .context("a delivery's currency")
        })
        .transpose()?;
    Ok(undelivered)
}

/// What deciding credit `credit_id`'s delivery needs, for any consumer,
/// with nothing yet delivered: the consumer fills in `posted_sats` and
/// `posted` from its own deliveries.
pub(crate) fn undelivered_credit(
    tx: &Transaction<'_>,
    credit_id: i64,
    now: Timestamp,
    grace: u64,
) -> anyhow::Result<Undelivered> {
    let credit = read_credits(tx, "c.id = ?1", params![credit_id])?
        .pop()
        .context("no such credit")?;
    let request_id = &credit.request_id;
    let (received_at, rumor, amount, denomination, expires_at): (u64, String, String, String, i64) =
        tx.query_row(
            "SELECT r.received_at, r.rumor, r.amount, r.denomination, i.expires_at
             FROM requests r JOIN invoices i ON i.request_id = r.request_id
             WHERE r.request_id = ?1",
            params![request_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
    let rumor = UnsignedEvent::from_json(&rumor).context("a stored request rumor")?;
    let request = cheerflow_proto::request::Request::from_rumor(&rumor)
        .context("a stored request")?
        .request;
    let min_sats: u64 = tx.query_row(
        "SELECT coalesce(max(min_sats), 0) FROM destinations
         WHERE request_id = ?1 AND method = ?2",
        params![request_id, credit.method.name()],
        |row| row.get(0),
    )?;
    let alert_follows: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM credits WHERE request_id = ?1 AND alert AND id > ?2)",
        params![request_id, credit_id],
        |row| row.get(0),
    )?;
    Ok(Undelivered {
        requested: Amount::parse(&amount, &denomination)
            .with_context(|| format!("request {request_id}'s amount"))?,
        credit,
        request_received_at: Timestamp::from_secs(received_at),
        name: request.name,
        message: request.message,
        payer: request.payer,
        min_sats,
        expired: expires_at < secs(now) - grace as i64,
        alert_follows,
        posted_sats: 0,
        posted: None,
    })
}

/// A quote as `invoices.quote` and `deliveries.quote` store it.
pub(crate) fn quote_json(quote: &Quote) -> String {
    json!({
        "rate": quote.rate.to_value_string(),
        "currency": quote.currency.code(),
        "timestamp": quote.timestamp.as_secs(),
        "sources": quote.sources,
    })
    .to_string()
}

/// What a request has been credited so far.
fn tally(tx: &Transaction<'_>, request_id: &str) -> anyhow::Result<Tally> {
    let (total, vtxos, accepted, min) = tx.query_row(
        "SELECT coalesce(sum(CASE WHEN counted THEN sats END), 0),
                count(CASE WHEN counted AND method = 'ark' THEN 1 END),
                coalesce(max(status = 'accepted'), 0),
                (SELECT coalesce(max(min_sats), 0) FROM destinations
                 WHERE request_id = ?1
                   AND method IN (SELECT method FROM credits
                                  WHERE request_id = ?1 AND counted))
         FROM credits WHERE request_id = ?1",
        params![request_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    Ok(Tally {
        total,
        vtxos,
        min,
        accepted,
    })
}

pub(crate) fn read_credits(
    conn: &Connection,
    condition: &str,
    params: impl rusqlite::Params,
) -> anyhow::Result<Vec<Credit>> {
    let mut statement = conn.prepare(&format!(
        "SELECT c.id, c.request_id, c.method, c.payment_id, c.sats, c.counted, c.total_sats,
                c.status, c.alert, c.credited, r.denomination
         FROM credits c JOIN requests r ON r.request_id = c.request_id
         WHERE {condition} ORDER BY c.id"
    ))?;
    let rows = statement.query_map(params, |row| {
        let method: String = row.get(2)?;
        let status: String = row.get(7)?;
        let credited: Option<String> = row.get(9)?;
        let denomination: String = row.get(10)?;
        let credit = Credit {
            id: row.get(0)?,
            request_id: row.get(1)?,
            method: Method::Ark,
            payment_id: row.get(3)?,
            sats: row.get(4)?,
            counted: row.get(5)?,
            total: row.get(6)?,
            status: ReceiptStatus::BelowMin,
            alert: row.get(8)?,
            credited: None,
        };
        Ok((credit, method, status, credited, denomination))
    })?;
    let mut credits = Vec::new();
    for row in rows {
        let (mut credit, method, status, credited, denomination) = row?;
        credit.method = Method::from_name(&method).context("an unknown method")?;
        credit.status = match status.as_str() {
            "accepted" => ReceiptStatus::Accepted,
            "below_min" => ReceiptStatus::BelowMin,
            _ => bail!("unknown credit status {status}"),
        };
        credit.credited = credited
            .map(|value| Amount::parse(&value, &denomination))
            .transpose()
            .context("a credited amount")?;
        credits.push(credit);
    }
    Ok(credits)
}

fn status_name(status: ReceiptStatus) -> &'static str {
    match status {
        ReceiptStatus::Accepted => "accepted",
        ReceiptStatus::BelowMin => "below_min",
    }
}

/// The destination a payment paid: by address for Ark, by payment hash for
/// Lightning.
/// The payments already holding any of `ids` (a Lightning payment hash, or
/// an Ark payment's VTXOs), each with how many of `ids` it holds.
fn known_payments(
    tx: &Transaction<'_>,
    method: Method,
    ids: &[&str],
) -> anyhow::Result<Vec<(i64, usize)>> {
    let query = match method {
        Method::Lightning => {
            "SELECT id FROM payments WHERE method = 'lightning' AND received_on = ?1"
        }
        Method::Ark => "SELECT payment FROM vtxos WHERE vtxo_id = ?1",
    };
    let mut statement = tx.prepare(query)?;
    let mut known: Vec<(i64, usize)> = Vec::new();
    for id in ids {
        if let Some(payment) = statement
            .query_row(params![id], |row| row.get::<_, i64>(0))
            .optional()?
        {
            match known.iter_mut().find(|(found, _)| *found == payment) {
                Some((_, count)) => *count += 1,
                None => known.push((payment, 1)),
            }
        }
    }
    Ok(known)
}

/// Records a `payment_anomaly` event, unless the same one is recorded
/// already: reconcile reads Bark's whole history on every pass.
fn payment_anomaly(
    tx: &Transaction<'_>,
    now: i64,
    detail: serde_json::Value,
) -> anyhow::Result<()> {
    let detail = detail.to_string();
    let recorded = tx
        .prepare("SELECT 1 FROM events WHERE kind = 'payment_anomaly' AND detail = ?1")?
        .exists(params![detail])?;
    if !recorded {
        tx.execute(
            "INSERT INTO events (at, kind, detail) VALUES (?1, 'payment_anomaly', ?2)",
            params![now, detail],
        )?;
    }
    Ok(())
}

fn find_destination(tx: &Transaction<'_>, method: Method, on: &str) -> anyhow::Result<Option<i64>> {
    let query = match method {
        Method::Ark => {
            "SELECT d.id FROM destinations d JOIN address_pool a ON a.key_index = d.key_index
             WHERE a.address = ?1"
        }
        Method::Lightning => "SELECT id FROM destinations WHERE payment_hash = ?1",
    };
    Ok(tx
        .query_row(query, params![on], |row| row.get(0))
        .optional()?)
}

/// Marks a destination paid after a successful payment, and its request paid
/// once successful payments cover the invoice.
pub(crate) fn settle(tx: &Transaction<'_>, destination: i64, now: i64) -> anyhow::Result<()> {
    // A Lightning payment that beat its cancel is still paid (C1), and a
    // receive marked cancelled because it left Bark's pending list may have
    // completed. A late payment leaves an expired destination expired, so
    // crediting can tell.
    tx.execute(
        "UPDATE destinations SET state = 'paid', updated_at = ?2
         WHERE id = ?1 AND state IN ('active', 'cancel_requested', 'cancelled')",
        params![destination, now],
    )?;
    let (request_id, paid, invoiced, state): (String, i64, i64, String) = tx.query_row(
        "SELECT r.request_id,
                (SELECT coalesce(sum(p.sats), 0) FROM payments p
                 JOIN destinations d ON d.id = p.destination_id
                 WHERE d.request_id = r.request_id AND p.bark_status = 'successful'),
                i.sats, r.state
         FROM requests r JOIN invoices i ON i.request_id = r.request_id
         WHERE r.request_id = (SELECT request_id FROM destinations WHERE id = ?1)",
        params![destination],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    if paid < invoiced || state == "paid" {
        return Ok(());
    }
    tx.execute(
        "UPDATE requests SET state = 'paid' WHERE request_id = ?1",
        params![request_id],
    )?;
    tx.execute(
        "UPDATE destinations SET state = 'cancel_requested', updated_at = ?2
         WHERE request_id = ?1 AND method = 'lightning' AND state = 'active'",
        params![request_id, now],
    )?;
    tx.execute(
        "INSERT INTO events (at, kind, request_id, detail) VALUES (?1, 'paid', ?2, ?3)",
        params![now, request_id, json!({ "sats": paid }).to_string()],
    )?;
    Ok(())
}

/// Moves a free pool address to assigned, returning its key index.
fn assign(tx: &Transaction<'_>, address: &str) -> anyhow::Result<u32> {
    let key_index: Option<u32> = tx
        .query_row(
            "UPDATE address_pool SET state = 'assigned'
             WHERE address = ?1 AND state = 'free' RETURNING key_index",
            params![address],
            |row| row.get(0),
        )
        .optional()?;
    key_index.with_context(|| format!("{address} isn't a free address in the pool"))
}

/// Times are stored as Unix seconds.
pub(crate) fn secs(time: Timestamp) -> i64 {
    time.as_secs() as i64
}

/// An `a` tag's value, `<kind>:<pubkey>:<identifier>`.
fn coordinate(coordinate: &Coordinate) -> String {
    format!(
        "{}:{}:{}",
        coordinate.kind.as_u16(),
        coordinate.public_key.to_hex(),
        coordinate.identifier
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;
    use std::str::FromStr;
    use std::time::Duration;

    use bitcoin::hashes::{Hash, sha256};
    use bitcoin::secp256k1::{Secp256k1, SecretKey};
    use cheerflow_proto::amount::{Amount, Rate, Sats};
    use cheerflow_proto::reply::{ArkDestination, Bolt11, Invoice, Quote};
    use cheerflow_proto::request::Request;
    use lightning_invoice::{Currency as LnNetwork, InvoiceBuilder, PaymentSecret};
    use nostr::event::Kind;
    use nostr::key::Keys;

    use super::*;
    use crate::user_value::{
        AcceptOnStreamStart, BackupFolder, BackupFolderDeclinedAt, BlockedWords, RestoredAt,
        SessionsFollowObs,
    };

    /// A ledger file in a fresh temporary directory, removed on drop.
    pub(crate) struct TempLedger {
        dir: PathBuf,
    }

    impl TempLedger {
        pub(crate) fn new(name: &str) -> TempLedger {
            let dir = std::env::temp_dir()
                .join(format!("cheerflow-ledger-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempLedger { dir }
        }

        pub(crate) fn path(&self) -> PathBuf {
            self.dir.join("cheerflow.sqlite3")
        }
    }

    impl Drop for TempLedger {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    pub(crate) fn identity() -> Identity {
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
    #[cfg(unix)]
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
                "INSERT INTO requests VALUES ('r', 0, '{}', 'p', 'q', 'e', '5', 'USD', 1000, 5, 'open');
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

    fn keys(n: u8) -> Keys {
        Keys::parse(&format!("{n:064x}")).unwrap()
    }

    const NOW: u64 = 1_761_068_702;

    /// A request for `amount` in `denomination`, as received.
    fn request_for(amount: &str, denomination: &str) -> (ReceivedRequest, String) {
        let request = Request {
            payer: keys(3).public_key(),
            created_at: Timestamp::from_secs(NOW),
            service: keys(2).public_key(),
            endpoint: Coordinate::new(Kind::from_u16(32842), keys(1).public_key())
                .identifier("main"),
            reply_key: keys(4).public_key(),
            amount: Amount::parse(amount, denomination).unwrap(),
            name: None,
            live_event: None,
            message: "gm".to_owned(),
        };
        let rumor = request.to_rumor();
        let received = ReceivedRequest {
            id: rumor.compute_id(),
            request,
        };
        (received, rumor.as_json())
    }

    /// A signed BOLT11 invoice for `sats`, made reproducibly from `seed`.
    fn bolt11(sats: u64, seed: u8) -> Bolt11 {
        let secp = Secp256k1::new();
        let node_key = SecretKey::from_slice(&[0x11; 32]).unwrap();
        let text = InvoiceBuilder::new(LnNetwork::Regtest)
            .description("cheer".to_owned())
            .payment_hash(sha256::Hash::hash(&[seed; 32]))
            .payment_secret(PaymentSecret([seed ^ 0xff; 32]))
            .duration_since_epoch(Duration::from_secs(NOW))
            .min_final_cltv_expiry_delta(144)
            .amount_milli_satoshis(sats * 1000)
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &node_key))
            .unwrap()
            .to_string();
        Bolt11::parse(&text).unwrap()
    }

    fn usd_quote() -> Quote {
        let Denomination::Fiat(currency) = Denomination::parse("USD").unwrap() else {
            unreachable!()
        };
        Quote {
            rate: Rate::parse("105000").unwrap(),
            currency,
            timestamp: Timestamp::from_secs(NOW - 30),
            sources: "median:test".to_owned(),
        }
    }

    fn invoice_reply(received: &ReceivedRequest, invoice: Invoice) -> Reply {
        Reply::invoice(
            &received.reply_target(),
            Timestamp::from_secs(NOW + 1),
            invoice,
        )
    }

    fn ark(address: &str) -> ArkDestination {
        ArkDestination {
            address: address.to_owned(),
            label: None,
        }
    }

    fn relays() -> Vec<RelayUrl> {
        vec![RelayUrl::parse("ws://127.0.0.1:28777").unwrap()]
    }

    /// A ledger with free pool addresses `tark-<i>` at indices 3, 4 and 5.
    fn with_pool(temp: &TempLedger) -> Ledger {
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        for i in [5, 3, 4] {
            ledger
                .add_to_pool(i, &format!("tark-{i}"), Timestamp::from_secs(NOW))
                .unwrap();
        }
        ledger
    }

    fn count(ledger: &Ledger, table: &str) -> i64 {
        ledger
            .conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[test]
    fn records_a_request() {
        let temp = TempLedger::new("record");
        let mut ledger = with_pool(&temp);
        let (received, rumor) = request_for("5.00", "USD");
        let free = ledger.free_address().unwrap().unwrap();
        assert_eq!(free.key_index, 3, "the lowest index first");
        let reply = invoice_reply(
            &received,
            Invoice {
                amount: Sats::new(4762).unwrap(),
                bolt11: Some(bolt11(4762, 1)),
                ark: vec![ark(&free.address)],
                quotes: vec![usd_quote()],
                expiration: Timestamp::from_secs(NOW + 600),
            },
        );
        assert!(!ledger.is_answered(&received.id).unwrap());
        ledger
            .record_request(&NewRequest {
                received: &received,
                rumor: &rumor,
                received_at: Timestamp::from_secs(NOW),
                reply: &reply,
                relays: &relays(),
                min_sats: &[],
                vtxo_limits: credit::DESIGNED,
                admission: Admission::default(),
            })
            .unwrap();

        assert!(ledger.is_answered(&received.id).unwrap());
        assert_eq!(ledger.free_address().unwrap().unwrap().key_index, 4);
        let (stored, rumor_id, quote): (String, String, String) = ledger
            .conn
            .query_row("SELECT rumor, rumor_id, quote FROM invoices", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        let sent = reply.to_rumor();
        assert_eq!(stored, sent.as_json(), "stored as it will be sent");
        assert_eq!(rumor_id, sent.id.unwrap().to_hex());
        assert!(quote.contains("\"rate\":\"105000\""), "{quote}");
        let methods: Vec<String> = ledger
            .conn
            .prepare("SELECT method FROM destinations ORDER BY method")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(methods, ["ark", "lightning"]);
        let relays = ledger
            .pending_replies(Timestamp::from_secs(0), 0, 0)
            .unwrap();
        assert_eq!(relays.len(), 1);
        assert_eq!(relays[0].relays, ["ws://127.0.0.1:28777"]);
        assert_eq!(count(&ledger, "events"), 1);
    }

    #[test]
    fn a_btc_request_has_no_quote() {
        let temp = TempLedger::new("btc");
        let mut ledger = with_pool(&temp);
        let (received, rumor) = request_for("0.00002100", "BTC");
        let reply = invoice_reply(
            &received,
            Invoice {
                amount: Sats::new(2100).unwrap(),
                bolt11: Some(bolt11(2100, 2)),
                ark: Vec::new(),
                quotes: vec![usd_quote()],
                expiration: Timestamp::from_secs(NOW + 600),
            },
        );
        ledger
            .record_request(&NewRequest {
                received: &received,
                rumor: &rumor,
                received_at: Timestamp::from_secs(NOW),
                reply: &reply,
                relays: &relays(),
                min_sats: &[],
                vtxo_limits: credit::DESIGNED,
                admission: Admission::default(),
            })
            .unwrap();
        let quote: Option<String> = ledger
            .conn
            .query_row("SELECT quote FROM invoices", [], |row| row.get(0))
            .unwrap();
        assert_eq!(quote, None);
        assert_eq!(count(&ledger, "destinations"), 1);
    }

    #[test]
    fn records_nothing_when_any_part_fails() {
        let temp = TempLedger::new("atomic");
        let mut ledger = with_pool(&temp);
        let (received, rumor) = request_for("5.00", "USD");
        let record = |ledger: &mut Ledger, addresses: &[&str]| {
            let reply = invoice_reply(
                &received,
                Invoice {
                    amount: Sats::new(4762).unwrap(),
                    bolt11: Some(bolt11(4762, 3)),
                    ark: addresses.iter().map(|address| ark(address)).collect(),
                    quotes: vec![usd_quote()],
                    expiration: Timestamp::from_secs(NOW + 600),
                },
            );
            ledger.record_request(&NewRequest {
                received: &received,
                rumor: &rumor,
                received_at: Timestamp::from_secs(NOW),
                reply: &reply,
                relays: &relays(),
                min_sats: &[],
                vtxo_limits: credit::DESIGNED,
                admission: Admission::default(),
            })
        };

        // The second address isn't in the pool.
        assert!(record(&mut ledger, &["tark-3", "tark-9"]).is_err());
        for table in ["requests", "invoices", "destinations", "outbox", "events"] {
            assert_eq!(count(&ledger, table), 0, "{table}");
        }
        assert_eq!(ledger.free_address().unwrap().unwrap().key_index, 3);

        record(&mut ledger, &["tark-3"]).unwrap();
        // A replay, even offering another address, records nothing more.
        assert!(record(&mut ledger, &["tark-4"]).is_err());
        assert_eq!(count(&ledger, "requests"), 1);
        assert_eq!(ledger.free_address().unwrap().unwrap().key_index, 4);
        // Nor can another request take an assigned address.
        let (other, other_rumor) = request_for("6.00", "USD");
        let reply = invoice_reply(
            &other,
            Invoice {
                amount: Sats::new(5714).unwrap(),
                bolt11: None,
                ark: vec![ark("tark-3")],
                quotes: vec![usd_quote()],
                expiration: Timestamp::from_secs(NOW + 600),
            },
        );
        assert!(
            ledger
                .record_request(&NewRequest {
                    received: &other,
                    rumor: &other_rumor,
                    received_at: Timestamp::from_secs(NOW),
                    reply: &reply,
                    relays: &relays(),
                    min_sats: &[],
                    vtxo_limits: credit::DESIGNED,
                    admission: Admission::default(),
                })
                .is_err()
        );
        assert_eq!(count(&ledger, "requests"), 1);
    }

    #[test]
    fn refuses_a_reply_to_another_request() {
        let temp = TempLedger::new("mismatch");
        let mut ledger = with_pool(&temp);
        let (received, rumor) = request_for("5.00", "USD");
        let (other, _) = request_for("6.00", "USD");
        let reply = invoice_reply(
            &other,
            Invoice {
                amount: Sats::new(4762).unwrap(),
                bolt11: Some(bolt11(4762, 4)),
                ark: Vec::new(),
                quotes: vec![usd_quote()],
                expiration: Timestamp::from_secs(NOW + 600),
            },
        );
        assert!(
            ledger
                .record_request(&NewRequest {
                    received: &received,
                    rumor: &rumor,
                    received_at: Timestamp::from_secs(NOW),
                    reply: &reply,
                    relays: &relays(),
                    min_sats: &[],
                    vtxo_limits: credit::DESIGNED,
                    admission: Admission::default(),
                })
                .is_err()
        );
        assert_eq!(count(&ledger, "requests"), 0);
    }

    /// Records a USD request for 4762 sats offering `tark-3` and a Lightning
    /// invoice, returning the request id and the invoice's payment hash.
    fn invoiced(ledger: &mut Ledger) -> (String, String) {
        invoiced_with_min(ledger, &[])
    }

    /// As [`invoiced`], with these minimums.
    fn invoiced_with_min(ledger: &mut Ledger, min_sats: &[(Method, Sats)]) -> (String, String) {
        invoiced_with(ledger, min_sats, credit::DESIGNED)
    }

    /// As [`invoiced`], with these minimums and Ark VTXO limits.
    fn invoiced_with(
        ledger: &mut Ledger,
        min_sats: &[(Method, Sats)],
        vtxo_limits: VtxoLimits,
    ) -> (String, String) {
        invoiced_as(ledger, min_sats, vtxo_limits, ("5.00", "USD"))
    }

    /// As [`invoiced_with`], for a request of this amount (still invoiced
    /// 4,762 sats).
    fn invoiced_as(
        ledger: &mut Ledger,
        min_sats: &[(Method, Sats)],
        vtxo_limits: VtxoLimits,
        (amount, denomination): (&str, &str),
    ) -> (String, String) {
        let (received, rumor) = request_for(amount, denomination);
        let bolt11 = bolt11(4762, 5);
        let payment_hash = bolt11.invoice().payment_hash().to_string();
        let reply = invoice_reply(
            &received,
            Invoice {
                amount: Sats::new(4762).unwrap(),
                bolt11: Some(bolt11),
                ark: vec![ark("tark-3")],
                quotes: vec![usd_quote()],
                expiration: Timestamp::from_secs(NOW + 600),
            },
        );
        ledger
            .record_request(&NewRequest {
                received: &received,
                rumor: &rumor,
                received_at: Timestamp::from_secs(NOW),
                reply: &reply,
                relays: &relays(),
                min_sats,
                vtxo_limits,
                admission: Admission::default(),
            })
            .unwrap();
        (received.id.to_hex(), payment_hash)
    }

    fn movement(
        id: u32,
        status: BarkStatus,
        parts: &[(Method, Option<&str>, u64)],
    ) -> IncomingMovement {
        IncomingMovement {
            id,
            status,
            created_at: None,
            received_on: parts
                .iter()
                .enumerate()
                .map(|(i, (method, on, sats))| ReceivedOn {
                    method: *method,
                    on: on.map(str::to_owned),
                    sats: *sats,
                    // An Ark part arrives as one VTXO.
                    vtxos: match method {
                        Method::Ark => vec![ReceivedVtxo {
                            id: format!("{id:064x}:{i}"),
                            sats: *sats,
                        }],
                        Method::Lightning => Vec::new(),
                    },
                })
                .collect(),
            json: format!("{{\"id\":{id}}}"),
        }
    }

    fn request_state(ledger: &Ledger, request_id: &str) -> String {
        ledger
            .conn
            .query_row(
                "SELECT state FROM requests WHERE request_id = ?1",
                params![request_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn destination_states(ledger: &Ledger) -> Vec<(String, String)> {
        ledger
            .conn
            .prepare("SELECT method, state FROM destinations ORDER BY method")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn states(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(method, state)| (method.to_string(), state.to_string()))
            .collect()
    }

    const LATER: Timestamp = Timestamp::from_secs(NOW + 60);

    #[test]
    fn an_ark_payment_covering_the_invoice_pays_the_request() {
        let temp = TempLedger::new("ark-paid");
        let mut ledger = with_pool(&temp);
        let (request_id, _) = invoiced(&mut ledger);

        let partial = movement(
            1,
            BarkStatus::Successful,
            &[(Method::Ark, Some("tark-3"), 2000)],
        );
        assert_eq!(ledger.record_movement(&partial, LATER).unwrap(), 1);
        assert_eq!(request_state(&ledger, &request_id), "open");
        assert_eq!(
            destination_states(&ledger),
            states(&[("ark", "paid"), ("lightning", "active")])
        );

        let rest = movement(
            2,
            BarkStatus::Successful,
            &[(Method::Ark, Some("tark-3"), 2762)],
        );
        assert_eq!(ledger.record_movement(&rest, LATER).unwrap(), 1);
        assert_eq!(request_state(&ledger, &request_id), "paid");
        // C1: the Lightning receive is to be cancelled.
        assert_eq!(
            destination_states(&ledger),
            states(&[("ark", "paid"), ("lightning", "cancel_requested")])
        );

        // Recording again changes nothing.
        assert_eq!(ledger.record_movement(&partial, LATER).unwrap(), 0);
        assert_eq!(ledger.record_movement(&rest, LATER).unwrap(), 0);
        assert_eq!(count(&ledger, "payments"), 2);
    }

    #[test]
    fn a_lightning_payment_moves_from_pending_to_successful() {
        let temp = TempLedger::new("lightning");
        let mut ledger = with_pool(&temp);
        let (request_id, hash) = invoiced(&mut ledger);

        let pending = movement(
            1,
            BarkStatus::Pending,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        assert_eq!(ledger.record_movement(&pending, LATER).unwrap(), 1);
        assert_eq!(request_state(&ledger, &request_id), "open");

        let done = movement(
            1,
            BarkStatus::Successful,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        assert_eq!(ledger.record_movement(&done, LATER).unwrap(), 1);
        assert_eq!(request_state(&ledger, &request_id), "paid");
        assert_eq!(
            destination_states(&ledger),
            states(&[("ark", "active"), ("lightning", "paid")])
        );

        // A terminal status doesn't move back.
        assert_eq!(ledger.record_movement(&pending, LATER).unwrap(), 0);
        assert_eq!(count(&ledger, "payments"), 1);
    }

    #[test]
    fn a_lightning_payment_that_beats_its_cancel_is_recorded() {
        let temp = TempLedger::new("race");
        let mut ledger = with_pool(&temp);
        let (request_id, hash) = invoiced(&mut ledger);

        let by_ark = movement(
            1,
            BarkStatus::Successful,
            &[(Method::Ark, Some("tark-3"), 4762)],
        );
        ledger.record_movement(&by_ark, LATER).unwrap();
        let by_lightning = movement(
            2,
            BarkStatus::Successful,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        assert_eq!(ledger.record_movement(&by_lightning, LATER).unwrap(), 1);
        assert_eq!(request_state(&ledger, &request_id), "paid");
        assert_eq!(
            destination_states(&ledger),
            states(&[("ark", "paid"), ("lightning", "paid")])
        );
    }

    #[test]
    fn unknown_payments_are_kept_unattributed() {
        let temp = TempLedger::new("unknown");
        let mut ledger = with_pool(&temp);
        invoiced(&mut ledger);

        // One movement paying our address and one we never offered, then an
        // Ark receive Bark couldn't match to an address.
        let mixed = movement(
            1,
            BarkStatus::Successful,
            &[
                (Method::Ark, Some("tark-3"), 100),
                (Method::Ark, Some("tark-4"), 200),
            ],
        );
        assert_eq!(ledger.record_movement(&mixed, LATER).unwrap(), 2);
        let bare = movement(2, BarkStatus::Successful, &[(Method::Ark, None, 300)]);
        assert_eq!(ledger.record_movement(&bare, LATER).unwrap(), 1);

        let unattributed: i64 = ledger
            .conn
            .query_row(
                "SELECT count(*) FROM payments WHERE destination_id IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unattributed, 2);
        assert_eq!(count(&ledger, "payments"), 3);
    }

    /// `movement`, with these VTXO ids for its one Ark part.
    fn with_vtxos(mut movement: IncomingMovement, ids: &[&str]) -> IncomingMovement {
        let part = &mut movement.received_on[0];
        part.vtxos = ids
            .iter()
            .map(|id| ReceivedVtxo {
                id: (*id).to_owned(),
                sats: part.sats / ids.len() as u64,
            })
            .collect();
        movement
    }

    /// The `payment_anomaly` events' reasons, in order.
    fn anomalies(ledger: &Ledger) -> Vec<String> {
        ledger
            .conn
            .prepare(
                "SELECT json_extract(detail, '$.reason') FROM events
                 WHERE kind = 'payment_anomaly' ORDER BY id",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// A new Bark database numbers its movements from 1 again (E28): a new
    /// payment under a movement id the ledger has seen is still new.
    #[test]
    fn a_new_payment_under_a_seen_movement_id_is_recorded() {
        let temp = TempLedger::new("reused-id");
        let mut ledger = with_pool(&temp);
        let (request_id, hash) = invoiced(&mut ledger);
        let old = with_vtxos(
            movement(
                1,
                BarkStatus::Successful,
                &[(Method::Ark, Some("tark-4"), 700)],
            ),
            &["aa:0"],
        );
        assert_eq!(ledger.record_movement(&old, LATER).unwrap(), 1);

        let new_ark = with_vtxos(
            movement(
                1,
                BarkStatus::Successful,
                &[(Method::Ark, Some("tark-3"), 2000)],
            ),
            &["bb:0"],
        );
        assert_eq!(ledger.record_movement(&new_ark, LATER).unwrap(), 1);
        let new_lightning = movement(
            1,
            BarkStatus::Successful,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        assert_eq!(ledger.record_movement(&new_lightning, LATER).unwrap(), 1);
        assert_eq!(count(&ledger, "payments"), 3);
        assert_eq!(request_state(&ledger, &request_id), "paid");
        assert!(anomalies(&ledger).is_empty());
        assert_eq!(ledger.credit(LATER).unwrap().len(), 2);
    }

    /// A payment is known by its ids, whatever movement it comes in: seen in
    /// another movement, it's an anomaly, recorded once, and changes nothing.
    #[test]
    fn a_known_payment_in_another_movement_is_an_anomaly() {
        let temp = TempLedger::new("another-movement");
        let mut ledger = with_pool(&temp);
        let (_, hash) = invoiced(&mut ledger);
        let ark = with_vtxos(
            movement(
                1,
                BarkStatus::Successful,
                &[(Method::Ark, Some("tark-3"), 2000)],
            ),
            &["aa:0", "aa:1"],
        );
        let lightning = movement(
            2,
            BarkStatus::Pending,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        ledger.record_movement(&ark, LATER).unwrap();
        ledger.record_movement(&lightning, LATER).unwrap();

        let ark_again = with_vtxos(
            movement(
                7,
                BarkStatus::Successful,
                &[(Method::Ark, Some("tark-3"), 2000)],
            ),
            &["aa:0", "aa:1"],
        );
        let lightning_done = movement(
            8,
            BarkStatus::Successful,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        for _ in 0..2 {
            assert_eq!(ledger.record_movement(&ark_again, LATER).unwrap(), 0);
            assert_eq!(ledger.record_movement(&lightning_done, LATER).unwrap(), 0);
        }
        assert_eq!(anomalies(&ledger), ["another_movement", "another_movement"]);
        assert_eq!(count(&ledger, "payments"), 2);
        let status: String = ledger
            .conn
            .query_row(
                "SELECT bark_status FROM payments WHERE method = 'lightning'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "pending", "not moved by another movement");
    }

    /// A final status never changes, except to a late success: that is
    /// credited, and both are anomalies.
    #[test]
    fn a_final_status_changing_is_an_anomaly() {
        let temp = TempLedger::new("final-changes");
        let mut ledger = with_pool(&temp);
        let (request_id, hash) = invoiced(&mut ledger);
        let failed = movement(
            1,
            BarkStatus::Failed,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        assert_eq!(ledger.record_movement(&failed, LATER).unwrap(), 1);
        assert!(ledger.credit(LATER).unwrap().is_empty());
        let succeeded = movement(
            1,
            BarkStatus::Successful,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        assert_eq!(ledger.record_movement(&succeeded, LATER).unwrap(), 1);
        assert_eq!(ledger.record_movement(&succeeded, LATER).unwrap(), 0);
        assert_eq!(anomalies(&ledger), ["final_status_changed"]);
        assert_eq!(request_state(&ledger, &request_id), "paid");
        assert_eq!(ledger.credit(LATER).unwrap().len(), 1);

        let cancelled = movement(
            1,
            BarkStatus::Cancelled,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        assert_eq!(ledger.record_movement(&cancelled, LATER).unwrap(), 0);
        assert_eq!(ledger.record_movement(&cancelled, LATER).unwrap(), 0);
        assert_eq!(
            anomalies(&ledger),
            ["final_status_changed", "final_status_changed"]
        );
        assert_eq!(request_state(&ledger, &request_id), "paid");
        assert!(ledger.credit(LATER).unwrap().is_empty(), "credited once");
    }

    /// A part with no ids, or only some of whose VTXOs are known, is an
    /// anomaly, not a payment.
    #[test]
    fn parts_without_ids_or_partly_known_are_anomalies() {
        let temp = TempLedger::new("no-ids");
        let mut ledger = with_pool(&temp);
        invoiced(&mut ledger);
        let ark = with_vtxos(
            movement(
                1,
                BarkStatus::Successful,
                &[(Method::Ark, Some("tark-3"), 2000)],
            ),
            &[],
        );
        let lightning = movement(
            2,
            BarkStatus::Successful,
            &[(Method::Lightning, None, 4762)],
        );
        assert_eq!(ledger.record_movement(&ark, LATER).unwrap(), 0);
        assert_eq!(ledger.record_movement(&lightning, LATER).unwrap(), 0);

        let first = with_vtxos(
            movement(
                3,
                BarkStatus::Successful,
                &[(Method::Ark, Some("tark-3"), 2000)],
            ),
            &["aa:0"],
        );
        let overlapping = with_vtxos(
            movement(
                4,
                BarkStatus::Successful,
                &[(Method::Ark, Some("tark-3"), 2000)],
            ),
            &["aa:0", "bb:0"],
        );
        assert_eq!(ledger.record_movement(&first, LATER).unwrap(), 1);
        assert_eq!(ledger.record_movement(&overlapping, LATER).unwrap(), 0);
        assert_eq!(anomalies(&ledger), ["no_ids", "no_ids", "partly_known"]);
        assert_eq!(count(&ledger, "payments"), 1);
        assert_eq!(count(&ledger, "vtxos"), 1);
    }

    #[test]
    fn expires_open_requests_after_the_grace() {
        let temp = TempLedger::new("expire");
        let mut ledger = with_pool(&temp);
        let (request_id, hash) = invoiced(&mut ledger);

        // The invoice expires at NOW + 600; the grace is 60 s.
        assert_eq!(
            ledger.expire(Timestamp::from_secs(NOW + 660), 60).unwrap(),
            0
        );
        assert_eq!(
            ledger.expire(Timestamp::from_secs(NOW + 661), 60).unwrap(),
            1
        );
        assert_eq!(request_state(&ledger, &request_id), "expired");
        assert_eq!(
            destination_states(&ledger),
            states(&[("ark", "expired"), ("lightning", "expired")])
        );
        assert_eq!(
            ledger.lightning_state(&hash).unwrap(),
            Some(DestinationState::Expired)
        );
        assert_eq!(
            ledger.expire(Timestamp::from_secs(NOW + 700), 60).unwrap(),
            0
        );

        // A late payment is attributed and pays the request, but the
        // destination stays expired.
        let late = movement(
            1,
            BarkStatus::Successful,
            &[(Method::Ark, Some("tark-3"), 4762)],
        );
        ledger
            .record_movement(&late, Timestamp::from_secs(NOW + 700))
            .unwrap();
        assert_eq!(request_state(&ledger, &request_id), "paid");
        assert_eq!(
            destination_states(&ledger),
            states(&[("ark", "expired"), ("lightning", "expired")])
        );
    }

    #[test]
    fn a_paid_request_cancels_its_receive() {
        let temp = TempLedger::new("cancel");
        let mut ledger = with_pool(&temp);
        let (_, hash) = invoiced(&mut ledger);
        assert_eq!(ledger.lightning_state("00").unwrap(), None);
        assert!(ledger.cancel_requested().unwrap().is_empty());

        let by_ark = movement(
            1,
            BarkStatus::Successful,
            &[(Method::Ark, Some("tark-3"), 4762)],
        );
        ledger.record_movement(&by_ark, LATER).unwrap();
        assert_eq!(
            ledger.cancel_requested().unwrap(),
            std::slice::from_ref(&hash)
        );

        ledger.receive_cancelled(&hash, LATER).unwrap();
        assert_eq!(
            ledger.lightning_state(&hash).unwrap(),
            Some(DestinationState::Cancelled)
        );
        assert!(ledger.cancel_requested().unwrap().is_empty());

        // The receive had in fact completed.
        let by_lightning = movement(
            2,
            BarkStatus::Successful,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        ledger.record_movement(&by_lightning, LATER).unwrap();
        assert_eq!(
            ledger.lightning_state(&hash).unwrap(),
            Some(DestinationState::Paid)
        );
    }

    fn credits(
        ledger: &Ledger,
        request_id: &str,
    ) -> Vec<(String, u64, bool, u64, ReceiptStatus, bool, String)> {
        ledger
            .credits(request_id)
            .unwrap()
            .into_iter()
            .map(|credit| {
                (
                    credit.payment_id,
                    credit.sats,
                    credit.counted,
                    credit.total,
                    credit.status,
                    credit.alert,
                    credit.credited.unwrap().to_value_string(),
                )
            })
            .collect()
    }

    #[test]
    fn credits_each_payment_once_in_order() {
        use ReceiptStatus::{Accepted, BelowMin};

        let temp = TempLedger::new("credit");
        let mut ledger = with_pool(&temp);
        let min_sats = [
            (Method::Ark, Sats::new(3000).unwrap()),
            (Method::Lightning, Sats::new(4000).unwrap()),
        ];
        let (request_id, hash) = invoiced_with_min(&mut ledger, &min_sats);
        let vtxo = |movement: u32| format!("{movement:064x}:0");

        // Short of min, then a VTXO below the floor, then enough.
        for (id, sats) in [(1, 2000), (2, 500), (3, 1500)] {
            let ark = movement(
                id,
                BarkStatus::Successful,
                &[(Method::Ark, Some("tark-3"), sats)],
            );
            ledger.record_movement(&ark, LATER).unwrap();
        }
        let pending = movement(
            4,
            BarkStatus::Pending,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        ledger.record_movement(&pending, LATER).unwrap();
        assert_eq!(ledger.credit(LATER).unwrap().len(), 3);
        assert_eq!(
            credits(&ledger, &request_id),
            [
                (
                    vtxo(1),
                    2000,
                    true,
                    2000,
                    BelowMin,
                    false,
                    "2.10".to_owned()
                ),
                (
                    vtxo(2),
                    500,
                    false,
                    2000,
                    BelowMin,
                    false,
                    "2.10".to_owned()
                ),
                (vtxo(3), 1500, true, 3500, Accepted, true, "3.67".to_owned()),
            ]
        );
        assert!(ledger.credit(LATER).unwrap().is_empty(), "credited once");

        // The pending Lightning payment completes: counted, no second alert.
        let done = movement(
            4,
            BarkStatus::Successful,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        ledger.record_movement(&done, LATER).unwrap();
        let credited = ledger.credit(LATER).unwrap();
        assert_eq!(credited.len(), 1);
        assert_eq!(credited[0].method, Method::Lightning);
        assert_eq!(credited[0].payment_id, hash);
        assert_eq!(credited[0].total, 8262);
        assert_eq!(credited[0].status, Accepted);
        assert!(!credited[0].alert);
        assert_eq!(
            credited[0].credited,
            Some(Amount::parse("8.67", "USD").unwrap())
        );
    }

    #[test]
    fn the_method_with_the_higher_min_decides() {
        let temp = TempLedger::new("credit-min");
        let mut ledger = with_pool(&temp);
        let min_sats = [
            (Method::Ark, Sats::new(1000).unwrap()),
            (Method::Lightning, Sats::new(4762).unwrap()),
        ];
        let (request_id, hash) = invoiced_with_min(&mut ledger, &min_sats);
        let lightning = movement(
            1,
            BarkStatus::Successful,
            &[(Method::Lightning, Some(&hash), 4000)],
        );
        ledger.record_movement(&lightning, LATER).unwrap();
        let ark = movement(
            2,
            BarkStatus::Successful,
            &[(Method::Ark, Some("tark-3"), 1000)],
        );
        ledger.record_movement(&ark, LATER).unwrap();
        let credited = ledger.credit(LATER).unwrap();
        assert_eq!(credited[0].status, ReceiptStatus::BelowMin, "short of 4762");
        assert_eq!(credited[1].status, ReceiptStatus::Accepted);
        assert!(credited[1].alert);
        assert_eq!(credits(&ledger, &request_id).len(), 2);
    }

    #[test]
    fn a_request_is_credited_with_its_own_vtxo_limits() {
        let temp = TempLedger::new("credit-limits");
        let mut ledger = with_pool(&temp);
        let limits = VtxoLimits {
            min: Sats::new(400).unwrap(),
            max: Some(2),
        };
        let (request_id, _) = invoiced_with(&mut ledger, &[], limits);
        // Below the floor, then two that count, then one past the cap.
        for (id, sats) in [(1, 399), (2, 400), (3, 500), (4, 600)] {
            let ark = movement(
                id,
                BarkStatus::Successful,
                &[(Method::Ark, Some("tark-3"), sats)],
            );
            ledger.record_movement(&ark, LATER).unwrap();
        }
        ledger.credit(LATER).unwrap();
        let counted: Vec<(u64, bool)> = ledger
            .credits(&request_id)
            .unwrap()
            .iter()
            .map(|credit| (credit.sats, credit.counted))
            .collect();
        assert_eq!(
            counted,
            [(399, false), (400, true), (500, true), (600, false)]
        );
    }

    #[test]
    fn only_successful_attributed_payments_are_credited() {
        let temp = TempLedger::new("credit-skip");
        let mut ledger = with_pool(&temp);
        let (request_id, hash) = invoiced(&mut ledger);
        let movements = [
            movement(
                1,
                BarkStatus::Pending,
                &[(Method::Lightning, Some(&hash), 4762)],
            ),
            movement(
                2,
                BarkStatus::Successful,
                &[(Method::Ark, Some("tark-4"), 4762)],
            ),
            movement(3, BarkStatus::Successful, &[(Method::Ark, None, 4762)]),
            movement(
                4,
                BarkStatus::Failed,
                &[(Method::Ark, Some("tark-3"), 4762)],
            ),
        ];
        for movement in &movements {
            ledger.record_movement(movement, LATER).unwrap();
        }
        assert!(ledger.credit(LATER).unwrap().is_empty());
        assert!(ledger.credits(&request_id).unwrap().is_empty());
        let ids = |movement: &IncomingMovement| -> Vec<String> {
            movement.received_on[0]
                .vtxos
                .iter()
                .map(|vtxo| vtxo.id.clone())
                .collect()
        };
        let recorded = |id, status, movement| {
            ledger
                .ark_receive_recorded(id, status, &ids(movement))
                .unwrap()
        };
        assert!(recorded(2, BarkStatus::Successful, &movements[1]));
        assert!(recorded(4, BarkStatus::Failed, &movements[3]));
        assert!(!recorded(4, BarkStatus::Successful, &movements[3]));
        assert!(!recorded(5, BarkStatus::Successful, &movements[1]));
    }

    #[test]
    fn a_late_payment_is_credited() {
        let temp = TempLedger::new("credit-late");
        let mut ledger = with_pool(&temp);
        let (request_id, _) = invoiced(&mut ledger);
        let later = Timestamp::from_secs(NOW + 3600);
        ledger.expire(later, 60).unwrap();
        let late = movement(
            1,
            BarkStatus::Successful,
            &[(Method::Ark, Some("tark-3"), 4762)],
        );
        ledger.record_movement(&late, later).unwrap();
        let credited = ledger.credit(later).unwrap();
        assert_eq!(credited.len(), 1);
        assert_eq!(credited[0].request_id, request_id);
        assert!(credited[0].alert);
        assert_eq!(
            credited[0].credited,
            Some(Amount::parse("5.00", "USD").unwrap())
        );
    }

    /// The detail of the last event of `kind`.
    fn last_event(ledger: &Ledger, kind: &str) -> serde_json::Value {
        let detail: String = ledger
            .conn
            .query_row(
                "SELECT detail FROM events WHERE kind = ?1 ORDER BY id DESC LIMIT 1",
                params![kind],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&detail).unwrap()
    }

    #[test]
    fn payments_log_the_time_from_their_invoice() {
        // The invoice is created at NOW + 1 and expires at NOW + 600.
        let temp = TempLedger::new("timing-on-time");
        let mut ledger = with_pool(&temp);
        invoiced(&mut ledger);
        let admission = &last_event(&ledger, "invoiced")["admission"];
        assert_eq!(admission["unpaid"], 0);
        // Without Bark's time, when the ledger recorded it.
        let paid = movement(
            1,
            BarkStatus::Pending,
            &[(Method::Ark, Some("tark-3"), 4762)],
        );
        ledger
            .record_movement(&paid, Timestamp::from_secs(NOW + 30))
            .unwrap();
        let detail = last_event(&ledger, "payment");
        assert_eq!(detail["invoiced_at"], NOW + 1);
        assert_eq!(detail["expires_at"], NOW + 600);
        assert_eq!(detail["after_invoice"], 29);
        assert_eq!(detail["late"], false);

        // Bark saw it after the invoice expired, while the ledger was down.
        let temp = TempLedger::new("timing-late");
        let mut ledger = with_pool(&temp);
        invoiced(&mut ledger);
        let later = Timestamp::from_secs(NOW + 3600);
        ledger.expire(later, 60).unwrap();
        let late = IncomingMovement {
            created_at: Some(NOW + 3500),
            ..movement(
                1,
                BarkStatus::Successful,
                &[(Method::Ark, Some("tark-3"), 4762)],
            )
        };
        ledger.record_movement(&late, later).unwrap();
        let detail = last_event(&ledger, "payment");
        assert_eq!(detail["bark_created_at"], NOW + 3500);
        assert_eq!(detail["after_invoice"], 3499);
        assert_eq!(detail["late"], true);

        // A payment to nothing of ours has no timing.
        let stray = movement(
            2,
            BarkStatus::Successful,
            &[(Method::Ark, Some("tark-99"), 1)],
        );
        ledger.record_movement(&stray, later).unwrap();
        assert_eq!(last_event(&ledger, "payment").get("after_invoice"), None);
    }

    #[test]
    fn replies_wait_in_the_outbox_until_sent() {
        let temp = TempLedger::new("outbox");
        let mut ledger = with_pool(&temp);
        let (request_id, _) = invoiced(&mut ledger);

        let pending = ledger.pending_replies(LATER, 120, 3600).unwrap();
        assert_eq!(pending.len(), 1);
        let reply = &pending[0];
        assert_eq!(reply.request_id, request_id);
        assert_eq!(reply.relays, ["ws://127.0.0.1:28777"]);
        assert_eq!(reply.reply_key, keys(4).public_key().to_hex());
        let stored: String = ledger
            .conn
            .query_row("SELECT rumor FROM invoices", [], |row| row.get(0))
            .unwrap();
        assert_eq!(reply.rumor, Some(stored));
        assert_eq!(reply.acknowledges, None);

        // The invoice expires at NOW + 600: too close to bother at NOW + 481.
        assert_eq!(
            ledger
                .pending_replies(Timestamp::from_secs(NOW + 480), 120, 3600)
                .unwrap()
                .len(),
            1
        );
        assert!(
            ledger
                .pending_replies(Timestamp::from_secs(NOW + 481), 120, 3600)
                .unwrap()
                .is_empty()
        );

        ledger.reply_failed(reply.id, "no relay", LATER).unwrap();
        let pending = ledger.pending_replies(LATER, 120, 3600).unwrap();
        assert_eq!(pending[0].attempts, 1);

        ledger
            .reply_sent(reply.id, &["ws://127.0.0.1:28777".to_owned()], LATER)
            .unwrap();
        assert!(ledger.pending_replies(LATER, 120, 3600).unwrap().is_empty());
    }

    #[test]
    fn each_credit_is_acknowledged() {
        let temp = TempLedger::new("acknowledge");
        let mut ledger = with_pool(&temp);
        let (request_id, _) = invoiced(&mut ledger);
        let reply = ledger.pending_replies(LATER, 120, 3600).unwrap().remove(0);
        let relays = ["ws://127.0.0.1:28777".to_owned()];
        ledger.reply_sent(reply.id, &relays, LATER).unwrap();

        // One that counts, then one below the floor.
        for (id, sats) in [(1, 2000), (2, 500)] {
            let ark = movement(
                id,
                BarkStatus::Successful,
                &[(Method::Ark, Some("tark-3"), sats)],
            );
            ledger.record_movement(&ark, LATER).unwrap();
        }
        let credits = ledger.credit(LATER).unwrap();
        assert_eq!(credits.len(), 2);
        let pending = ledger.pending_replies(LATER, 120, 3600).unwrap();
        assert_eq!(pending.len(), 2);
        for (ack, credit) in pending.iter().zip(&credits) {
            assert_eq!(ack.acknowledges, Some(credit.id));
            assert_eq!(ack.request_id, request_id);
            assert_eq!(ack.rumor, None, "built when first sent");
            assert_eq!(ack.relays, relays, "where the invoice went");
            assert_eq!(ack.reply_key, keys(4).public_key().to_hex());
        }

        // Each lists the payments credited up to its own.
        let first = ledger.acknowledgement(credits[0].id).unwrap();
        assert_eq!(first.payments.len(), 1);
        let second = ledger.acknowledgement(credits[1].id).unwrap();
        assert_eq!(second.request.to_hex(), request_id);
        assert_eq!(second.reply_key, keys(4).public_key());
        assert_eq!(second.payments[0], first.payments[0]);
        assert_eq!(
            (second.payments[1].amount.get(), second.payments[1].counted),
            (500, false)
        );
        assert_eq!(second.total.get(), 2000);
        assert_eq!(second.status, ReceiptStatus::Accepted);
        assert_eq!(second.at, LATER);

        // The rumor is stored once, and resent as stored.
        ledger.store_rumor(pending[0].id, "first").unwrap();
        ledger.store_rumor(pending[0].id, "second").unwrap();
        let pending = ledger.pending_replies(LATER, 120, 3600).unwrap();
        assert_eq!(pending[0].rumor.as_deref(), Some("first"));

        // Not sent once past the time relays are asked to keep it for.
        let much_later = Timestamp::from_secs(LATER.as_secs() + 3601);
        assert!(
            ledger
                .pending_replies(much_later, 120, 3600)
                .unwrap()
                .is_empty()
        );
    }

    /// An acknowledgement is done with once every relay has answered,
    /// keeping each relay's first answer; one too old is given up on, with
    /// the relays that never answered.
    #[test]
    fn acknowledgements_settle_relay_by_relay() {
        let temp = TempLedger::new("settle");
        let mut ledger = with_pool(&temp);
        let (request_id, _) = invoiced(&mut ledger);
        let (a, b, c) = (
            "ws://127.0.0.1:28777".to_owned(),
            "wss://b.example".to_owned(),
            "wss://c.example".to_owned(),
        );
        for url in [&b, &c] {
            ledger
                .conn
                .execute(
                    "INSERT INTO request_relays (request_id, url) VALUES (?1, ?2)",
                    params![request_id, url],
                )
                .unwrap();
        }
        let reply = ledger.pending_replies(LATER, 120, 3600).unwrap().remove(0);
        assert_eq!(
            reply.until.as_secs(),
            NOW + 600 - 120,
            "the invoice's margin"
        );
        ledger
            .reply_sent(reply.id, std::slice::from_ref(&a), LATER)
            .unwrap();
        for id in [1, 2] {
            let ark = movement(
                id,
                BarkStatus::Successful,
                &[(Method::Ark, Some("tark-3"), 2000)],
            );
            ledger.record_movement(&ark, LATER).unwrap();
            ledger.credit(LATER).unwrap();
        }
        let pending = ledger.pending_replies(LATER, 120, 3600).unwrap();
        let (first, second) = (&pending[0], &pending[1]);
        assert_eq!(first.until.as_secs(), LATER.as_secs() + 3600, "the window");
        assert_eq!(first.wrap, None);

        // The wrap is stored once.
        ledger.store_wrap(first.id, "wrap").unwrap();
        ledger.store_wrap(first.id, "other").unwrap();
        let relays = [a.clone(), b.clone(), c.clone()];
        let waiting = ledger.acknowledgement_relays(first.id, &relays).unwrap();
        assert!(waiting.iter().all(|relay| relay.state == ToRelay::Waiting));
        ledger.relay_attempt(first.id, &b, LATER).unwrap();
        ledger.relay_answered(first.id, &a, None, LATER).unwrap();
        ledger
            .relay_answered(first.id, &b, Some("blocked: no"), LATER)
            .unwrap();
        // A relay's first answer stands.
        ledger.relay_answered(first.id, &b, None, LATER).unwrap();
        let states = ledger.acknowledgement_relays(first.id, &relays).unwrap();
        assert_eq!(
            states
                .iter()
                .map(|relay| (relay.state.clone(), relay.attempts))
                .collect::<Vec<_>>(),
            [
                (ToRelay::Accepted, 0),
                (ToRelay::Refused("blocked: no".to_owned()), 1),
                (ToRelay::Waiting, 0),
            ]
        );
        let pending = ledger.pending_replies(LATER, 120, 3600).unwrap();
        assert_eq!(pending[0].wrap.as_deref(), Some("wrap"));

        ledger.relay_answered(first.id, &c, None, LATER).unwrap();
        let settled = ledger.acknowledgement_done(first.id, LATER).unwrap();
        assert_eq!(settled.request_id, request_id);
        assert_eq!(settled.accepted, [a.clone(), c.clone()]);
        assert_eq!(settled.refused, [(b.clone(), "blocked: no".to_owned())]);
        assert!(settled.unanswered.is_empty());
        assert_eq!(
            last_event(&ledger, "reply_sent")["acknowledgement"],
            first.id
        );
        let pending = ledger.pending_replies(LATER, 120, 3600).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, second.id);

        // The second, never answered by two relays, is given up on once
        // past the window, and not before.
        ledger.acknowledgement_relays(second.id, &relays).unwrap();
        ledger.relay_answered(second.id, &a, None, LATER).unwrap();
        assert!(
            ledger
                .give_up_acknowledgements(LATER, 3600)
                .unwrap()
                .is_empty()
        );
        let much_later = Timestamp::from_secs(LATER.as_secs() + 3601);
        let given_up = ledger.give_up_acknowledgements(much_later, 3600).unwrap();
        assert_eq!(given_up.len(), 1);
        assert_eq!(given_up[0].outbox_id, second.id);
        assert_eq!(given_up[0].accepted, [a]);
        assert_eq!(given_up[0].unanswered, [b, c]);
        assert_eq!(
            last_event(&ledger, "reply_given_up")["acknowledgement"],
            second.id
        );
        assert!(
            ledger
                .give_up_acknowledgements(much_later, 3600)
                .unwrap()
                .is_empty()
        );
    }

    /// An invoice reply every relay refused is done with, unsent.
    #[test]
    fn a_reply_every_relay_refused_is_done_with() {
        let temp = TempLedger::new("refused");
        let mut ledger = with_pool(&temp);
        invoiced(&mut ledger);
        let reply = ledger.pending_replies(LATER, 120, 3600).unwrap().remove(0);
        ledger
            .reply_refused(reply.id, &["ws://127.0.0.1:28777".to_owned()], LATER)
            .unwrap();
        assert!(ledger.pending_replies(LATER, 120, 3600).unwrap().is_empty());
        assert_eq!(
            last_event(&ledger, "reply_refused")["refused"],
            json!(["ws://127.0.0.1:28777"])
        );
    }

    fn delivery_settings() -> delivery::Settings {
        delivery::Settings {
            currency: None,
            alert_age: delivery::ALERT_AGE,
            salt: [9; 32],
            blocked: crate::filter::Blocked::default(),
        }
    }

    /// Each delivery to `sink`: credit id, state, reason, amount, message,
    /// alert.
    #[allow(clippy::type_complexity)]
    fn deliveries(
        ledger: &Ledger,
    ) -> Vec<(
        i64,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<bool>,
    )> {
        ledger
            .conn
            .prepare(
                "SELECT credit_id, state, reason, amount, message, alert FROM deliveries
                 WHERE sink = 'mock' ORDER BY credit_id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn row(
        credit: i64,
        state: &str,
        reason: &str,
        posted: Option<(&str, &str, bool)>,
    ) -> (
        i64,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<bool>,
    ) {
        (
            credit,
            state.to_owned(),
            reason.to_owned(),
            posted.map(|p| p.0.to_owned()),
            posted.map(|p| p.1.to_owned()),
            posted.map(|p| p.2),
        )
    }

    /// Undoes schema versions 16, 15 and 14: the stream sessions, the
    /// backups' settings, then their tables and triggers.
    fn undo_backups(ledger: &Ledger) {
        ledger.conn.execute_batch(UNDO_SESSIONS).unwrap();
        ledger.conn.execute_batch(UNDO_BACKUP_SETUP).unwrap();
        let triggers: Vec<String> = ledger
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'backup_changes_%'")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for trigger in triggers {
            ledger
                .conn
                .execute_batch(&format!("DROP TRIGGER {trigger};"))
                .unwrap();
        }
        ledger
            .conn
            .execute_batch("DROP TABLE backups; DROP TABLE backup_changes;")
            .unwrap();
    }

    /// Undoes schema version 15.
    const UNDO_BACKUP_SETUP: &str = "ALTER TABLE app_settings DROP COLUMN backup_folder;
         ALTER TABLE app_setup DROP COLUMN backup_folder_declined_at;
         ALTER TABLE app_setup DROP COLUMN restored_at;";

    /// Undoes schema version 19.
    const UNDO_WORD_FILTER: &str = "ALTER TABLE app_settings DROP COLUMN blocked_words;";

    /// A version 18 ledger starts with the built-in word filter.
    #[test]
    fn migrates_a_version_18_ledger() {
        let temp = TempLedger::new("migrate-18");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        ledger
            .conn
            .execute_batch(&format!("{UNDO_WORD_FILTER} PRAGMA user_version = 18;"))
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(
            ledger.user_value(BlockedWords).unwrap(),
            crate::filter::built_in()
        );
    }

    /// Undoes schema version 18.
    const UNDO_RELAY_DELIVERY: &str = "DROP TABLE outbox_relays;
         ALTER TABLE outbox DROP COLUMN wrap;";

    /// A version 17 ledger keeps its outbox, and delivers relay by relay.
    #[test]
    fn migrates_a_version_17_ledger() {
        let temp = TempLedger::new("migrate-17");
        let mut ledger = with_pool(&temp);
        invoiced(&mut ledger);
        ledger
            .conn
            .execute_batch(&format!(
                "{UNDO_WORD_FILTER} {UNDO_RELAY_DELIVERY} PRAGMA user_version = 17;"
            ))
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        let pending = ledger.pending_replies(LATER, 120, 3600).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].wrap, None);
        let relays = ["ws://127.0.0.1:28777".to_owned()];
        let states = ledger
            .acknowledgement_relays(pending[0].id, &relays)
            .unwrap();
        assert_eq!(states[0].state, ToRelay::Waiting);
    }

    /// Undoes schema version 17.
    const UNDO_CONTINUED: &str = "ALTER TABLE stream_sessions DROP COLUMN resumed_at;
         ALTER TABLE stream_sessions DROP COLUMN previous_ended_at;
         ALTER TABLE stream_sessions DROP COLUMN previous_ended_by;";

    /// A version 16 ledger keeps its sessions, and can continue them.
    #[test]
    fn migrates_a_version_16_ledger() {
        let temp = TempLedger::new("migrate-16");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        ledger
            .start_session(Timestamp::from_secs(NOW), SessionBy::Obs)
            .unwrap();
        ledger
            .end_session(Timestamp::from_secs(NOW + 60), SessionBy::Obs)
            .unwrap();
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(&format!("{UNDO_CONTINUED} PRAGMA user_version = 16;"))
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(ledger.sessions(5).unwrap().len(), 1);
        assert_eq!(ledger.continued_session().unwrap(), None);
        let id = ledger.sessions(1).unwrap()[0].id;
        ledger.resume_session(id, NOW + 120).unwrap();
        assert!(ledger.continued_session().unwrap().is_some());
    }

    /// Undoes schema version 16.
    const UNDO_SESSIONS: &str = "DROP TABLE stream_sessions;
         ALTER TABLE app_settings DROP COLUMN sessions_follow_obs;
         ALTER TABLE app_settings DROP COLUMN accept_on_stream_start;";

    /// A version 15 ledger gains stream sessions, none yet.
    #[test]
    fn migrates_a_version_15_ledger() {
        let temp = TempLedger::new("migrate-15");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(&format!("{UNDO_SESSIONS} PRAGMA user_version = 15;"))
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(ledger.current_session().unwrap(), None);
        assert!(ledger.sessions(10).unwrap().is_empty());
        assert!(
            ledger.user_value(SessionsFollowObs).unwrap(),
            "on by default"
        );
        assert!(
            ledger.user_value(AcceptOnStreamStart).unwrap(),
            "on by default"
        );
        let mut ledger = ledger;
        ledger.set_user_value(AcceptOnStreamStart, false).unwrap();
        assert!(!ledger.user_value(AcceptOnStreamStart).unwrap());
        assert!(ledger.user_value(SessionsFollowObs).unwrap());
        let before = ledger.backup_changes().unwrap();
        ledger
            .start_session(Timestamp::from_secs(NOW), SessionBy::Obs)
            .unwrap();
        assert_eq!(
            ledger.backup_changes().unwrap(),
            before + 1,
            "a change to back up"
        );
    }

    #[test]
    fn one_stream_session_is_open_at_a_time() {
        let temp = TempLedger::new("sessions");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(
            ledger
                .end_session(Timestamp::from_secs(NOW), SessionBy::App)
                .unwrap(),
            None
        );

        let first = ledger
            .start_session(Timestamp::from_secs(NOW), SessionBy::Obs)
            .unwrap();
        assert_eq!((first.started_at, first.ended_at), (NOW, None));
        // Starting again while one is open is that one.
        let again = ledger
            .start_session(Timestamp::from_secs(NOW + 60), SessionBy::App)
            .unwrap();
        assert_eq!(again, first);
        assert_eq!(ledger.current_session().unwrap(), Some(first));

        let ended = ledger
            .end_session(Timestamp::from_secs(NOW + 3600), SessionBy::Obs)
            .unwrap()
            .unwrap();
        assert_eq!(ended.ended_at, Some(NOW + 3600));
        assert_eq!(ledger.current_session().unwrap(), None);
        // The database refuses a second open one, whoever writes it.
        let second = ledger
            .start_session(Timestamp::from_secs(NOW + 7200), SessionBy::App)
            .unwrap();
        assert!(
            ledger
                .conn
                .execute(
                    "INSERT INTO stream_sessions (started_at, started_by) VALUES (1, 'app')",
                    [],
                )
                .is_err()
        );
        // An end before the start (a clock stepping back) ends at the start.
        let short = ledger
            .end_session(Timestamp::from_secs(NOW), SessionBy::Startup)
            .unwrap()
            .unwrap();
        assert_eq!(short.ended_at, Some(NOW + 7200));

        let listed = ledger.sessions(10).unwrap();
        assert_eq!(
            listed.iter().map(|s| s.id).collect::<Vec<_>>(),
            [second.id, first.id]
        );
        assert_eq!(ledger.sessions(1).unwrap(), [short]);
    }

    /// A version 14 ledger gains the backups' settings, none set.
    #[test]
    fn migrates_a_version_14_ledger() {
        let temp = TempLedger::new("migrate-14");
        let mut ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(&format!(
                "{UNDO_SESSIONS} {UNDO_BACKUP_SETUP} PRAGMA user_version = 14;"
            ))
            .unwrap();
        drop(ledger);
        ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(ledger.user_value(BackupFolder).unwrap(), None);
        assert_eq!(ledger.user_value(BackupFolderDeclinedAt).unwrap(), None);
        assert_eq!(ledger.user_value(RestoredAt).unwrap(), None);
        // Absolute on any platform (`/media/…` has no drive on Windows).
        let folder = std::env::temp_dir().join("stick").join("cheerflow");
        let before = ledger.backup_changes().unwrap();
        ledger
            .set_user_value(BackupFolder, Some(folder.clone()))
            .unwrap();
        assert_eq!(ledger.user_value(BackupFolder).unwrap(), Some(folder));
        assert_eq!(
            ledger.backup_changes().unwrap(),
            before + 1,
            "a change to back up"
        );
    }

    /// A version 13 ledger keeps its payments, gains the backups' tables, and
    /// counts changes from then on.
    #[test]
    fn migrates_a_version_13_ledger() {
        let temp = TempLedger::new("migrate-13");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        undo_backups(&ledger);
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(
                "INSERT INTO payments (method, received_on, sats, bark_status, first_seen_at,
                                       updated_at, movement_id, movement)
                 VALUES ('lightning', 'hash', 1, 'successful', 0, 0, 1, '{}');
                 PRAGMA user_version = 13;",
            )
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(count(&ledger, "payments"), 1);
        assert_eq!(ledger.backup_changes().unwrap(), 0);
        assert_eq!(ledger.backup_status().unwrap(), BackupStatus::default());
        ledger
            .add_to_pool(1, "tark1", Timestamp::from_secs(NOW))
            .unwrap();
        assert_eq!(ledger.backup_changes().unwrap(), 1);
    }

    /// Undoes schema version 12.
    const UNDO_BALANCE_FIRST: &str = "ALTER TABLE app_settings DROP COLUMN balance_first;";

    #[test]
    fn migrates_a_version_11_ledger() {
        let temp = TempLedger::new("migrate-11");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        undo_backups(&ledger);
        add_instance(&ledger, "kept");
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(&format!(
                "{UNDO_BALANCE_FIRST}
                 UPDATE app_settings SET refresh_on_pause_sats = 20000;
                 PRAGMA user_version = 11;"
            ))
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        // Everything stays; the new setting is the default.
        assert_eq!(count(&ledger, "overlay_instances"), 1);
        let (on_pause, first): (i64, Option<String>) = ledger
            .conn
            .query_row(
                "SELECT refresh_on_pause_sats, balance_first FROM app_settings",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((on_pause, first), (20_000, None));
    }

    /// Version 13: an older ledger's payments are dropped, not carried
    /// across. Recording Bark's history again credits nothing twice.
    #[test]
    fn migrates_a_version_12_ledger() {
        let temp = TempLedger::new("migrate-12");
        let mut ledger = with_pool(&temp);
        undo_backups(&ledger);
        let (request_id, hash) = invoiced(&mut ledger);
        let paid = movement(
            1,
            BarkStatus::Successful,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        ledger.record_movement(&paid, LATER).unwrap();
        assert_eq!(ledger.credit(LATER).unwrap().len(), 1);
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(
                "DROP TABLE vtxos; DROP TABLE payments;
                 CREATE TABLE payments (
                     movement_id INTEGER NOT NULL, received_on TEXT NOT NULL,
                     method TEXT NOT NULL, destination_id INTEGER, sats INTEGER NOT NULL,
                     bark_status TEXT NOT NULL, first_seen_at INTEGER NOT NULL,
                     updated_at INTEGER NOT NULL, movement TEXT NOT NULL,
                     review TEXT, reviewed_at INTEGER,
                     PRIMARY KEY (movement_id, received_on));
                 CREATE TABLE vtxos (
                     vtxo_id TEXT PRIMARY KEY, movement_id INTEGER NOT NULL,
                     received_on TEXT NOT NULL, sats INTEGER NOT NULL,
                     FOREIGN KEY (movement_id, received_on) REFERENCES payments);
                 INSERT INTO payments VALUES (1, 'x', 'lightning', NULL, 1, 'successful', 0, 0,
                                              '{}', NULL, NULL);
                 PRAGMA user_version = 12;",
            )
            .unwrap();
        drop(ledger);

        let mut ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(count(&ledger, "payments"), 0);
        assert_eq!(count(&ledger, "credits"), 1);
        assert_eq!(ledger.record_movement(&paid, LATER).unwrap(), 1);
        assert!(ledger.credit(LATER).unwrap().is_empty(), "credited already");
        assert_eq!(request_state(&ledger, &request_id), "paid");
    }

    /// Undoes schema versions 12 and 11: the overlay as version 10 left it.
    fn undo_cheers(ledger: &Ledger) {
        ledger
            .conn
            .execute_batch(&format!(
                "{UNDO_BALANCE_FIRST}
                 DROP TABLE overlay_commands; DROP TABLE overlay_shown; DROP TABLE overlay_cheers;
                 DROP TABLE overlay_instances; {OVERLAY} {OVERLAY_INSTANCES}"
            ))
            .unwrap();
    }

    #[test]
    fn migrates_a_version_10_ledger() {
        let temp = TempLedger::new("migrate-10");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        undo_backups(&ledger);
        undo_cheers(&ledger);
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(
                "INSERT INTO overlay_instances
                     (id, name, widget, token, settings, revision, created_at, alert_seq)
                 VALUES ('kept', 'Alert box', 'cheerflow.alert', 'secret', '{\"duration\": 3}', 2, 5, 0);
                 PRAGMA user_version = 10;",
            )
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        // Instances stay, with their settings and token; the old feed goes.
        let kept: (String, String, i64, bool) = ledger
            .conn
            .query_row(
                "SELECT token, settings, revision, alerts_paused FROM overlay_instances",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            kept,
            (
                "secret".to_owned(),
                r#"{"duration": 3}"#.to_owned(),
                2,
                false
            )
        );
        assert_eq!(count(&ledger, "overlay_cheers"), 0);
    }

    #[test]
    fn migrates_a_version_1_ledger() {
        let temp = TempLedger::new("migrate");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        undo_backups(&ledger);
        undo_cheers(&ledger);
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(&format!(
                "{DROP_APP_SETTINGS} {DROP_APP_SETUP} {DROP_ENDPOINTS} {DROP_REQUEST_RELAYS} {DROP_REVIEW} DROP INDEX deliveries_request; DROP INDEX deliveries_open;
                     DROP TABLE deliveries; {DROP_OVERLAY} PRAGMA user_version = 1;"
            ))
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        let version: i64 = ledger
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(count(&ledger, "deliveries"), 0);
    }

    /// Undoes schema version 9.
    const DROP_APP_SETTINGS: &str = "DROP TABLE app_settings;";

    #[test]
    fn migrates_a_version_8_ledger() {
        let temp = TempLedger::new("migrate-8");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        undo_backups(&ledger);
        undo_cheers(&ledger);
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(&format!("{DROP_APP_SETTINGS} PRAGMA user_version = 8;"))
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(count(&ledger, "app_settings"), 1);
        assert_eq!(count(&ledger, "app_setup"), 1);
    }

    /// Undoes schema version 8.
    const DROP_APP_SETUP: &str = "DROP TABLE app_setup;";

    #[test]
    fn migrates_a_version_7_ledger() {
        let temp = TempLedger::new("migrate-7");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        undo_backups(&ledger);
        undo_cheers(&ledger);
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(&format!(
                "{DROP_APP_SETTINGS} {DROP_APP_SETUP} PRAGMA user_version = 7;"
            ))
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(count(&ledger, "app_setup"), 1);
    }

    /// Undoes schema version 7.
    const DROP_ENDPOINTS: &str =
        "DROP TABLE endpoint_relays; DROP TABLE endpoint_limits; DROP TABLE endpoints;";

    #[test]
    fn migrates_a_version_6_ledger() {
        let temp = TempLedger::new("migrate-6");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        undo_backups(&ledger);
        undo_cheers(&ledger);
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(&format!(
                "{DROP_APP_SETTINGS} {DROP_APP_SETUP} {DROP_ENDPOINTS} PRAGMA user_version = 6;"
            ))
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(count(&ledger, "endpoints"), 0);
        assert_eq!(count(&ledger, "endpoint_relays"), 0);
    }

    /// Undoes schema version 6, keeping the relays in the outbox's payload.
    const DROP_REQUEST_RELAYS: &str = "ALTER TABLE outbox ADD COLUMN payload TEXT;
        UPDATE outbox SET payload = (SELECT json_object('relays', json_group_array(url))
            FROM request_relays WHERE request_relays.request_id = outbox.request_id);
        DROP TABLE request_relays;";

    #[test]
    fn migrates_a_version_5_ledger() {
        let temp = TempLedger::new("migrate-5");
        let mut ledger = with_pool(&temp);
        undo_backups(&ledger);
        invoiced(&mut ledger);
        undo_cheers(&ledger);
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(&format!(
                "{DROP_APP_SETTINGS} {DROP_APP_SETUP} {DROP_ENDPOINTS} {DROP_REQUEST_RELAYS} PRAGMA user_version = 5;"
            ))
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        let pending = ledger
            .pending_replies(Timestamp::from_secs(0), 0, 0)
            .unwrap();
        assert_eq!(pending[0].relays, ["ws://127.0.0.1:28777"]);
    }

    /// Undoes schema version 10: the instances and queues as version 4
    /// made them.
    const UNDO_INSTANCES: &str = "DROP TABLE overlay_alerts; DROP TABLE overlay_instances;
        CREATE TABLE overlay_alerts (id INTEGER PRIMARY KEY, instance TEXT NOT NULL,
            seq INTEGER NOT NULL REFERENCES overlay_feed, replay INTEGER NOT NULL,
            state TEXT NOT NULL, queued_at INTEGER NOT NULL, expires_at INTEGER NOT NULL,
            sent_at INTEGER, handled_at INTEGER, ended_at INTEGER, reason TEXT);
        CREATE TABLE overlay_instances (instance TEXT PRIMARY KEY, alert_seq INTEGER NOT NULL);
        INSERT INTO overlay_instances VALUES ('old', 0);";

    #[test]
    fn migrates_a_version_9_ledger() {
        let temp = TempLedger::new("migrate-9");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        undo_backups(&ledger);
        undo_cheers(&ledger);
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(&format!("{UNDO_INSTANCES} PRAGMA user_version = 9;"))
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        // The old queues are dropped, not carried over.
        assert_eq!(count(&ledger, "overlay_instances"), 0);
        add_instance(&ledger, "new");
        assert_eq!(count(&ledger, "overlay_instances"), 1);
    }

    /// Undoes schema version 4.
    const DROP_OVERLAY: &str =
        "DROP TABLE overlay_alerts; DROP TABLE overlay_instances; DROP TABLE overlay_feed;";

    /// Undoes schema version 5.
    const DROP_REVIEW: &str = "ALTER TABLE payments DROP COLUMN review;
        ALTER TABLE payments DROP COLUMN reviewed_at;
        ALTER TABLE deliveries DROP COLUMN review;
        ALTER TABLE deliveries DROP COLUMN reviewed_at;";

    #[test]
    fn migrates_a_version_4_ledger() {
        let temp = TempLedger::new("migrate-4");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        undo_backups(&ledger);
        undo_cheers(&ledger);
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(&format!(
                "{DROP_APP_SETTINGS} {DROP_APP_SETUP} {DROP_ENDPOINTS} {DROP_REQUEST_RELAYS} {DROP_REVIEW} PRAGMA user_version = 4;"
            ))
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        ledger
            .conn
            .query_row(
                "SELECT count(p.review) + count(d.review) FROM payments p, deliveries d",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(count(&ledger, "overlay_cheers"), 0);
    }

    #[test]
    fn migrates_a_version_3_ledger() {
        let temp = TempLedger::new("migrate-3");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        undo_backups(&ledger);
        undo_cheers(&ledger);
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(&format!(
                "{DROP_APP_SETTINGS} {DROP_APP_SETUP} {DROP_ENDPOINTS} {DROP_REQUEST_RELAYS} {DROP_REVIEW} {DROP_OVERLAY} PRAGMA user_version = 3;"
            ))
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(count(&ledger, "overlay_cheers"), 0);
        assert_eq!(count(&ledger, "overlay_shown"), 0);
    }

    #[test]
    fn migrates_a_version_2_ledger() {
        let temp = TempLedger::new("migrate-2");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        undo_backups(&ledger);
        undo_cheers(&ledger);
        ledger.conn.execute_batch(UNDO_WORD_FILTER).unwrap();
        ledger.conn.execute_batch(UNDO_RELAY_DELIVERY).unwrap();
        ledger
            .conn
            .execute_batch(&format!(
                "{DROP_APP_SETTINGS} {DROP_APP_SETUP} {DROP_ENDPOINTS} {DROP_REQUEST_RELAYS} {DROP_REVIEW} ALTER TABLE deliveries DROP COLUMN stuck_since; {DROP_OVERLAY}
                     PRAGMA user_version = 2;"
            ))
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        ledger
            .conn
            .query_row("SELECT count(stuck_since) FROM deliveries", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
    }

    #[test]
    fn prepares_each_credit_once() {
        let temp = TempLedger::new("deliveries");
        let mut ledger = with_pool(&temp);
        let min_sats = [
            (Method::Ark, Sats::new(3000).unwrap()),
            (Method::Lightning, Sats::new(4000).unwrap()),
        ];
        let (_, hash) = invoiced_with_min(&mut ledger, &min_sats);
        // Short of min, then a VTXO below the floor, then enough.
        for (id, sats) in [(1, 2000), (2, 500), (3, 1500)] {
            let ark = movement(
                id,
                BarkStatus::Successful,
                &[(Method::Ark, Some("tark-3"), sats)],
            );
            ledger.record_movement(&ark, LATER).unwrap();
        }
        ledger.credit(LATER).unwrap();
        assert!(ledger.has_undelivered("mock").unwrap());
        let settings = delivery_settings();
        let prepare = |ledger: &mut Ledger| {
            ledger
                .prepare_deliveries("mock", &settings, None, LATER, 60)
                .unwrap()
                .len()
        };
        assert_eq!(prepare(&mut ledger), 3);
        assert_eq!(
            deliveries(&ledger),
            [
                row(1, "skipped", "in_alert", None),
                row(2, "skipped", "not_counted", None),
                // The alert includes the first payment: $3.67 for 3,500 of
                // the 4,762 sats invoiced at $5.
                row(3, "pending", "fresh", Some(("3.67", "gm", true))),
            ]
        );
        assert!(!ledger.has_undelivered("mock").unwrap());
        assert_eq!(prepare(&mut ledger), 0, "each credit once");

        // A later Lightning payment meeting its min alone: its own share,
        // with the message.
        let done = movement(
            4,
            BarkStatus::Successful,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        ledger.record_movement(&done, LATER).unwrap();
        ledger.credit(LATER).unwrap();
        assert_eq!(prepare(&mut ledger), 1);
        assert_eq!(
            deliveries(&ledger)[3],
            row(4, "pending", "fresh", Some(("5.00", "gm", true)))
        );
        let (sats, quote, identifier): (u64, Option<String>, String) = ledger
            .conn
            .query_row(
                "SELECT sats, quote, identifier FROM deliveries WHERE credit_id = 4",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((sats, quote), (4762, None));
        assert_eq!(
            identifier,
            delivery::identifier(&[9; 32], &keys(3).public_key())
        );
    }

    #[test]
    fn below_min_waits_until_the_invoice_expires() {
        let temp = TempLedger::new("deliveries-below");
        let mut ledger = with_pool(&temp);
        invoiced_with_min(&mut ledger, &[(Method::Ark, Sats::new(3000).unwrap())]);
        let ark = movement(
            1,
            BarkStatus::Successful,
            &[(Method::Ark, Some("tark-3"), 2000)],
        );
        ledger.record_movement(&ark, LATER).unwrap();
        ledger.credit(LATER).unwrap();
        let settings = delivery_settings();

        // The invoice expires at NOW + 600; the grace is 60 s.
        let decisions = ledger
            .prepare_deliveries("mock", &settings, None, Timestamp::from_secs(NOW + 660), 60)
            .unwrap();
        assert_eq!(decisions, [(1, Decision::Wait("may_reach_min"))]);
        assert!(deliveries(&ledger).is_empty());

        ledger
            .prepare_deliveries("mock", &settings, None, Timestamp::from_secs(NOW + 661), 60)
            .unwrap();
        assert_eq!(
            deliveries(&ledger),
            [row(1, "pending", "below_min", Some(("2.10", "", false)))]
        );
        let name: String = ledger
            .conn
            .query_row("SELECT name FROM deliveries", [], |row| row.get(0))
            .unwrap();
        assert_eq!(name, "Anonymous");
    }

    /// Rates for tests whose requests need none.
    struct NoRates;

    impl crate::pipeline::Rates for NoRates {
        async fn quotes(
            &self,
            _: &[Currency],
            _: Timestamp,
        ) -> std::collections::HashMap<Currency, Quote> {
            std::collections::HashMap::new()
        }

        async fn currencies(&self, _: Timestamp) -> Vec<Currency> {
            Vec::new()
        }
    }

    /// A $5 request paid in full by Ark at `LATER`: one alert to post.
    fn paid(temp: &TempLedger) -> Ledger {
        let mut ledger = with_pool(temp);
        invoiced_with_min(&mut ledger, &[(Method::Ark, Sats::new(3000).unwrap())]);
        let ark = movement(
            1,
            BarkStatus::Successful,
            &[(Method::Ark, Some("tark-3"), 4762)],
        );
        ledger.record_movement(&ark, LATER).unwrap();
        ledger.credit(LATER).unwrap();
        ledger
    }

    fn mock_delivery() -> crate::sink::Delivery<crate::sink::MockSink> {
        crate::sink::Delivery {
            sink: crate::sink::MockSink::new(),
            settings: delivery_settings(),
        }
    }

    fn pass(
        ledger: &mut Ledger,
        delivery: &crate::sink::Delivery<crate::sink::MockSink>,
        now: Timestamp,
    ) -> crate::sink::Delivered {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(crate::sink::pass(ledger, &NoRates, delivery, now))
            .unwrap()
    }

    fn delivery_state(ledger: &Ledger) -> (String, Option<String>, i64) {
        ledger
            .conn
            .query_row(
                "SELECT state, remote_id, attempts FROM deliveries",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    }

    #[test]
    fn posts_each_donation_once() {
        let temp = TempLedger::new("post");
        let mut ledger = paid(&temp);
        let delivery = mock_delivery();
        let delivered = pass(&mut ledger, &delivery, LATER);
        assert_eq!((delivered.prepared, delivered.posted), (1, 1));
        let posted = delivery.sink.posted();
        assert_eq!(posted.len(), 1);
        let post = &posted[0].1;
        assert_eq!(
            (post.amount.as_str(), post.currency.code()),
            ("5.00", "USD")
        );
        assert_eq!(
            (post.name.as_str(), post.message.as_str()),
            ("Anonymous", "gm")
        );
        assert!(post.alert);
        assert_eq!(post.created_at, LATER);
        assert_eq!(
            delivery_state(&ledger),
            ("posted".to_owned(), Some("1".to_owned()), 1)
        );
        assert!(pass(&mut ledger, &delivery, LATER).is_empty());
        assert_eq!(delivery.sink.posted().len(), 1);
    }

    #[test]
    fn created_at_is_distinct_per_post() {
        let temp = TempLedger::new("post-created-at");
        let mut ledger = with_pool(&temp);
        let (_, hash) = invoiced_with_min(&mut ledger, &[(Method::Ark, Sats::new(1000).unwrap())]);
        let ark = movement(
            1,
            BarkStatus::Successful,
            &[(Method::Ark, Some("tark-3"), 2000)],
        );
        let ln = movement(
            2,
            BarkStatus::Successful,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        ledger.record_movement(&ark, LATER).unwrap();
        ledger.record_movement(&ln, LATER).unwrap();
        ledger.credit(LATER).unwrap();
        let delivery = mock_delivery();
        assert_eq!(pass(&mut ledger, &delivery, LATER).posted, 2);
        let times: Vec<u64> = delivery
            .sink
            .posted()
            .iter()
            .map(|(_, post)| post.created_at.as_secs())
            .collect();
        assert_eq!(times, [NOW + 60, NOW + 61]);
    }

    #[test]
    fn an_unavailable_sink_is_tried_again() {
        let temp = TempLedger::new("post-retry");
        let mut ledger = paid(&temp);
        let delivery = mock_delivery();
        delivery
            .sink
            .fail_next(crate::sink::MockFailure::Unavailable);
        assert_eq!(pass(&mut ledger, &delivery, LATER).retry, 1);
        assert_eq!(delivery_state(&ledger), ("pending".to_owned(), None, 1));
        assert_eq!(pass(&mut ledger, &delivery, LATER).posted, 1);
        assert_eq!(delivery.sink.posted().len(), 1);
    }

    #[test]
    fn a_post_whose_response_was_lost_is_found_not_posted_again() {
        let temp = TempLedger::new("post-lost");
        let mut ledger = paid(&temp);
        let delivery = mock_delivery();
        delivery
            .sink
            .fail_next(crate::sink::MockFailure::LostResponse);
        assert_eq!(pass(&mut ledger, &delivery, LATER).retry, 1);
        assert_eq!(delivery_state(&ledger).0, "posting");
        let later = Timestamp::from_secs(NOW + 120);
        assert_eq!(pass(&mut ledger, &delivery, later).posted, 1);
        assert_eq!(
            delivery_state(&ledger),
            ("posted".to_owned(), Some("1".to_owned()), 1)
        );
        assert_eq!(delivery.sink.posted().len(), 1);
    }

    #[test]
    fn an_uncertain_post_not_found_is_posted_again_after_a_delay() {
        let temp = TempLedger::new("post-again");
        let mut ledger = paid(&temp);
        let delivery = mock_delivery();
        delivery.sink.fail_next(crate::sink::MockFailure::Timeout);
        pass(&mut ledger, &delivery, LATER);
        assert_eq!(delivery_state(&ledger).0, "posting");
        // Too soon to look.
        let soon = Timestamp::from_secs(LATER.as_secs() + crate::sink::RECHECK_AFTER - 1);
        assert!(pass(&mut ledger, &delivery, soon).is_empty());
        // Still absent a minute later: posted again, with the same created_at.
        let minute = Timestamp::from_secs(LATER.as_secs() + crate::sink::RECHECK_AFTER);
        assert_eq!(pass(&mut ledger, &delivery, minute).posted, 1);
        assert_eq!(
            delivery_state(&ledger),
            ("posted".to_owned(), Some("1".to_owned()), 2)
        );
        let posted = delivery.sink.posted();
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0].1.created_at, LATER);
    }

    #[test]
    fn an_expired_token_is_retried_and_asks_for_reconnection() {
        let temp = TempLedger::new("post-token");
        let mut ledger = paid(&temp);
        let delivery = mock_delivery();
        delivery
            .sink
            .fail_next(crate::sink::MockFailure::Unauthorized);
        let delivered = pass(&mut ledger, &delivery, LATER);
        assert!(delivered.reconnect);
        assert_eq!((delivered.retry, delivered.failed), (1, 0));
        assert_eq!(delivery_state(&ledger).0, "pending");
        assert_eq!(pass(&mut ledger, &delivery, LATER).posted, 1);
    }

    #[test]
    fn a_donation_not_posted_within_an_hour_is_stuck_but_retried() {
        let temp = TempLedger::new("post-stuck");
        let mut ledger = paid(&temp);
        let delivery = mock_delivery();
        for _ in 0..3 {
            delivery
                .sink
                .fail_next(crate::sink::MockFailure::Unavailable);
        }
        assert_eq!(pass(&mut ledger, &delivery, LATER).stuck, 0);
        let hour = Timestamp::from_secs(LATER.as_secs() + crate::sink::STUCK_AFTER);
        assert_eq!(pass(&mut ledger, &delivery, hour).stuck, 1);
        assert_eq!(pass(&mut ledger, &delivery, hour).stuck, 0, "once");
        let stuck: Option<u64> = ledger
            .conn
            .query_row("SELECT stuck_since FROM deliveries", [], |row| row.get(0))
            .unwrap();
        assert_eq!(stuck, Some(hour.as_secs()));
        // Retries go on.
        assert_eq!(pass(&mut ledger, &delivery, hour).posted, 1);
    }

    #[test]
    fn a_refused_post_fails() {
        let temp = TempLedger::new("post-refused");
        let mut ledger = paid(&temp);
        let delivery = mock_delivery();
        delivery.sink.fail_next(crate::sink::MockFailure::Rejected);
        assert_eq!(pass(&mut ledger, &delivery, LATER).failed, 1);
        assert_eq!(delivery_state(&ledger).0, "failed");
        assert!(
            pass(&mut ledger, &delivery, LATER).is_empty(),
            "not retried"
        );
    }

    #[test]
    fn a_donation_posted_late_doesnt_alert() {
        let temp = TempLedger::new("post-late");
        let mut ledger = paid(&temp);
        let delivery = mock_delivery();
        delivery
            .sink
            .fail_next(crate::sink::MockFailure::Unavailable);
        pass(&mut ledger, &delivery, LATER);
        // Streamlabs comes back an hour after the request.
        let hour = Timestamp::from_secs(NOW + delivery::ALERT_AGE);
        assert_eq!(pass(&mut ledger, &delivery, hour).posted, 1);
        assert!(!delivery.sink.posted()[0].1.alert);
        let (alert, reason): (bool, String) = ledger
            .conn
            .query_row("SELECT alert, reason FROM deliveries", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!((alert, reason.as_str()), (false, "old"));
    }

    fn overlay_settings(currency: Option<&str>) -> delivery::Settings {
        delivery::Settings {
            currency: currency.map(|code| Currency::from_code(code).unwrap()),
            alert_age: delivery::ALERT_AGE,
            salt: [9; 32],
            blocked: crate::filter::Blocked::default(),
        }
    }

    /// The invoice's expiry, in Unix seconds.
    fn invoice_expiry(ledger: &Ledger) -> u64 {
        ledger
            .conn
            .query_row("SELECT expires_at FROM invoices", [], |row| row.get(0))
            .unwrap()
    }

    fn ark_payment(ledger: &mut Ledger, id: u32, sats: u64, at: Timestamp) {
        let ark = movement(
            id,
            BarkStatus::Successful,
            &[(Method::Ark, Some("tark-3"), sats)],
        );
        ledger.record_movement(&ark, at).unwrap();
        ledger.credit(at).unwrap();
    }

    #[test]
    fn the_feed_hides_blocked_words() {
        use crate::overlay::store::Store;

        let temp = TempLedger::new("feed-blocked");
        let mut ledger = with_pool(&temp);
        let min_sats = [(Method::Ark, Sats::new(3000).unwrap())];
        invoiced_with_min(&mut ledger, &min_sats);
        ark_payment(&mut ledger, 1, 4000, LATER);
        let settings = delivery::Settings {
            blocked: crate::filter::Blocked::new(vec!["gm".to_owned()]),
            ..overlay_settings(None)
        };
        ledger.prepare_feed(&settings, None, LATER, 60).unwrap();
        let page = Store::open(&temp.path())
            .unwrap()
            .feed(None, None, 100)
            .unwrap();
        assert_eq!(page.cheers[0]["message"], "**");
    }

    #[test]
    fn the_feed_writes_a_new_version_of_the_cheer_for_each_change() {
        use crate::overlay::store::Store;

        let temp = TempLedger::new("feed");
        let mut ledger = with_pool(&temp);
        let min_sats = [
            (Method::Ark, Sats::new(3000).unwrap()),
            (Method::Lightning, Sats::new(4000).unwrap()),
        ];
        let (_, hash) = invoiced_with_min(&mut ledger, &min_sats);
        // A split payment, one VTXO of it too small to count.
        for (id, sats) in [(1, 2000), (2, 500), (3, 1500)] {
            ark_payment(&mut ledger, id, sats, LATER);
        }
        assert!(ledger.has_undecided_feed().unwrap());
        let settings = overlay_settings(Some("USD"));
        let prepared = ledger.prepare_feed(&settings, None, LATER, 60).unwrap();
        assert_eq!(prepared.versions.len(), 1, "one cheer, not one per payment");
        assert!(!ledger.has_undecided_feed().unwrap());

        let store = Store::open(&temp.path()).unwrap();
        let page = store.feed(None, None, 100).unwrap();
        assert!(!page.more);
        assert_eq!(page.cheers.len(), 1);
        let cheer = &page.cheers[0];
        assert!(cheer["id"].as_str().unwrap().starts_with("r_"));
        assert_eq!(cheer["version"], 1);
        assert_eq!(cheer["requested_at"], NOW);
        assert_eq!(cheer["expires_at"], invoice_expiry(&ledger) + 60);
        assert_eq!(cheer["message"], "gm");
        assert_eq!(cheer["invoiced_sats"], 4762);
        assert_eq!(cheer["min_sats"], 3000, "Ark's, the method counted");
        assert_eq!(cheer["sats"], 3500);
        assert_eq!(
            cheer["requested"],
            json!({ "value": "5.00", "currency": "USD" })
        );
        // 3,500 of the 4,762 sats invoiced at $5.
        assert_eq!(
            cheer["credited"],
            json!({ "value": "3.67", "currency": "USD" })
        );
        assert_eq!(cheer["local"], cheer["credited"]);
        assert_eq!(cheer["test"], false);
        assert!(cheer["donor"].as_str().unwrap().len() == 64);
        let usd = |value: &str| json!({ "value": value, "currency": "USD" });
        assert_eq!(
            cheer["payments"],
            json!([
                { "seq": 1, "at": LATER.as_secs(), "method": "ark", "sats": 2000, "counted": true,
                  "credited": usd("2.10"), "local": usd("2.10") },
                { "seq": 2, "at": LATER.as_secs(), "method": "ark", "sats": 500, "counted": false,
                  "credited": null, "local": null },
                { "seq": 3, "at": LATER.as_secs(), "method": "ark", "sats": 1500, "counted": true,
                  "credited": usd("1.57"), "local": usd("1.57") },
            ])
        );
        let first = page.cursor;

        // A top-up, then a Lightning payment: the same cheer, newer versions.
        ark_payment(&mut ledger, 4, 1000, LATER);
        ledger.prepare_feed(&settings, None, LATER, 60).unwrap();
        let large = movement(
            5,
            BarkStatus::Successful,
            &[(Method::Lightning, Some(&hash), 4762)],
        );
        ledger.record_movement(&large, LATER).unwrap();
        ledger.credit(LATER).unwrap();
        ledger.prepare_feed(&settings, None, LATER, 60).unwrap();
        let page = store.feed(None, None, 100).unwrap();
        assert_eq!(page.cheers.len(), 1, "the latest version only");
        let cheer = &page.cheers[0];
        assert_eq!(cheer["version"], 3);
        assert_eq!(cheer["payments"].as_array().unwrap().len(), 5);
        assert_eq!(cheer["sats"], 3500 + 1000 + 4762);
        assert_eq!(cheer["min_sats"], 4000, "Lightning's now counts too");
        assert_eq!(page.cursor, first + 2);

        // Resuming from a cursor gives the cheers changed since.
        let since_first = store.feed(Some(first), None, 100).unwrap();
        assert_eq!(since_first.cheers, page.cheers);
        let none = store.feed(Some(page.cursor), None, 100).unwrap();
        assert!(none.cheers.is_empty());
        assert_eq!(none.cursor, page.cursor);
        // By time: the latest payment's.
        assert_eq!(
            store
                .feed(None, Some(LATER.as_secs() + 1), 100)
                .unwrap()
                .cheers
                .len(),
            0
        );
        assert_eq!(store.latest(10).unwrap(), page.cheers);
        let id = cheer["id"].as_str().unwrap();
        assert_eq!(store.cheer(id).unwrap().as_ref(), Some(cheer));
        assert_eq!(store.cheer("r_nope").unwrap(), None);

        // The invoice expires: one more version, once.
        let expired = Timestamp::from_secs(invoice_expiry(&ledger) + 60);
        let prepared = ledger.prepare_feed(&settings, None, expired, 60).unwrap();
        assert_eq!(prepared.versions.len(), 1);
        assert_eq!(store.cheer(id).unwrap().unwrap()["version"], 4);
        let prepared = ledger.prepare_feed(&settings, None, expired, 60).unwrap();
        assert!(prepared.versions.is_empty());
    }

    #[test]
    fn a_request_with_nothing_counted_isnt_a_cheer_yet() {
        use crate::overlay::store::Store;

        let temp = TempLedger::new("feed-uncounted");
        let mut ledger = with_pool(&temp);
        invoiced_with_min(&mut ledger, &[(Method::Ark, Sats::new(3000).unwrap())]);
        ark_payment(&mut ledger, 1, 500, LATER);
        let settings = overlay_settings(None);
        let prepared = ledger.prepare_feed(&settings, None, LATER, 60).unwrap();
        assert!(prepared.versions.is_empty());
        ark_payment(&mut ledger, 2, 4762, LATER);
        ledger.prepare_feed(&settings, None, LATER, 60).unwrap();
        let store = Store::open(&temp.path()).unwrap();
        let cheer = &store.feed(None, None, 10).unwrap().cheers[0];
        assert_eq!(cheer["version"], 1);
        assert_eq!(cheer["payments"].as_array().unwrap().len(), 2);
        assert_eq!(cheer["sats"], 4762);
        // No streamer currency: no local amounts.
        assert_eq!(cheer["local"], serde_json::Value::Null);
    }

    #[test]
    fn the_feed_converts_to_the_streamers_currency_when_it_has_a_rate() {
        let temp = TempLedger::new("feed-local");
        let mut ledger = paid(&temp);
        let settings = overlay_settings(Some("EUR"));
        let eur = Quote {
            rate: cheerflow_proto::amount::Rate::parse("90000").unwrap(),
            currency: Currency::from_code("EUR").unwrap(),
            timestamp: LATER,
            sources: "test".to_owned(),
        };
        ledger
            .prepare_feed(&settings, Some(&eur), LATER, 60)
            .unwrap();
        let store = crate::overlay::store::Store::open(&temp.path()).unwrap();
        let cheer = &store.feed(None, None, 10).unwrap().cheers[0];
        // 4,762 sats at €90,000.
        let local = json!({ "value": "4.29", "currency": "EUR" });
        assert_eq!(cheer["local"], local);
        assert_eq!(cheer["payments"][0]["local"], local);
        assert_eq!(
            cheer["credited"],
            json!({ "value": "5.00", "currency": "USD" })
        );

        // Without a rate there is no local amount.
        let temp = TempLedger::new("feed-norate");
        let mut ledger = paid(&temp);
        ledger.prepare_feed(&settings, None, LATER, 60).unwrap();
        let store = crate::overlay::store::Store::open(&temp.path()).unwrap();
        let cheer = &store.feed(None, None, 10).unwrap().cheers[0];
        assert_eq!(cheer["local"], serde_json::Value::Null);
        assert_eq!(cheer["payments"][0]["local"], serde_json::Value::Null);
    }

    /// An alert box `id`, as `Instances::create` makes it.
    fn add_instance(ledger: &Ledger, id: &str) {
        ledger
            .conn
            .execute(
                "INSERT INTO overlay_instances (id, name, widget, token, settings, created_at)
                 VALUES (?1, ?1, 'cheerflow.alert', ?1, '{}', 0)",
                params![id],
            )
            .unwrap();
    }

    #[test]
    fn the_shown_record_keeps_the_highest_seq_per_key() {
        use crate::overlay::store::{Shown, Store};

        let temp = TempLedger::new("shown");
        let ledger = with_pool(&temp);
        add_instance(&ledger, "big");
        add_instance(&ledger, "small");
        let store = Store::open(&temp.path()).unwrap();
        let shown = |key: &str, seq: i64, at: u64| Shown {
            key: key.to_owned(),
            seq,
            at,
            cheer: Some("r_a".to_owned()),
        };
        store
            .record_shown("big", &shown("goal/reached", 900, NOW))
            .unwrap();
        // An older occurrence of the key doesn't replace it; a newer does.
        store
            .record_shown("big", &shown("goal/reached", 899, NOW + 5))
            .unwrap();
        assert_eq!(
            store.shown("big", LATER, 3600).unwrap(),
            [shown("goal/reached", 900, NOW)]
        );
        store
            .record_shown("big", &shown("goal/reached", 950, NOW + 10))
            .unwrap();
        assert_eq!(
            store.shown("big", LATER, 3600).unwrap(),
            [shown("goal/reached", 950, NOW + 10)]
        );
        // Per instance.
        assert!(store.shown("small", LATER, 3600).unwrap().is_empty());
        // Keys are 1 to 200 bytes.
        assert!(store.record_shown("big", &shown("", 1, NOW)).is_err());
        assert!(
            store
                .record_shown("big", &shown(&"k".repeat(201), 1, NOW))
                .is_err()
        );
        // Pruned once past the alert age.
        let later = Timestamp::from_secs(NOW + 10 + 3601);
        assert!(store.shown("big", later, 3600).unwrap().is_empty());
        // Removing an instance removes its record.
        store.record_shown("small", &shown("x", 1, NOW)).unwrap();
        ledger
            .conn
            .execute("DELETE FROM overlay_instances WHERE id = 'small'", [])
            .unwrap();
        assert_eq!(count(&ledger, "overlay_shown"), 0);
    }

    #[test]
    fn shows_wait_for_the_alert_age_and_clear_drops_them() {
        use crate::overlay::store::{AlertState, Store};

        let temp = TempLedger::new("shows");
        let mut ledger = paid(&temp);
        ledger
            .prepare_feed(&overlay_settings(None), None, LATER, 60)
            .unwrap();
        add_instance(&ledger, "big");
        let store = Store::open(&temp.path()).unwrap();
        let id = store.latest(1).unwrap()[0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(store.add_show("big", "r_nope", LATER).is_err());
        let show = store.add_show("big", &id, LATER).unwrap();
        assert_eq!(show.cheer["id"], id.as_str());
        assert_eq!(
            store.shows("big", LATER, 3600).unwrap(),
            std::slice::from_ref(&show)
        );
        // Gone once past the alert age.
        let later = Timestamp::from_secs(LATER.as_secs() + 3601);
        assert!(store.shows("big", later, 3600).unwrap().is_empty());

        // Pause, and clear: the waiting show goes, and the time is kept.
        assert_eq!(store.alert_state("big").unwrap(), AlertState::default());
        store.set_paused("big", true).unwrap();
        store.add_show("big", &id, LATER).unwrap();
        store.clear("big", LATER).unwrap();
        assert!(store.shows("big", LATER, 3600).unwrap().is_empty());
        assert_eq!(
            store.alert_state("big").unwrap(),
            AlertState {
                paused: true,
                cleared_at: Some(LATER.as_secs()),
            }
        );
    }

    fn unmatched_ids(ledger: &Ledger) -> Vec<i64> {
        ledger
            .review_items()
            .unwrap()
            .into_iter()
            .filter_map(|item| match item {
                crate::review::Item::Unmatched { id, .. } => Some(id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn an_attached_payment_is_credited_and_acknowledged() {
        let temp = TempLedger::new("review-attach");
        let mut ledger = with_pool(&temp);
        let (request_id, _) = invoiced(&mut ledger);
        let later = Timestamp::from_secs(NOW + 3600);
        ledger.expire(later, 60).unwrap();
        // Paid to an address we never offered.
        let stray = movement(
            1,
            BarkStatus::Successful,
            &[(Method::Ark, Some("tark-9"), 4762)],
        );
        ledger.record_movement(&stray, later).unwrap();
        assert!(ledger.credit(later).unwrap().is_empty());
        let [payment] = unmatched_ids(&ledger)[..] else {
            panic!()
        };

        let candidates = ledger.attach_candidates(20).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            (candidates[0].request_id.as_str(), candidates[0].why),
            (request_id.as_str(), "expired")
        );
        assert!(ledger.attach(payment, "abc", later).is_err(), "too short");
        assert_eq!(
            ledger.attach(payment, &request_id[..12], later).unwrap(),
            request_id
        );
        assert!(unmatched_ids(&ledger).is_empty());
        assert!(ledger.attach(payment, &request_id, later).is_err(), "once");

        let credited = ledger.credit(later).unwrap();
        assert_eq!(credited.len(), 1);
        assert_eq!(credited[0].request_id, request_id);
        assert!(credited[0].alert);
        let acknowledgements: i64 = ledger
            .conn
            .query_row(
                "SELECT count(*) FROM outbox WHERE kind = 'acknowledgement' AND credit_id = ?1",
                params![credited[0].id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(acknowledgements, 1);
        // As a late payment to its own address would.
        assert_eq!(request_state(&ledger, &request_id), "paid");
        assert_eq!(count(&ledger, "events WHERE kind = 'review'"), 1);
    }

    #[test]
    fn a_kept_payment_leaves_the_queue() {
        let temp = TempLedger::new("review-keep");
        let mut ledger = with_pool(&temp);
        let stray = movement(1, BarkStatus::Successful, &[(Method::Ark, None, 300)]);
        ledger.record_movement(&stray, LATER).unwrap();
        let [payment] = unmatched_ids(&ledger)[..] else {
            panic!()
        };
        ledger.keep_unmatched(payment, LATER).unwrap();
        assert!(unmatched_ids(&ledger).is_empty());
        assert!(ledger.keep_unmatched(payment, LATER).is_err());
    }

    fn delivery_ids(ledger: &Ledger) -> Vec<(i64, bool)> {
        ledger
            .review_items()
            .unwrap()
            .into_iter()
            .filter_map(|item| match item {
                crate::review::Item::Delivery { id, stuck, .. } => Some((id, stuck)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_refused_donation_can_be_edited_and_posted_again() {
        let temp = TempLedger::new("review-refused");
        let mut ledger = paid(&temp);
        let delivery = mock_delivery();
        delivery.sink.fail_next(crate::sink::MockFailure::Rejected);
        pass(&mut ledger, &delivery, LATER);
        let [(id, false)] = delivery_ids(&ledger)[..] else {
            panic!()
        };
        let long = "n".repeat(40);
        let fitted = ledger
            .edit_delivery(id, crate::review::Field::Name, &long, LATER)
            .unwrap();
        assert_eq!(fitted.len(), 25);
        ledger.retry_delivery(id, LATER).unwrap();
        assert!(delivery_ids(&ledger).is_empty());
        assert_eq!(pass(&mut ledger, &delivery, LATER).posted, 1);
        assert_eq!(delivery.sink.posted()[0].1.name, fitted);
        assert!(
            ledger
                .edit_delivery(id, crate::review::Field::Message, "x", LATER)
                .is_err(),
            "posted now"
        );
    }

    #[test]
    fn a_stuck_donation_can_be_marked_posted_or_dropped() {
        for posted in [true, false] {
            let temp = TempLedger::new(&format!("review-stuck-{posted}"));
            let mut ledger = paid(&temp);
            let delivery = mock_delivery();
            for _ in 0..2 {
                delivery
                    .sink
                    .fail_next(crate::sink::MockFailure::Unavailable);
            }
            pass(&mut ledger, &delivery, LATER);
            let hour = Timestamp::from_secs(LATER.as_secs() + crate::sink::STUCK_AFTER);
            pass(&mut ledger, &delivery, hour);
            let [(id, true)] = delivery_ids(&ledger)[..] else {
                panic!()
            };
            ledger.settle_delivery(id, posted, hour).unwrap();
            assert!(delivery_ids(&ledger).is_empty());
            // Settled: never posted by Cheerflow.
            assert!(pass(&mut ledger, &delivery, hour).is_empty());
            assert!(delivery.sink.posted().is_empty());
            let state = delivery_state(&ledger).0;
            assert_eq!(state, if posted { "posted" } else { "failed" });
        }
    }

    #[test]
    fn a_credit_waiting_an_hour_for_a_rate_can_be_dropped() {
        let temp = TempLedger::new("review-rate");
        let mut ledger = with_pool(&temp);
        invoiced_as(&mut ledger, &[], credit::DESIGNED, ("0.00004762", "BTC"));
        let ark = movement(
            1,
            BarkStatus::Successful,
            &[(Method::Ark, Some("tark-3"), 4762)],
        );
        ledger.record_movement(&ark, LATER).unwrap();
        ledger.credit(LATER).unwrap();
        let delivery = mock_delivery();
        let settings = &delivery.settings;
        // Streamlabs takes no BTC, and there is no rate to convert it.
        assert!(pass(&mut ledger, &delivery, LATER).is_empty());
        assert!(
            ledger
                .waiting_for_rate("mock", settings, LATER)
                .unwrap()
                .is_empty()
        );

        let hour = Timestamp::from_secs(LATER.as_secs() + crate::sink::STUCK_AFTER);
        let queue = ledger.review_queue("mock", settings, hour).unwrap();
        let [
            crate::review::Item::Waiting {
                id,
                sats: 4762,
                currency,
                ..
            },
        ] = &queue[..]
        else {
            panic!("{queue:?}")
        };
        assert_eq!(currency, "USD");
        ledger.drop_waiting(*id, "mock", settings, hour).unwrap();
        assert!(
            ledger
                .review_queue("mock", settings, hour)
                .unwrap()
                .is_empty()
        );
        assert!(ledger.drop_waiting(*id, "mock", settings, hour).is_err());
        // Skipped on this sink: never posted.
        assert!(pass(&mut ledger, &delivery, hour).is_empty());
        assert_eq!(
            deliveries(&ledger),
            [(
                1,
                "skipped".to_owned(),
                "no_rate".to_owned(),
                None,
                None,
                None
            )]
        );
    }
}
