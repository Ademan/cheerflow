//! The overlay's cheers feed (`browser-source.md` §5.3, §6.2): one cheer
//! per request, versioned. Each time a payment to a request is credited, or
//! its invoice expires, a new version of its cheer is written, holding
//! every payment so far; widgets keep the latest version of each. Prepared
//! on the service's own ledger connection; read by the overlay server
//! ([`super::store`]).

use bitcoin::hashes::{Hash, sha256};
use cheerflow_proto::amount::Amount;
use cheerflow_proto::currency::Currency;
use cheerflow_proto::reply::Quote;
use nostr::event::UnsignedEvent;
use nostr::key::PublicKey;
use nostr::types::Timestamp;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};

use super::rules::{self, Money};
use crate::delivery::{self, Settings};
use crate::ledger::{Credit, Ledger, read_credits, secs};

/// Credits `c` not yet in a version of their request's cheer.
const NEW_CREDITS: &str = "c.id > coalesce((SELECT max(o.last_credit) FROM overlay_cheers o
                                            WHERE o.request_id = c.request_id), 0)";

/// What one preparing pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Prepared {
    /// The versions written, by feed position.
    pub versions: Vec<i64>,
}

impl Ledger {
    /// Whether some credit isn't in the feed yet, so preparing may need a
    /// rate.
    pub fn has_undecided_feed(&self) -> anyhow::Result<bool> {
        Ok(self.conn.query_row(
            &format!("SELECT EXISTS (SELECT 1 FROM credits c WHERE {NEW_CREDITS})"),
            [],
            |row| row.get(0),
        )?)
    }

    /// Writes a new version of each cheer with payments credited since its
    /// last version, in the order they were credited, and of each cheer
    /// whose invoice has expired (with `grace`) since. `quote` is the
    /// current rate for the streamer's currency, if one could be had:
    /// without it, payments that need converting have no `local` amount.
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
        let mut prepared = Prepared::default();
        let requests: Vec<String> = tx
            .prepare(&format!(
                "SELECT c.request_id FROM credits c WHERE {NEW_CREDITS}
                 GROUP BY c.request_id ORDER BY min(c.id)"
            ))?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        for request_id in requests {
            let previous = latest(&tx, &request_id)?;
            let after = previous.as_ref().map_or(0, |p| p.last_credit);
            let credits = read_credits(
                &tx,
                "c.request_id = ?1 AND c.id > ?2",
                params![request_id, after],
            )?;
            // A request with nothing counted isn't a cheer yet.
            if previous.is_none() && !credits.iter().any(|c| c.counted) {
                continue;
            }
            let request = request_info(&tx, &request_id, settings, grace)?;
            let version = build(&tx, &request, previous, &credits, settings, quote, now)?;
            prepared
                .versions
                .push(write(&tx, &request_id, &version, now)?);
        }
        // Cheers whose invoice expired since their last version.
        let expired: Vec<String> = tx
            .prepare(
                "SELECT o.request_id FROM overlay_cheers o
                 WHERE o.seq = (SELECT max(seq) FROM overlay_cheers
                                WHERE request_id = o.request_id)
                   AND NOT o.expired
                   AND json_extract(o.cheer, '$.expires_at') <= ?1
                 ORDER BY o.seq",
            )?
            .query_map(params![secs(now)], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        for request_id in expired {
            let mut version = latest(&tx, &request_id)?.expect("the cheer just found");
            version.version += 1;
            version.expired = true;
            version.cheer["version"] = json!(version.version);
            prepared
                .versions
                .push(write(&tx, &request_id, &version, now)?);
        }
        tx.commit()?;
        Ok(prepared)
    }
}

/// A version of a cheer, as stored.
#[derive(Debug, Clone)]
struct Version {
    version: u64,
    /// The last credit in it.
    last_credit: i64,
    /// The request's credited amount so far, in minor units of the
    /// requested currency; `None` for BTC requests, or none yet.
    credited_minor: Option<u64>,
    /// Written once the invoice had expired, with its grace.
    expired: bool,
    cheer: Value,
}

