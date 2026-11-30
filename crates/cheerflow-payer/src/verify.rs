//! Checking an invoice before showing it (`cheerflow-spa.md` §3.7). The
//! required checks (sealed by the endpoint's service key, for this request)
//! are done on receipt ([`crate::send`]); these are the policy checks,
//! which warn rather than discard, except for a fiat invoice without a
//! quote, which doesn't conform.

use cheerflow_proto::amount::{Amount, Rate, sats_from_fiat};
use cheerflow_proto::currency::Currency;
use cheerflow_proto::endpoint::Endpoint;
use cheerflow_proto::method::Method;
use cheerflow_proto::reply::{ArkDestination, Bolt11, Invoice, Problem, Quote};
use nostr::types::Timestamp;

/// How far, in percent, a quote may be from the page's own rate before it
/// warns.
pub const RATE_DEVIATION_PERCENT: u64 = 2;

/// How many sats a fiat invoice may be off the NIP's formula, for rounding
/// at either end.
pub const SATS_TOLERANCE: u64 = 1;

/// Something to tell the viewer about an invoice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Warning {
    /// Strong: the Lightning invoice isn't for the invoiced amount. It is
    /// hidden.
    Bolt11Amount,
    /// Strong: a BTC request invoiced for another amount.
    NotRequestedAmount,
    /// Strong: the sats don't follow from the quote.
    SatsMismatch,
    /// A test invoice, or destinations on different networks.
    Network,
    /// The invoice is valid for under 5 minutes.
    ShortValidity,
    /// A quote more than [`RATE_DEVIATION_PERCENT`] from the page's own
    /// rate.
    Rate { quote: Quote, own: Rate },
}

impl Warning {
    /// A strong warning: the invoice may take more than the viewer meant.
    pub fn is_strong(&self) -> bool {
        matches!(
            self,
            Warning::Bolt11Amount | Warning::NotRequestedAmount | Warning::SatsMismatch
        )
    }

    pub fn text(&self) -> String {
        match self {
            Warning::Bolt11Amount => {
                "The Lightning invoice isn't for the amount shown, so it is hidden.".to_owned()
            }
            Warning::NotRequestedAmount => {
                "This invoice isn't for the amount you asked for. Check it before paying."
                    .to_owned()
            }
            Warning::SatsMismatch => {
                "The sats don't match the streamer's own exchange rate. Check the amount before \
                 paying."
                    .to_owned()
            }
            Warning::Network => "This invoice isn't for real bitcoin (a test network), or its \
                                 payment options are for different networks."
                .to_owned(),
            Warning::ShortValidity => "This invoice expires in under 5 minutes.".to_owned(),
            Warning::Rate { quote, own } => format!(
                "The streamer's rate, {} {}, is more than {RATE_DEVIATION_PERCENT}% from this \
                 page's, {} {}. Sources: {}",
                quote.rate.to_value_string(),
                quote.currency.code(),
                own.to_value_string(),
                quote.currency.code(),
                quote.sources,
            ),
        }
    }
}

/// An invoice that can be shown, with what to show of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checked {
    pub invoice: Invoice,
    /// The reply's `created_at`.
    pub created_at: Timestamp,
    /// The Lightning invoice, unless hidden.
    pub lightning: Option<Bolt11>,
    /// The Ark addresses, unless hidden.
    pub ark: Vec<ArkDestination>,
    pub warnings: Vec<Warning>,
}

/// Why an invoice can't be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unusable {
    /// A fiat request's invoice has no quote in its currency.
    MissingQuote,
    /// Nothing is left to pay with once hidden destinations are removed.
    NoDestination,
}

impl std::fmt::Display for Unusable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Unusable::MissingQuote => {
                "The streamer's invoice gave no exchange rate for your currency, so it can't be \
                 checked. Try again."
            }
            Unusable::NoDestination => {
                "The streamer's invoice has no way to pay that this page can check. Try again."
            }
        })
    }
}

impl std::error::Error for Unusable {}

