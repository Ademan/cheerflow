//! What each credit becomes (`cheerflow-wallet.md` §3.10.2,
//! `phase-c-findings.md` C10, `browser-source.md` §6.1). [`classify`] is the
//! part every consumer shares: whether a credit is delivered yet, as what
//! kind of cheer, covering which sats, and whether it may alert. Each sink
//! renders that its own way: [`streamlabs::decide`] as a donation, the
//! overlay's feed as a cheer object. No I/O; the ledger stores the result.

pub mod streamlabs;

use bitcoin::hashes::{Hash, sha256};
use cheerflow_proto::amount::{Amount, Decimal, Rate};
use cheerflow_proto::currency::Currency;
use nostr::key::PublicKey;
use nostr::types::Timestamp;

use crate::ledger::Credit;

/// How long after its request a cheer may still alert.
pub const ALERT_AGE: u64 = 60 * 60;

/// The streamer's choices that shape donations.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The streamer's currency, if set (`browser-source.md` §6.5).
    pub currency: Option<Currency>,
    /// A cheer alerts only if its request arrived less than this many
    /// seconds before it is prepared.
    pub alert_age: u64,
    /// Salts the donor identifier (`cheerflow-wallet.md` §3.1, role `2'`).
    pub salt: [u8; 32],
    /// The words hidden in names and messages ([`crate::filter`]).
    pub blocked: crate::filter::Blocked,
}

/// A credit with no delivery yet, and what deciding about it needs.
#[derive(Clone, Debug)]
pub struct Undelivered {
    pub credit: Credit,
    pub request_received_at: Timestamp,
    pub name: Option<String>,
    pub message: String,
    pub payer: PublicKey,
    pub requested: Amount,
    /// The `min`, in sats, for the credit's method.
    pub min_sats: u64,
    /// The request's invoice has expired, with its grace.
    pub expired: bool,
    /// A later credit of the request first met `min`.
    pub alert_follows: bool,
    /// What the request's earlier donations cover: sats, and the amount in
    /// minor units of `currency` (`None` if there are none).
    pub posted_sats: u64,
    pub posted: Option<(Currency, u64)>,
}

/// What kind of cheer a delivered credit is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The payment that first met `min`, with any earlier ones.
    Cheer,
    /// A later counted payment of a request already accepted.
    TopUp,
    /// The request's counted payments, which never met `min`.
    BelowMin,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Cheer => "cheer",
            Kind::TopUp => "top_up",
            Kind::BelowMin => "below_min",
        }
    }
}

/// The service's suggestion for showing a credit (`browser-source.md` §5.4).
/// Sinks that can't decide (Streamlabs) apply it; widgets may not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suggest {
    /// An alert with name and message.
    Alert,
    /// An alert with the name only: a top-up that doesn't meet `min` alone.
    NameOnly,
    /// No alert: below `min`.
    None,
}

impl Suggest {
    pub fn name(self) -> &'static str {
        match self {
            Suggest::Alert => "alert",
            Suggest::NameOnly => "name_only",
            Suggest::None => "none",
        }
    }
}

/// A credit ready to deliver, as every consumer sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Classified {
    pub kind: Kind,
    /// This payment alone meets `min` (always for [`Kind::Cheer`], never for
    /// [`Kind::BelowMin`]).
    pub meets_min: bool,
    /// The request's counted sats this delivery covers: those not yet
    /// covered by the consumer's earlier deliveries.
    pub sats: u64,
    /// The request arrived less than the alert age ago.
    pub fresh: bool,
    pub suggest: Suggest,
}