/// The request's latest version, if it has one.
fn latest(tx: &Transaction<'_>, request_id: &str) -> anyhow::Result<Option<Version>> {
    let row = tx
        .query_row(
            "SELECT version, last_credit, credited_minor, expired, cheer FROM overlay_cheers
             WHERE request_id = ?1 ORDER BY seq DESC LIMIT 1",
            params![request_id],
            |row| {
                Ok((
                    row.get::<_, u64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<u64>>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?;
    row.map(|(version, last_credit, credited_minor, expired, cheer)| {
        Ok(Version {
            version,
            last_credit,
            credited_minor,
            expired,
            cheer: serde_json::from_str(&cheer)?,
        })
    })
    .transpose()
}

/// Writes `version`; returns its feed position.
fn write(
    tx: &Transaction<'_>,
    request_id: &str,
    version: &Version,
    now: Timestamp,
) -> anyhow::Result<i64> {
    let cheer = &version.cheer;
    let last_paid_at = cheer["payments"]
        .as_array()
        .and_then(|payments| payments.iter().filter_map(|p| p["at"].as_u64()).max())
        .unwrap_or(0);
    tx.execute(
        "INSERT INTO overlay_cheers (request_id, cheer_id, version, last_credit, credited_minor,
                                     expired, last_paid_at, cheer, written_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            request_id,
            cheer["id"].as_str(),
            version.version,
            version.last_credit,
            version.credited_minor,
            version.expired,
            last_paid_at,
            cheer.to_string(),
            secs(now),
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

/// What a cheer says about its request.
struct RequestInfo {
    request_id: String,
    handle: String,
    received_at: u64,
    /// The invoice's expiry plus its grace.
    expires_at: u64,
    invoiced_sats: u64,
    name: Option<String>,
    message: String,
    payer: PublicKey,
    requested: Amount,
}

fn request_info(
    tx: &Transaction<'_>,
    request_id: &str,
    settings: &Settings,
    grace: u64,
) -> anyhow::Result<RequestInfo> {
    let (received_at, rumor, amount, denomination, expires_at, invoiced_sats): (
        u64,
        String,
        String,
        String,
        u64,
        u64,
    ) = tx.query_row(
        "SELECT r.received_at, r.rumor, r.amount, r.denomination, i.expires_at, i.sats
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
                row.get(5)?,
            ))
        },
    )?;
    let rumor = UnsignedEvent::from_json(&rumor)?;
    let request = cheerflow_proto::request::Request::from_rumor(&rumor)?.request;
    Ok(RequestInfo {
        request_id: request_id.to_owned(),
        handle: request_handle(&settings.salt, request_id),
        received_at,
        expires_at: expires_at + grace,
        invoiced_sats,
        name: request.name.map(|name| settings.blocked.mask(&name)),
        message: settings.blocked.mask(&request.message),
        payer: request.payer,
        requested: Amount::parse(&amount, &denomination)?,
    })
}

/// The next version of a request's cheer: `previous` (if any) with
/// `credits` added.
fn build(
    tx: &Transaction<'_>,
    request: &RequestInfo,
    previous: Option<Version>,
    credits: &[Credit],
    settings: &Settings,
    quote: Option<&Quote>,
    now: Timestamp,
) -> anyhow::Result<Version> {
    let requested_currency = match &request.requested {
        Amount::Fiat(fiat) => Some(fiat.currency()),
        _ => None,
    };
    let (mut payments, mut credited_minor, version, mut last_credit) = match &previous {
        Some(previous) => (
            previous.cheer["payments"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            previous.credited_minor,
            previous.version + 1,
            previous.last_credit,
        ),
        None => (Vec::new(), None, 1, 0),
    };
    for credit in credits {
        let at: u64 = tx.query_row(
            "SELECT credited_at FROM credits WHERE id = ?1",
            params![credit.id],
            |row| row.get(0),
        )?;
        // This payment's share of the request's credited amount, which the
        // ledger keeps as a running total.
        let mut credited = None;
        if credit.counted
            && let (Some(currency), Some(Amount::Fiat(total))) =
                (requested_currency, &credit.credited)
            && let Some(total) = delivery::to_minor(total.value(), currency)
        {
            credited = Some((currency, total.saturating_sub(credited_minor.unwrap_or(0))));
            credited_minor = Some(total);
        }
        // In the streamer's currency: exactly as credited if that's the
        // request's own, else the sats at the current rate.
        let local = match settings.currency {
            Some(currency) if credit.counted => match credited {
                Some((own, minor)) if own == currency => Some((currency, minor)),
                _ => quote
                    .filter(|quote| quote.currency == currency)
                    .and_then(|quote| delivery::convert(credit.sats, quote.rate, currency))
                    .map(|minor| (currency, minor)),
            },
            _ => None,
        };
        payments.push(json!({
            "seq": credit.id,
            "at": at,
            "method": credit.method.name(),
            "sats": credit.sats,
            "counted": credit.counted,
            "credited": money(credited),
            "local": money(local),
        }));
        last_credit = credit.id;
    }
    let counted: Vec<&Value> = payments.iter().filter(|p| p["counted"] == true).collect();
    let sats: u64 = counted.iter().filter_map(|p| p["sats"].as_u64()).sum();
    let locals: Vec<Option<Money>> = counted
        .iter()
        .map(|p| Money::from_json(&p["local"]))
        .collect();
    let local = if locals.is_empty() {
        None
    } else {
        rules::sum(locals.iter().map(Option::as_ref))
    };
    // The minimum that applies to what was counted: the highest of its
    // methods' (as crediting evaluates it, cheerflow-wallet.md §3.9).
    let min_sats: u64 = tx.query_row(
        "SELECT coalesce(max(min_sats), 0) FROM destinations
         WHERE request_id = ?1
           AND method IN (SELECT method FROM credits WHERE request_id = ?1 AND counted)",
        params![request.request_id],
        |row| row.get(0),
    )?;
    let cheer = json!({
        "id": request.handle,
        "version": version,
        "requested_at": request.received_at,
        "expires_at": request.expires_at,
        "name": request.name,
        "message": request.message,
        "donor": delivery::identifier(&settings.salt, &request.payer),
        "requested": {
            "value": request.requested.to_value_string(),
            "currency": request.requested.denomination().code(),
        },
        "invoiced_sats": request.invoiced_sats,
        "min_sats": min_sats,
        "payments": payments,
        "sats": sats,
        "credited": money(requested_currency.zip(credited_minor)),
        "local": local.as_ref().map_or(Value::Null, Money::to_json),
        "test": false,
    });
    Ok(Version {
        version,
        last_credit,
        credited_minor,
        expired: now.as_secs() >= request.expires_at,
        cheer,
    })
}

fn money(amount: Option<(Currency, u64)>) -> Value {
    match amount {
        Some((currency, minor)) => json!({
            "value": delivery::format_minor(minor, currency),
            "currency": currency.code(),
        }),
        None => Value::Null,
    }
}

/// An opaque, stable handle for a request: its cheer's id, without giving
/// widgets the request id (`browser-source.md` §5.3).
pub fn request_handle(salt: &[u8; 32], request_id: &str) -> String {
    let mut data = Vec::with_capacity(32 + 8 + request_id.len());
    data.extend_from_slice(salt);
    data.extend_from_slice(b"request:");
    data.extend_from_slice(request_id.as_bytes());
    let hash = sha256::Hash::hash(&data).to_string();
    format!("r_{}", &hash[..24])
}