/// Checks `invoice`, created at `created_at` for a request for `requested`
/// to `endpoint`. `expected` is the network the page is built for.
/// `own_rate` gives the page's own rate per currency, where it has one.
pub fn check(
    invoice: Invoice,
    created_at: Timestamp,
    requested: &Amount,
    endpoint: &Endpoint,
    expected: bitcoin::Network,
    own_rate: impl Fn(Currency) -> Option<Rate>,
) -> Result<Checked, Unusable> {
    let mut warnings = Vec::new();
    let mut network = false;
    let mut hide_lightning = !endpoint.methods.contains(&Method::Lightning);
    for problem in invoice.problems(created_at, requested, expected) {
        match problem {
            Problem::MissingQuote => return Err(Unusable::MissingQuote),
            Problem::Bolt11Amount => {
                hide_lightning = true;
                warnings.push(Warning::Bolt11Amount);
            }
            Problem::NotRequestedAmount => warnings.push(Warning::NotRequestedAmount),
            Problem::SatsMismatch => {
                if !within_tolerance(&invoice, requested) {
                    warnings.push(Warning::SatsMismatch);
                }
            }
            Problem::NetworkMismatch | Problem::UnexpectedNetwork => network = true,
            Problem::ShortValidity => warnings.push(Warning::ShortValidity),
        }
    }
    if network {
        warnings.push(Warning::Network);
    }
    for quote in &invoice.quotes {
        if let Some(own) = own_rate(quote.currency)
            && deviates(quote.rate, own)
        {
            warnings.push(Warning::Rate {
                quote: quote.clone(),
                own,
            });
        }
    }
    let lightning = invoice.bolt11.clone().filter(|_| !hide_lightning);
    let ark = if endpoint.methods.contains(&Method::Ark) {
        invoice.ark.clone()
    } else {
        Vec::new()
    };
    if lightning.is_none() && ark.is_empty() {
        return Err(Unusable::NoDestination);
    }
    Ok(Checked {
        invoice,
        created_at,
        lightning,
        ark,
        warnings,
    })
}

/// Whether a fiat invoice's sats are within [`SATS_TOLERANCE`] of the
/// formula at its own quote.
fn within_tolerance(invoice: &Invoice, requested: &Amount) -> bool {
    let Amount::Fiat(fiat) = requested else {
        return false;
    };
    invoice
        .quote(fiat.currency())
        .and_then(|quote| sats_from_fiat(fiat, quote.rate))
        .is_some_and(|sats| sats.get().abs_diff(invoice.amount.get()) <= SATS_TOLERANCE)
}

