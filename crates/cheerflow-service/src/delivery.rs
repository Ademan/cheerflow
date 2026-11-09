//! What each credit becomes (`cheerflow-wallet.md` §3.10.2,
//! `phase-c-findings.md` C10, `browser-source.md` §6.1). [`classify`] is the
//! part every consumer shares: whether a credit is delivered yet, as what
//! kind of cheer, covering which sats, and whether it may alert. [`decide`]
//! renders that for Streamlabs-style sinks: how much, in which currency,
//! under which name and message. No I/O; the ledger stores the result.

use bitcoin::hashes::{Hash, sha256};
use cheerflow_proto::amount::{Amount, Decimal, Rate};
use cheerflow_proto::currency::Currency;
use cheerflow_proto::reply::Quote;
use nostr::key::PublicKey;
use nostr::types::Timestamp;

use crate::ledger::Credit;

/// The currencies Streamlabs accepts (its currency-codes page, read
/// 2026-11-06), sorted.
pub const STREAMLABS_CURRENCIES: [&str; 22] = [
    "AUD", "BRL", "CAD", "CHF", "CZK", "DKK", "EUR", "GBP", "HKD", "ILS", "MXN", "MYR", "NOK",
    "NZD", "PHP", "PLN", "RUB", "SEK", "SGD", "THB", "TRY", "USD",
];

/// Streamlabs' limits on `name` (2 to 25) and `message` (under 255).
const NAME_MAX: usize = 25;
const NAME_MIN: usize = 2;
const MESSAGE_MAX: usize = 254;
const ANONYMOUS: &str = "Anonymous";

/// How long after its request a cheer may still alert.
pub const ALERT_AGE: u64 = 60 * 60;

pub fn streamlabs_accepts(currency: Currency) -> bool {
    STREAMLABS_CURRENCIES
        .binary_search(&currency.code())
        .is_ok()
}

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
}