/// Whether, and as what, a credit is delivered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Classification {
    /// Not yet: a below-`min` payment while its request can still be
    /// accepted.
    Wait(&'static str),
    /// Never delivered, for this reason.
    Skip(&'static str),
    Deliver(Classified),
}

/// The sink-neutral part of the decision (`browser-source.md` §6.1):
/// uncounted payments are never delivered; a below-`min` payment waits
/// while its request can still reach `min`, and is folded into the alert if
/// it does; everything else is delivered, covering the request's counted
/// sats not yet delivered.
pub fn classify(u: &Undelivered, alert_age: u64, now: Timestamp) -> Classification {
    let credit = &u.credit;
    if !credit.counted {
        return Classification::Skip("not_counted");
    }
    let accepted = credit.status == cheerflow_proto::receipt::ReceiptStatus::Accepted;
    if !accepted {
        if u.alert_follows {
            // The alert's delivery will include it.
            return Classification::Skip("in_alert");
        }
        if !u.expired {
            return Classification::Wait("may_reach_min");
        }
    }
    let fresh = now
        .as_secs()
        .saturating_sub(u.request_received_at.as_secs())
        < alert_age;
    let (kind, meets_min, suggest) = if !accepted {
        (Kind::BelowMin, false, Suggest::None)
    } else if credit.alert {
        (Kind::Cheer, true, Suggest::Alert)
    } else if credit.sats >= u.min_sats {
        (Kind::TopUp, true, Suggest::Alert)
    } else {
        (Kind::TopUp, false, Suggest::NameOnly)
    };
    Classification::Deliver(Classified {
        kind,
        meets_min,
        sats: credit.total.saturating_sub(u.posted_sats),
        fresh,
        suggest,
    })
}

/// The donor identifier: `sha256(salt ‖ payer pubkey)`, hex.
pub fn identifier(salt: &[u8; 32], payer: &PublicKey) -> String {
    let mut data = [0u8; 64];
    data[..32].copy_from_slice(salt);
    data[32..].copy_from_slice(&payer.to_bytes());
    sha256::Hash::hash(&data).to_string()
}

/// Decimal places for `currency`: its ISO 4217 minor units (2 if it has
/// none).
pub(crate) fn places(currency: Currency) -> u32 {
    currency.minor_units().map_or(2, u32::from)
}

/// `value` in minor units of `currency`, rounded half up.
pub fn to_minor(value: Decimal, currency: Currency) -> Option<u64> {
    let (m, p) = (u128::from(value.mantissa()), u32::from(value.decimals()));
    let e = places(currency);
    let minor = if p <= e {
        m.checked_mul(10u128.pow(e - p))?
    } else {
        let unit = 10u128.pow(p - e);
        let (q, r) = (m / unit, m % unit);
        q + u128::from(r >= unit - r)
    };
    u64::try_from(minor).ok()
}

/// `sats` at `rate` (per BTC), in minor units of `currency`, rounded half up.
pub fn convert(sats: u64, rate: Rate, currency: Currency) -> Option<u64> {
    let (r, q) = (
        u128::from(rate.value().mantissa()),
        u32::from(rate.value().decimals()),
    );
    let numerator = u128::from(sats)
        .checked_mul(r)?
        .checked_mul(10u128.pow(places(currency)))?;
    let denominator = 10u128.pow(8 + q);
    let (quotient, remainder) = (numerator / denominator, numerator % denominator);
    u64::try_from(quotient + u128::from(remainder >= denominator - remainder)).ok()
}

/// `minor` units of `currency` as a decimal string with all its places.
pub fn format_minor(minor: u64, currency: Currency) -> String {
    let e = places(currency) as usize;
    if e == 0 {
        return minor.to_string();
    }
    let digits = format!("{minor:0>width$}", width = e + 1);
    let (integer, fraction) = digits.split_at(digits.len() - e);
    format!("{integer}.{fraction}")
}

#[cfg(test)]
pub(crate) mod tests {
    use cheerflow_proto::amount::Sats;
    use cheerflow_proto::method::Method;
    use cheerflow_proto::receipt::ReceiptStatus;
    use cheerflow_proto::reply::Quote;

    use super::*;

    pub(crate) const NOW: u64 = 1_800_000_000;

    pub(crate) fn currency(code: &str) -> Currency {
        Currency::from_code(code).unwrap()
    }

    pub(crate) fn payer() -> PublicKey {
        nostr::key::Keys::parse(&format!("{:064x}", 3))
            .unwrap()
            .public_key()
    }

    pub(crate) fn settings() -> Settings {
        Settings {
            currency: Some(currency("EUR")),
            alert_age: ALERT_AGE,
            salt: [7; 32],
            blocked: crate::filter::Blocked::default(),
        }
    }

    pub(crate) fn quote(code: &str, rate: &str) -> Quote {
        Quote {
            rate: Rate::parse(rate).unwrap(),
            currency: currency(code),
            timestamp: Timestamp::from_secs(NOW),
            sources: "median:coinbase".to_owned(),
        }
    }

    /// A $5 request for 5,000 sats, credited `sats` (counted) bringing the
    /// total to `total`.
    pub(crate) fn undelivered(
        sats: u64,
        total: u64,
        status: ReceiptStatus,
        alert: bool,
    ) -> Undelivered {
        let requested = Amount::parse("5.00", "USD").unwrap();
        let credited = crate::credit::credited(
            &requested,
            Sats::new(total).unwrap(),
            Sats::new(5_000).unwrap(),
        );
        Undelivered {
            credit: Credit {
                id: 1,
                request_id: "r".to_owned(),
                method: Method::Ark,
                payment_id: "p".to_owned(),
                sats,
                counted: true,
                total,
                status,
                alert,
                credited,
            },
            request_received_at: Timestamp::from_secs(NOW - 60),
            name: Some("viewer".to_owned()),
            message: "hello".to_owned(),
            payer: payer(),
            requested,
            min_sats: 4_000,
            expired: false,
            alert_follows: false,
            posted_sats: 0,
            posted: None,
        }
    }

    pub(crate) fn now() -> Timestamp {
        Timestamp::from_secs(NOW)
    }

    #[test]
    fn classify_tells_cheers_top_ups_and_below_min_apart() {
        let cheer = undelivered(5_000, 5_000, ReceiptStatus::Accepted, true);
        assert_eq!(
            classify(&cheer, ALERT_AGE, now()),
            Classification::Deliver(Classified {
                kind: Kind::Cheer,
                meets_min: true,
                sats: 5_000,
                fresh: true,
                suggest: Suggest::Alert,
            })
        );

        let mut small = undelivered(1_000, 6_000, ReceiptStatus::Accepted, false);
        small.posted_sats = 5_000;
        let Classification::Deliver(top_up) = classify(&small, ALERT_AGE, now()) else {
            panic!()
        };
        assert_eq!(
            (top_up.kind, top_up.meets_min, top_up.sats, top_up.suggest),
            (Kind::TopUp, false, 1_000, Suggest::NameOnly)
        );

        let large = undelivered(4_000, 9_000, ReceiptStatus::Accepted, false);
        let Classification::Deliver(top_up) = classify(&large, ALERT_AGE, now()) else {
            panic!()
        };
        assert_eq!((top_up.meets_min, top_up.suggest), (true, Suggest::Alert));

        let mut below = undelivered(2_000, 2_000, ReceiptStatus::BelowMin, false);
        below.expired = true;
        below.request_received_at = Timestamp::from_secs(NOW - ALERT_AGE);
        let Classification::Deliver(below) = classify(&below, ALERT_AGE, now()) else {
            panic!()
        };
        assert_eq!(
            (below.kind, below.meets_min, below.fresh, below.suggest),
            (Kind::BelowMin, false, false, Suggest::None)
        );
    }

    #[test]
    fn amounts_format_with_the_currencys_places() {
        assert_eq!(format_minor(500, currency("USD")), "5.00");
        assert_eq!(format_minor(5, currency("USD")), "0.05");
        assert_eq!(format_minor(500, currency("JPY")), "500");
        assert_eq!(
            to_minor(Decimal::parse("5.005").unwrap(), currency("USD")),
            Some(501)
        );
        assert_eq!(
            to_minor(Decimal::parse("5").unwrap(), currency("USD")),
            Some(500)
        );
    }

    #[test]
    fn the_identifier_depends_on_the_salt_and_the_payer() {
        let other = nostr::key::Keys::parse(&format!("{:064x}", 4))
            .unwrap()
            .public_key();
        let a = identifier(&[1; 32], &payer());
        assert_eq!(a.len(), 64);
        assert_eq!(a, identifier(&[1; 32], &payer()));
        assert_ne!(a, identifier(&[2; 32], &payer()));
        assert_ne!(a, identifier(&[1; 32], &other));
    }
}