/// Whether `quoted` is more than [`RATE_DEVIATION_PERCENT`] from `own`.
fn deviates(quoted: Rate, own: Rate) -> bool {
    let (q, o) = (quoted.value(), own.value());
    // Both as integers over the same power of ten. Mantissas fit in 63
    // bits and decimals are at most 18, so each is under 10^37.
    let decimals = q.decimals().max(o.decimals());
    let scale = |mantissa: u64, d: u8| u128::from(mantissa) * 10u128.pow(u32::from(decimals - d));
    let (mut q, mut o) = (
        scale(q.mantissa(), q.decimals()),
        scale(o.mantissa(), o.decimals()),
    );
    // Below 10^36, times 100 stays under 2^128; above, the last digits
    // don't matter.
    while q.max(o) >= 10u128.pow(36) {
        (q, o) = (q / 10, o / 10);
    }
    // |q − o| / o > p / 100.
    q.abs_diff(o) * 100 > o * u128::from(RATE_DEVIATION_PERCENT)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use bitcoin::hashes::{Hash, sha256};
    use bitcoin::secp256k1::{Secp256k1, SecretKey};
    use cheerflow_proto::amount::{Denomination, Sats};
    use cheerflow_proto::kind;
    use lightning_invoice::{Currency as LnNetwork, InvoiceBuilder, PaymentSecret};

    use super::*;
    use crate::form::read_amount;
    use crate::{signed, test_keys};

    pub(crate) const CREATED: u64 = 1_761_068_700;

    fn bolt11(network: LnNetwork, sats: u64) -> Bolt11 {
        bolt11_expiring(network, sats, None)
    }

    /// A Lightning invoice created at [`CREATED`], expiring `expiry` seconds
    /// later (BOLT 11's default, an hour, if `None`).
    pub(crate) fn bolt11_expiring(network: LnNetwork, sats: u64, expiry: Option<u64>) -> Bolt11 {
        let secp = Secp256k1::new();
        let node_key = SecretKey::from_slice(&[0x11; 32]).unwrap();
        let builder = InvoiceBuilder::new(network)
            .description("cheer".to_owned())
            .payment_hash(sha256::Hash::hash(&[1; 32]))
            .payment_secret(PaymentSecret([2; 32]))
            .duration_since_epoch(Duration::from_secs(CREATED))
            .min_final_cltv_expiry_delta(144)
            .amount_milli_satoshis(sats * 1000);
        let builder = match expiry {
            Some(expiry) => builder.expiry_time(Duration::from_secs(expiry)),
            None => builder,
        };
        let text = builder
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &node_key))
            .unwrap()
            .to_string();
        Bolt11::parse(&text).unwrap()
    }

    fn usd() -> Currency {
        Currency::from_code("USD").unwrap()
    }

    fn quote(rate: &str) -> Quote {
        Quote {
            rate: Rate::parse(rate).unwrap(),
            currency: usd(),
            timestamp: Timestamp::from_secs(CREATED),
            sources: "fixed".to_owned(),
        }
    }

    /// 2,100 sats on mainnet, with a $1 = 1,000 sats quote.
    fn invoice() -> Invoice {
        Invoice {
            amount: Sats::new(2_100).unwrap(),
            bolt11: Some(bolt11(LnNetwork::Bitcoin, 2_100)),
            ark: vec![ArkDestination {
                address: "ark1example".to_owned(),
                label: None,
            }],
            quotes: vec![quote("100000")],
            expiration: Timestamp::from_secs(CREATED + 600),
        }
    }

    fn endpoint(methods: &[&str]) -> Endpoint {
        let method_tags: Vec<[&str; 2]> = methods.iter().map(|m| ["method", *m]).collect();
        let tags: Vec<&[&str]> = method_tags.iter().map(|t| t.as_slice()).collect();
        endpoint_with(&tags)
    }

    /// An endpoint with `extra` tags besides its address, service key and
    /// relay.
    pub(crate) fn endpoint_with(extra: &[&[&str]]) -> Endpoint {
        let service = test_keys(2).public_key().to_hex();
        let p = ["p", service.as_str(), "", "service"];
        let mut tags: Vec<&[&str]> = vec![&["d", ""], &p, &["relay", "wss://relay.example"]];
        tags.extend_from_slice(extra);
        cheerflow_proto::endpoint::Endpoint::from_event(&signed(
            &test_keys(1),
            kind::ENDPOINT,
            CREATED,
            &tags,
        ))
        .unwrap()
    }

    fn usd_amount(value: &str) -> Amount {
        read_amount(value, Denomination::Fiat(usd())).unwrap()
    }

    /// The good invoice, checked for a $2.10 request.
    pub(crate) fn checked() -> Checked {
        run(invoice(), &usd_amount("2.10"), &["lightning", "ark"]).unwrap()
    }

    fn run(invoice: Invoice, requested: &Amount, methods: &[&str]) -> Result<Checked, Unusable> {
        check(
            invoice,
            Timestamp::from_secs(CREATED),
            requested,
            &endpoint(methods),
            bitcoin::Network::Bitcoin,
            |_| None,
        )
    }

    #[test]
    fn a_good_invoice_has_no_warnings() {
        let checked = run(invoice(), &usd_amount("2.10"), &["lightning", "ark"]).unwrap();
        assert_eq!(checked.warnings, []);
        assert!(checked.lightning.is_some());
        assert_eq!(checked.ark.len(), 1);
    }

    #[test]
    fn hides_what_the_endpoint_doesnt_offer() {
        let checked = run(invoice(), &usd_amount("2.10"), &["ark"]).unwrap();
        assert!(checked.lightning.is_none());
        assert_eq!(checked.ark.len(), 1);
        let mut no_ark = invoice();
        no_ark.ark.clear();
        assert_eq!(
            run(no_ark, &usd_amount("2.10"), &["ark"]),
            Err(Unusable::NoDestination)
        );
    }

    #[test]
    fn a_wrong_bolt11_amount_is_hidden() {
        let mut wrong = invoice();
        wrong.bolt11 = Some(bolt11(LnNetwork::Bitcoin, 2_101));
        let checked = run(wrong, &usd_amount("2.10"), &["lightning", "ark"]).unwrap();
        assert_eq!(checked.warnings, [Warning::Bolt11Amount]);
        assert!(checked.warnings[0].is_strong());
        assert!(checked.lightning.is_none());
    }

    #[test]
    fn tolerates_a_sat_of_rounding() {
        let mut off_by_one = invoice();
        off_by_one.amount = Sats::new(2_101).unwrap();
        off_by_one.bolt11 = Some(bolt11(LnNetwork::Bitcoin, 2_101));
        let checked = run(off_by_one.clone(), &usd_amount("2.10"), &["lightning"]).unwrap();
        assert_eq!(checked.warnings, []);
        off_by_one.amount = Sats::new(2_102).unwrap();
        off_by_one.bolt11 = Some(bolt11(LnNetwork::Bitcoin, 2_102));
        let checked = run(off_by_one, &usd_amount("2.10"), &["lightning"]).unwrap();
        assert_eq!(checked.warnings, [Warning::SatsMismatch]);
    }

    #[test]
    fn a_btc_request_must_get_its_amount() {
        let requested = Amount::Btc(Sats::new(2_000).unwrap());
        let checked = run(invoice(), &requested, &["lightning"]).unwrap();
        assert_eq!(checked.warnings, [Warning::NotRequestedAmount]);
    }

    #[test]
    fn a_fiat_invoice_without_its_quote_is_unusable() {
        let mut no_quote = invoice();
        no_quote.quotes.clear();
        assert_eq!(
            run(no_quote, &usd_amount("2.10"), &["lightning"]),
            Err(Unusable::MissingQuote)
        );
    }

    #[test]
    fn warns_about_test_networks_and_short_validity() {
        let mut test = invoice();
        test.bolt11 = Some(bolt11(LnNetwork::Signet, 2_100));
        test.ark[0].address = "tark1example".to_owned();
        test.expiration = Timestamp::from_secs(CREATED + 120);
        let checked = run(test.clone(), &usd_amount("2.10"), &["lightning", "ark"]).unwrap();
        assert_eq!(checked.warnings, [Warning::ShortValidity, Warning::Network]);
        // Built for signet: no network warning.
        let checked = check(
            test,
            Timestamp::from_secs(CREATED),
            &usd_amount("2.10"),
            &endpoint(&["lightning", "ark"]),
            bitcoin::Network::Signet,
            |_| None,
        )
        .unwrap();
        assert_eq!(checked.warnings, [Warning::ShortValidity]);
    }

    #[test]
    fn compares_quotes_with_the_pages_rate() {
        let rate = |value: &str| Rate::parse(value).unwrap();
        assert!(!deviates(rate("100000"), rate("102000")));
        assert!(deviates(rate("100000"), rate("102100")));
        assert!(!deviates(rate("102000"), rate("100000")));
        assert!(deviates(rate("102001"), rate("100000")));
        assert!(!deviates(rate("100000.5"), rate("100000")));
        assert!(deviates(rate("300000"), rate("100000")));
        let checked = check(
            invoice(),
            Timestamp::from_secs(CREATED),
            &usd_amount("2.10"),
            &endpoint(&["lightning"]),
            bitcoin::Network::Bitcoin,
            |_| Some(rate("90000")),
        )
        .unwrap();
        assert!(matches!(&checked.warnings[..], [Warning::Rate { .. }]));
    }
}