impl Settings {
    /// Where donations go that can't be posted in their own currency: the
    /// streamer's currency, or USD if Streamlabs doesn't take it.
    pub fn fallback_currency(&self) -> Currency {
        self.currency
            .filter(|&currency| streamlabs_accepts(currency))
            .unwrap_or_else(|| Currency::from_code("USD").expect("a currency"))
    }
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

/// What to do with a credit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Not yet: a below-`min` payment while its request can still be
    /// accepted, or a conversion without a rate.
    Wait(&'static str),
    /// Never posted, for this reason.
    Skip(&'static str),
    Post(Donation),
}

/// A donation as it will be posted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Donation {
    pub name: String,
    pub message: String,
    pub identifier: String,
    pub currency: Currency,
    /// In minor units of `currency`.
    pub amount_minor: u64,
    /// The sats this donation covers.
    pub sats: u64,
    /// The rate used to convert sats, if any.
    pub rate: Option<Quote>,
    pub alert: bool,
    /// Why it alerts or doesn't, or why the message is left out.
    pub reason: &'static str,
}

impl Donation {
    /// The amount as Streamlabs takes it, e.g. `"5.00"`.
    pub fn amount(&self) -> String {
        format_minor(self.amount_minor, self.currency)
    }
}

/// Decides what credit `u` becomes on a Streamlabs-style sink: its
/// [`classify`]ing, rendered with Streamlabs' names, message length and
/// currencies. `quote` is the current rate for [`Settings::fallback_currency`],
/// needed only to convert.
pub fn decide(
    u: &Undelivered,
    settings: &Settings,
    quote: Option<&Quote>,
    now: Timestamp,
) -> Decision {
    let classified = match classify(u, settings.alert_age, now) {
        Classification::Wait(reason) => return Decision::Wait(reason),
        Classification::Skip(reason) => return Decision::Skip(reason),
        Classification::Deliver(classified) => classified,
    };
    let credit = &u.credit;
    let fresh = classified.fresh;
    let (name, message, alert, reason) = match classified.suggest {
        Suggest::None => (ANONYMOUS.to_owned(), String::new(), false, "below_min"),
        suggest => {
            let name = donor_name(u.name.as_deref());
            let with_message = suggest == Suggest::Alert;
            let message = if with_message {
                truncate(&u.message, MESSAGE_MAX)
            } else {
                String::new()
            };
            let reason = match (fresh, with_message) {
                (false, _) => "old",
                (true, true) => "fresh",
                (true, false) => "fresh_name_only",
            };
            (name, message, fresh, reason)
        }
    };

    // The donation covers the request's counted sats not yet posted, so an
    // alert includes the below-`min` payments before it.
    let sats = classified.sats;
    let own = match &u.requested {
        Amount::Fiat(fiat) if streamlabs_accepts(fiat.currency()) => Some(fiat.currency()),
        _ => None,
    };
    let (currency, amount_minor, rate) = match own {
        Some(currency) => {
            // Exactly as credited, in the request's own currency.
            let Some(Amount::Fiat(credited)) = &credit.credited else {
                return Decision::Skip("out_of_range");
            };
            let Some(total) = to_minor(credited.value(), currency) else {
                return Decision::Skip("out_of_range");
            };
            let posted = match u.posted {
                Some((c, minor)) if c == currency => minor,
                Some(_) => return Decision::Skip("currency_changed"),
                None => 0,
            };
            (currency, total.saturating_sub(posted), None)
        }
        None => {
            let currency = settings.fallback_currency();
            let Some(quote) = quote.filter(|q| q.currency == currency) else {
                return Decision::Wait("no_rate");
            };
            let Some(minor) = convert(sats, quote.rate, currency) else {
                return Decision::Skip("out_of_range");
            };
            (currency, minor, Some(quote.clone()))
        }
    };
    if amount_minor == 0 {
        return Decision::Skip("zero");
    }
    Decision::Post(Donation {
        name,
        message,
        identifier: identifier(&settings.salt, &u.payer),
        currency,
        amount_minor,
        sats,
        rate,
        alert,
        reason,
    })
}

/// The donor identifier: `sha256(salt ‖ payer pubkey)`, hex.
pub fn identifier(salt: &[u8; 32], payer: &PublicKey) -> String {
    let mut data = [0u8; 64];
    data[..32].copy_from_slice(salt);
    data[32..].copy_from_slice(&payer.to_bytes());
    sha256::Hash::hash(&data).to_string()
}

/// The viewer's name cut to 25 code points; under 2, or missing, is
/// "Anonymous".
fn donor_name(name: Option<&str>) -> String {
    let name = truncate(name.unwrap_or("").trim(), NAME_MAX);
    if name.chars().count() < NAME_MIN {
        ANONYMOUS.to_owned()
    } else {
        name
    }
}

fn truncate(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Decimal places Streamlabs gets for `currency`: its ISO 4217 minor units.
fn places(currency: Currency) -> u32 {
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
mod tests {
    use cheerflow_proto::amount::Sats;
    use cheerflow_proto::method::Method;
    use cheerflow_proto::receipt::ReceiptStatus;

    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn currency(code: &str) -> Currency {
        Currency::from_code(code).unwrap()
    }

    fn payer() -> PublicKey {
        nostr::key::Keys::parse(&format!("{:064x}", 3))
            .unwrap()
            .public_key()
    }

    fn settings() -> Settings {
        Settings {
            currency: Some(currency("EUR")),
            alert_age: ALERT_AGE,
            salt: [7; 32],
        }
    }

    fn quote(code: &str, rate: &str) -> Quote {
        Quote {
            rate: Rate::parse(rate).unwrap(),
            currency: currency(code),
            timestamp: Timestamp::from_secs(NOW),
            sources: "median:coinbase".to_owned(),
        }
    }

    /// A $5 request for 5,000 sats, credited `sats` (counted) bringing the
    /// total to `total`.
    fn undelivered(sats: u64, total: u64, status: ReceiptStatus, alert: bool) -> Undelivered {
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

    fn post(decision: Decision) -> Donation {
        match decision {
            Decision::Post(donation) => donation,
            other => panic!("{other:?}"),
        }
    }

    fn now() -> Timestamp {
        Timestamp::from_secs(NOW)
    }

    #[test]
    fn the_alert_posts_the_credited_amount_with_the_message() {
        let u = undelivered(5_000, 5_000, ReceiptStatus::Accepted, true);
        let donation = post(decide(&u, &settings(), None, now()));
        assert_eq!(donation.amount(), "5.00");
        assert_eq!(donation.currency, currency("USD"));
        assert_eq!(
            (donation.name.as_str(), donation.message.as_str()),
            ("viewer", "hello")
        );
        assert!(donation.alert);
        assert_eq!(donation.rate, None);
        assert_eq!(donation.identifier, identifier(&[7; 32], &payer()));
    }

    #[test]
    fn an_old_request_is_credited_without_an_alert() {
        let mut u = undelivered(5_000, 5_000, ReceiptStatus::Accepted, true);
        u.request_received_at = Timestamp::from_secs(NOW - ALERT_AGE);
        let donation = post(decide(&u, &settings(), None, now()));
        assert!(!donation.alert);
        assert_eq!(donation.reason, "old");
        assert_eq!(donation.message, "hello");
    }

    #[test]
    fn the_alert_includes_earlier_payments_below_min() {
        let mut first = undelivered(2_000, 2_000, ReceiptStatus::BelowMin, false);
        first.alert_follows = true;
        assert_eq!(
            decide(&first, &settings(), None, now()),
            Decision::Skip("in_alert")
        );
        let second = undelivered(3_000, 5_000, ReceiptStatus::Accepted, true);
        assert_eq!(
            post(decide(&second, &settings(), None, now())).amount(),
            "5.00"
        );
    }

    #[test]
    fn below_min_waits_then_posts_as_anonymous() {
        let mut u = undelivered(2_000, 2_000, ReceiptStatus::BelowMin, false);
        assert_eq!(
            decide(&u, &settings(), None, now()),
            Decision::Wait("may_reach_min")
        );
        u.expired = true;
        let donation = post(decide(&u, &settings(), None, now()));
        assert_eq!(donation.amount(), "2.00");
        assert_eq!(
            (donation.name.as_str(), donation.message.as_str()),
            ("Anonymous", "")
        );
        assert!(!donation.alert);
        assert_eq!(donation.reason, "below_min");
    }

    #[test]
    fn a_late_alert_covers_only_what_wasnt_posted() {
        let mut u = undelivered(3_000, 5_000, ReceiptStatus::Accepted, true);
        u.posted_sats = 2_000;
        u.posted = Some((currency("USD"), 200));
        assert_eq!(post(decide(&u, &settings(), None, now())).amount(), "3.00");
    }

    #[test]
    fn a_later_payment_repeats_the_message_only_if_it_meets_min_alone() {
        let mut small = undelivered(1_000, 6_000, ReceiptStatus::Accepted, false);
        small.posted_sats = 5_000;
        small.posted = Some((currency("USD"), 500));
        let donation = post(decide(&small, &settings(), None, now()));
        assert_eq!(
            (donation.amount().as_str(), donation.message.as_str()),
            ("1.00", "")
        );
        assert_eq!(donation.reason, "fresh_name_only");
        assert!(donation.alert);

        let mut large = undelivered(4_000, 9_000, ReceiptStatus::Accepted, false);
        large.posted_sats = 5_000;
        large.posted = Some((currency("USD"), 500));
        let donation = post(decide(&large, &settings(), None, now()));
        assert_eq!(
            (donation.amount().as_str(), donation.message.as_str()),
            ("4.00", "hello")
        );
    }

    #[test]
    fn btc_and_unsupported_currencies_convert_to_the_fallback() {
        let mut u = undelivered(5_000, 5_000, ReceiptStatus::Accepted, true);
        u.requested = Amount::Btc(Sats::new(5_000).unwrap());
        u.credit.credited = Some(u.requested);
        assert_eq!(
            decide(&u, &settings(), None, now()),
            Decision::Wait("no_rate")
        );
        let usd = quote("USD", "100000");
        assert_eq!(
            decide(&u, &settings(), Some(&usd), now()),
            Decision::Wait("no_rate")
        );
        let eur = quote("EUR", "90000.5");
        let donation = post(decide(&u, &settings(), Some(&eur), now()));
        // 5,000 sats × €90,000.50 = €4.5000250 → €4.50.
        assert_eq!(
            (donation.amount().as_str(), donation.currency),
            ("4.50", currency("EUR"))
        );
        assert_eq!(donation.rate, Some(eur));

        // A fiat currency Streamlabs doesn't take converts too.
        let mut u = undelivered(5_000, 5_000, ReceiptStatus::Accepted, true);
        u.requested = Amount::parse("500", "JPY").unwrap();
        let donation = post(decide(&u, &settings(), Some(&quote("EUR", "90000")), now()));
        assert_eq!(donation.amount(), "4.50");
    }

    #[test]
    fn the_fallback_is_usd_when_streamlabs_doesnt_take_the_streamers_currency() {
        let mut settings = settings();
        assert_eq!(settings.fallback_currency(), currency("EUR"));
        settings.currency = Some(currency("JPY"));
        assert_eq!(settings.fallback_currency(), currency("USD"));
        settings.currency = None;
        assert_eq!(settings.fallback_currency(), currency("USD"));
    }

    #[test]
    fn uncounted_and_zero_amounts_are_skipped() {
        let mut u = undelivered(100, 5_000, ReceiptStatus::Accepted, false);
        u.credit.counted = false;
        assert_eq!(
            decide(&u, &settings(), None, now()),
            Decision::Skip("not_counted")
        );

        // 4 sats more on a $5/5,000-sat request: credited $5.00 + 0.4¢ rounds
        // to $5.00, already posted.
        let mut u = undelivered(4, 5_004, ReceiptStatus::Accepted, false);
        u.posted_sats = 5_000;
        u.posted = Some((currency("USD"), 500));
        assert_eq!(decide(&u, &settings(), None, now()), Decision::Skip("zero"));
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
    fn names_and_messages_fit_streamlabs() {
        assert_eq!(donor_name(None), "Anonymous");
        assert_eq!(donor_name(Some(" x ")), "Anonymous");
        assert_eq!(donor_name(Some("ab")), "ab");
        let long = "ü".repeat(30);
        assert_eq!(donor_name(Some(&long)).chars().count(), 25);
        assert_eq!(truncate(&"m".repeat(300), MESSAGE_MAX).len(), 254);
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
