//! The overlay's cheers feed (`browser-source.md` §5.3, §6.2): every counted
//! credit becomes an entry, classified as every consumer classifies it
//! ([`delivery::classify`]), with everything a widget needs to decide what
//! to show. Prepared on the service's own ledger connection, alongside
//! Streamlabs deliveries; read by the overlay server ([`super::store`]).

use bitcoin::hashes::{Hash, sha256};
use cheerflow_proto::amount::Amount;
use cheerflow_proto::currency::Currency;
use cheerflow_proto::reply::Quote;
use nostr::types::Timestamp;
use rusqlite::{TransactionBehavior, params};
use serde_json::{Value, json};

use crate::delivery::{self, Classification, Classified, Settings, Undelivered};
use crate::ledger::{Ledger, secs, undelivered_credit};

/// Credits `c` with no feed row yet.
const UNDECIDED: &str = "NOT EXISTS (SELECT 1 FROM overlay_feed f WHERE f.credit_id = c.id)";

/// What one preparing pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Prepared {
    /// Feed entries added, by `seq`.
    pub entries: Vec<i64>,
    /// Credits decided not to enter the feed.
    pub skipped: u32,
}

impl Ledger {
    /// Whether some credit has no feed row yet, so preparing may need a rate.
    pub fn has_undecided_feed(&self) -> anyhow::Result<bool> {
        Ok(self.conn.query_row(
            &format!("SELECT EXISTS (SELECT 1 FROM credits c WHERE {UNDECIDED})"),
            [],
            |row| row.get(0),
        )?)
    }

    /// Decides every credit with no feed row yet, in the order they were
    /// made, and records each decision that isn't to wait: an entry, or a
    /// skip. `quote` is the current rate for the streamer's currency, if one
    /// could be had: without it, entries that need converting have no
    /// `local` amount.
    pub fn prepare_feed(
        &mut self,
        settings: &Settings,
        quote: Option<&Quote>,
        now: Timestamp,
        grace: u64,
    ) -> anyhow::Result<Prepared> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ids: Vec<i64> = tx
            .prepare(&format!(
                "SELECT c.id FROM credits c WHERE {UNDECIDED} ORDER BY c.id"
            ))?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let mut prepared = Prepared::default();
        for id in ids {
            let mut undelivered = undelivered_credit(&tx, id, now, grace)?;
            let request_id = undelivered.credit.request_id.clone();
            let (sats, credited): (u64, Option<u64>) = tx.query_row(
                "SELECT coalesce(sum(sats), 0), sum(credited_minor) FROM overlay_feed
                 WHERE request_id = ?1 AND state = 'entry'",
                params![request_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            undelivered.posted_sats = sats;
            match delivery::classify(&undelivered, settings.alert_age, now) {
                Classification::Wait(_) => continue,
                Classification::Skip(reason) => {
                    tx.execute(
                        "INSERT INTO overlay_feed (credit_id, request_id, state, reason,
                                                   decided_at)
                         VALUES (?1, ?2, 'skipped', ?3, ?4)",
                        params![id, request_id, reason, secs(now)],
                    )?;
                    prepared.skipped += 1;
                }
                Classification::Deliver(classified) => {
                    let credited_at: u64 = tx.query_row(
                        "SELECT credited_at FROM credits WHERE id = ?1",
                        params![id],
                        |row| row.get(0),
                    )?;
                    let entry = render(
                        &undelivered,
                        &classified,
                        credited.unwrap_or(0),
                        settings,
                        quote,
                        Timestamp::from_secs(credited_at),
                    );
                    let expires = undelivered.request_received_at.as_secs() + settings.alert_age;
                    tx.execute(
                        "INSERT INTO overlay_feed (credit_id, request_id, state, reason, sats,
                                                   credited_minor, suggest, offered,
                                                   alert_expires_at, cheer, decided_at)
                         VALUES (?1, ?2, 'entry', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                        params![
                            id,
                            request_id,
                            classified.kind.name(),
                            classified.sats,
                            entry.credited_minor,
                            classified.suggest.name(),
                            classified.fresh,
                            expires,
                            entry.cheer.to_string(),
                            secs(now),
                        ],
                    )?;
                    prepared.entries.push(tx.last_insert_rowid());
                }
            }
        }
        tx.commit()?;
        Ok(prepared)
    }
}

/// An entry as stored: the cheer object, and the share of the credited
/// amount it covers.
struct Entry {
    cheer: Value,
    credited_minor: Option<u64>,
}

/// The cheer object for a classified credit (`browser-source.md` §5.3),
/// without its `id`, which is its feed position. `credited_before` is the
/// credited amount, in minor units, the request's earlier entries covered.
fn render(
    u: &Undelivered,
    classified: &Classified,
    credited_before: u64,
    settings: &Settings,
    quote: Option<&Quote>,
    at: Timestamp,
) -> Entry {
    // The share of the request's credited fiat this entry covers.
    let credited = match (&u.requested, &u.credit.credited) {
        (Amount::Fiat(requested), Some(Amount::Fiat(credited))) => {
            let currency = requested.currency();
            delivery::to_minor(credited.value(), currency)
                .map(|total| (currency, total.saturating_sub(credited_before)))
        }
        _ => None,
    };
    // In the streamer's currency: exactly as credited if that is the
    // request's own, else the sats at the current rate.
    let local = settings.currency.and_then(|currency| match credited {
        Some((own, minor)) if own == currency => Some((currency, minor)),
        _ => quote
            .filter(|quote| quote.currency == currency)
            .and_then(|quote| delivery::convert(classified.sats, quote.rate, currency))
            .map(|minor| (currency, minor)),
    });
    let money = |amount: Option<(Currency, u64)>| match amount {
        Some((currency, minor)) => json!({
            "value": delivery::format_minor(minor, currency),
            "currency": currency.code(),
        }),
        None => Value::Null,
    };
    let requested = json!({
        "value": u.requested.to_value_string(),
        "currency": u.requested.denomination().code(),
    });
    let cheer = json!({
        "request": request_handle(&settings.salt, &u.credit.request_id),
        "at": at.as_secs(),
        "kind": classified.kind.name(),
        "name": u.name,
        "donor": delivery::identifier(&settings.salt, &u.payer),
        "message": u.message,
        "meets_min": classified.meets_min,
        "sats": classified.sats,
        "requested": requested,
        "credited": money(credited),
        "local": money(local),
        "method": u.credit.method.name(),
        "test": false,
    });
    Entry {
        cheer,
        credited_minor: credited.map(|(_, minor)| minor),
    }
}

/// An opaque, stable handle for a request: groups a cheer and its top-ups
/// without giving widgets the request id (`browser-source.md` §5.3).
fn request_handle(salt: &[u8; 32], request_id: &str) -> String {
    let mut data = Vec::with_capacity(32 + 8 + request_id.len());
    data.extend_from_slice(salt);
    data.extend_from_slice(b"request:");
    data.extend_from_slice(request_id.as_bytes());
    let hash = sha256::Hash::hash(&data).to_string();
    format!("r_{}", &hash[..24])
}
