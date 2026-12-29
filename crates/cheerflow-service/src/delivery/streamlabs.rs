//! Streamlabs' rendering of a delivery (`cheerflow-wallet.md` §3.10.2,
//! `phase-c-findings.md` C10): a [`classify`]ed credit as a donation
//! Streamlabs takes, with its names, message length and currencies. No I/O;
//! the Streamlabs sink ([`crate::streamlabs`]) posts the result.

use cheerflow_proto::amount::Amount;
use cheerflow_proto::currency::Currency;
use cheerflow_proto::reply::Quote;
use nostr::types::Timestamp;

use super::{
    Classification, Settings, Suggest, Undelivered, classify, convert, format_minor, identifier,
    to_minor,
};

/// The currencies Streamlabs accepts (its currency-codes page, read
/// 2026-11-06), sorted.
pub const CURRENCIES: [&str; 22] = [
    "AUD", "BRL", "CAD", "CHF", "CZK", "DKK", "EUR", "GBP", "HKD", "ILS", "MXN", "MYR", "NOK",
    "NZD", "PHP", "PLN", "RUB", "SEK", "SGD", "THB", "TRY", "USD",
];

/// Streamlabs' limits on `name` (2 to 25) and `message` (under 255).
const NAME_MAX: usize = 25;
const NAME_MIN: usize = 2;
const MESSAGE_MAX: usize = 254;
const ANONYMOUS: &str = "Anonymous";

/// Streamlabs takes donations in `currency`.
pub fn accepts(currency: Currency) -> bool {
    CURRENCIES.binary_search(&currency.code()).is_ok()
}

/// Where donations go that can't be posted in their own currency: the
/// streamer's currency, or USD if Streamlabs doesn't take it.
pub fn fallback_currency(settings: &Settings) -> Currency {
    settings
        .currency
        .filter(|&currency| accepts(currency))
        .unwrap_or_else(|| Currency::from_code("USD").expect("a currency"))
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

/// Decides what credit `u` becomes on Streamlabs: its
/// [`classify`]ing, rendered with Streamlabs' names, message length and
/// currencies. `quote` is the current rate for [`fallback_currency`],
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
            let name = donor_name(
                u.name
                    .as_deref()
                    .map(|name| settings.blocked.mask(name))
                    .as_deref(),
            );
            let with_message = suggest == Suggest::Alert;
            let message = if with_message {
                truncate(&settings.blocked.mask(&u.message), MESSAGE_MAX)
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
        Amount::Fiat(fiat) if accepts(fiat.currency()) => Some(fiat.currency()),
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
            let currency = fallback_currency(settings);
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

/// The viewer's name cut to 25 code points; under 2, or missing, is
/// "Anonymous".
pub fn donor_name(name: Option<&str>) -> String {
    let name = truncate(name.unwrap_or("").trim(), NAME_MAX);
    if name.chars().count() < NAME_MIN {
        ANONYMOUS.to_owned()
    } else {
        name
    }
}

/// A message cut to what Streamlabs takes.
pub fn fit_message(message: &str) -> String {
    truncate(message, MESSAGE_MAX)
}

fn truncate(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use cheerflow_proto::amount::Sats;
    use cheerflow_proto::receipt::ReceiptStatus;

    use super::*;
    use crate::delivery::ALERT_AGE;
    use crate::delivery::tests::{NOW, currency, now, payer, quote, settings, undelivered};

    fn post(decision: Decision) -> Donation {
        match decision {
            Decision::Post(donation) => donation,
            other => panic!("{other:?}"),
        }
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
    fn blocked_words_are_hidden_in_the_name_and_message() {
        let mut u = undelivered(5_000, 5_000, ReceiptStatus::Accepted, true);
        u.name = Some("Darn viewer".to_owned());
        u.message = "hello, darn you".to_owned();
        let settings = Settings {
            blocked: crate::filter::Blocked::new(vec!["darn".to_owned()]),
            ..settings()
        };
        let donation = post(decide(&u, &settings, None, now()));
        assert_eq!(
            (donation.name.as_str(), donation.message.as_str()),
            ("**** viewer", "hello, **** you")
        );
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
        assert_eq!(fallback_currency(&settings), currency("EUR"));
        settings.currency = Some(currency("JPY"));
        assert_eq!(fallback_currency(&settings), currency("USD"));
        settings.currency = None;
        assert_eq!(fallback_currency(&settings), currency("USD"));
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
    fn names_and_messages_fit_streamlabs() {
        assert_eq!(donor_name(None), "Anonymous");
        assert_eq!(donor_name(Some(" x ")), "Anonymous");
        assert_eq!(donor_name(Some("ab")), "ab");
        let long = "ü".repeat(30);
        assert_eq!(donor_name(Some(&long)).chars().count(), 25);
        assert_eq!(truncate(&"m".repeat(300), MESSAGE_MAX).len(), 254);
    }
}
