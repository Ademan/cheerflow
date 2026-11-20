//! The cheer form (`cheerflow-spa.md` §3.3): reading the amount as typed,
//! the endpoint's length limits, and the limit pre-check.

use std::cmp::Ordering;

use cheerflow_proto::amount::{
    Amount, Denomination, FiatAmount, Limit, LimitKind, Rate, Sats, sats_from_fiat,
};
use cheerflow_proto::currency::Currency;
use cheerflow_proto::endpoint::Endpoint;
use cheerflow_proto::method::Method;

/// How close to a limit, in percent, an amount converted at the page's own
/// rate is sent anyway, for the service to decide.
pub const LENIENCY_PERCENT: u64 = 3;

/// About this much, in USD, or its worth at the page's own rate, is a
/// large cheer, which the page asks about again (`cheerflow-spa.md` §3.3).
pub const LARGE_USD: &str = "50.00";

/// Decimal places when ISO 4217 doesn't say.
const DEFAULT_PLACES: u8 = 2;

/// What's wrong with the form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormError {
    NoAmount,
    NotANumber,
    Zero,
    /// More decimal places than the currency has.
    TooPrecise {
        places: u8,
    },
    OutOfRange,
    NameTooLong {
        max: u32,
    },
    MessageTooLong {
        max: u32,
    },
}

impl std::fmt::Display for FormError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FormError::NoAmount => f.write_str("enter an amount"),
            FormError::NotANumber => f.write_str("the amount isn't a number"),
            FormError::Zero => f.write_str("the amount must be more than zero"),
            FormError::TooPrecise { places: 0 } => f.write_str("use whole numbers"),
            FormError::TooPrecise { places } => write!(f, "use at most {places} decimal places"),
            FormError::OutOfRange => f.write_str("the amount is too large"),
            FormError::NameTooLong { max } => write!(f, "the name can be at most {max} characters"),
            FormError::MessageTooLong { max } => {
                write!(f, "the message can be at most {max} characters")
            }
        }
    }
}

impl std::error::Error for FormError {}

/// Decimal places for `currency` in the form: ISO 4217's, or 2.
pub fn places(currency: Currency) -> u8 {
    currency.minor_units().unwrap_or(DEFAULT_PLACES)
}

/// Reads an amount as the viewer typed it, in the protocol's format. BTC
/// is entered in whole sats; fiat takes `.` or `,` as the decimal
/// separator and at most the currency's places (extra zeros are dropped).
/// Spaces, and for sats commas, are allowed between digits.
pub fn read_amount(input: &str, denomination: Denomination) -> Result<Amount, FormError> {
    let input: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    if input.is_empty() {
        return Err(FormError::NoAmount);
    }
    match denomination {
        Denomination::Btc => {
            let digits: String = input.chars().filter(|&c| c != ',').collect();
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(FormError::NotANumber);
            }
            let sats: u64 = digits.parse().map_err(|_| FormError::OutOfRange)?;
            if sats == 0 {
                return Err(FormError::Zero);
            }
            Sats::new(sats)
                .map(Amount::Btc)
                .ok_or(FormError::OutOfRange)
        }
        Denomination::Fiat(currency) => {
            let places = places(currency);
            let (whole, fraction) = match input.find(['.', ',']) {
                Some(at) => (&input[..at], &input[at + 1..]),
                None => (input.as_str(), ""),
            };
            let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
            if !digits(whole) || !digits(fraction) || (whole.is_empty() && fraction.is_empty()) {
                return Err(FormError::NotANumber);
            }
            let fraction = fraction.trim_end_matches('0');
            if fraction.len() > usize::from(places) {
                return Err(FormError::TooPrecise { places });
            }
            let whole = whole.trim_start_matches('0');
            let whole = if whole.is_empty() { "0" } else { whole };
            let value = if places == 0 {
                whole.to_owned()
            } else {
                format!("{whole}.{fraction:0<width$}", width = usize::from(places))
            };
            let amount = FiatAmount::parse(&value, currency).map_err(|_| FormError::OutOfRange)?;
            if amount.value().is_zero() {
                return Err(FormError::Zero);
            }
            Ok(Amount::Fiat(amount))
        }
    }
}

/// The name and message against the endpoint's `max_len`, in code points.
/// The name is trimmed; an empty one is no name.
pub fn check_text(
    endpoint: &Endpoint,
    name: &str,
    message: &str,
) -> Result<(Option<String>, String), FormError> {
    let name = name.trim();
    if let Some(max) = endpoint.max_len_name
        && name.chars().count() > max as usize
    {
        return Err(FormError::NameTooLong { max });
    }
    if let Some(max) = endpoint.max_len_message
        && message.chars().count() > max as usize
    {
        return Err(FormError::MessageTooLong { max });
    }
    Ok((
        (!name.is_empty()).then(|| name.to_owned()),
        message.to_owned(),
    ))
}

/// The currencies whose rates [`precheck`] and [`is_large`] could use for
/// an amount in `denomination`: its own, if fiat, the fiat limits' and USD.
pub fn rates_wanted(endpoint: &Endpoint, denomination: Denomination) -> Vec<Currency> {
    let limits = endpoint
        .limits
        .iter()
        .map(|limit| limit.amount.denomination());
    let mut wanted = Vec::new();
    for denomination in std::iter::once(denomination).chain(limits) {
        if let Denomination::Fiat(currency) = denomination
            && !wanted.contains(&currency)
        {
            wanted.push(currency);
        }
    }
    let usd = usd();
    if !wanted.contains(&usd) {
        wanted.push(usd);
    }
    wanted
}

/// Whether `requested` is above [`LARGE_USD`]: exactly for a USD amount,
/// otherwise at the page's own rates (`rate_for`, per BTC). Without the
/// rates it needs, it isn't.
pub fn is_large(requested: &Amount, rate_for: impl Fn(Currency) -> Option<Rate>) -> bool {
    let large = large_usd();
    let worth = match requested {
        Amount::Fiat(amount) if amount.currency() == large.currency() => {
            return amount.value() > large.value();
        }
        Amount::Fiat(amount) => {
            rate_for(amount.currency()).and_then(|rate| sats_from_fiat(amount, rate))
        }
        Amount::Btc(sats) => Some(*sats),
    };
    let bound = rate_for(large.currency()).and_then(|rate| sats_from_fiat(&large, rate));
    matches!((worth, bound), (Some(worth), Some(bound)) if worth > bound)
}

fn usd() -> Currency {
    Currency::from_code("USD").expect("USD is a currency code")
}

fn large_usd() -> FiatAmount {
    FiatAmount::parse(LARGE_USD, usd()).expect("LARGE_USD is a USD amount")
}

/// What the pre-check says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Precheck {
    /// Send it: within every limit, or too close to tell.
    Send,
    /// Clearly outside this limit for every method the endpoint offers.
    Outside(Limit),
}

/// Checks `requested` against the endpoint's limits before sending.
/// Limits in BTC for a BTC request, and in the request's own currency, are
/// checked exactly; the rest need the page's own rates (`rate_for`, per
/// BTC), and fail only beyond [`LENIENCY_PERCENT`]. Without a rate a limit
/// can't fail. The request is sent if any method could take it.
pub fn precheck(
    endpoint: &Endpoint,
    requested: &Amount,
    rate_for: impl Fn(Currency) -> Option<Rate>,
) -> Precheck {
    // The request's worth in sats, and whether that's exact.
    let worth = match requested {
        Amount::Btc(sats) => Some((*sats, true)),
        Amount::Fiat(amount) => rate_for(amount.currency())
            .and_then(|rate| sats_from_fiat(amount, rate))
            .map(|sats| (sats, false)),
    };
    let mut first_failure = None;
    for &method in &endpoint.methods {
        match method_failure(endpoint, method, requested, worth, &rate_for) {
            None => return Precheck::Send,
            Some(limit) => {
                first_failure.get_or_insert(limit);
            }
        }
    }
    first_failure.map_or(Precheck::Send, Precheck::Outside)
}

/// The first limit `method` clearly fails, if any.
fn method_failure(
    endpoint: &Endpoint,
    method: Method,
    requested: &Amount,
    worth: Option<(Sats, bool)>,
    rate_for: &impl Fn(Currency) -> Option<Rate>,
) -> Option<Limit> {
    if method == Method::Ark
        && let Some((sats, exact)) = worth
    {
        let min_vtxo = endpoint.vtxo_limits().min;
        if fails(sats.get(), min_vtxo.get(), LimitKind::Min, exact) {
            return Some(Limit {
                kind: LimitKind::Min,
                amount: Amount::Btc(min_vtxo),
                method: Some(Method::Ark),
            });
        }
    }
    endpoint
        .limits
        .iter()
        .filter(|limit| limit.applies_to(method))
        .find(|limit| limit_fails(limit, requested, worth, rate_for))
        .cloned()
}

fn limit_fails(
    limit: &Limit,
    requested: &Amount,
    worth: Option<(Sats, bool)>,
    rate_for: &impl Fn(Currency) -> Option<Rate>,
) -> bool {
    match (&limit.amount, requested) {
        (Amount::Fiat(bound), Amount::Fiat(amount)) if bound.currency() == amount.currency() => {
            let ordering = amount.value().cmp(&bound.value());
            match limit.kind {
                LimitKind::Min => ordering == Ordering::Less,
                LimitKind::Max => ordering == Ordering::Greater,
            }
        }
        (Amount::Btc(bound), _) => {
            worth.is_some_and(|(sats, exact)| fails(sats.get(), bound.get(), limit.kind, exact))
        }
        (Amount::Fiat(bound), _) => {
            let bound = rate_for(bound.currency()).and_then(|rate| sats_from_fiat(bound, rate));
            match (worth, bound) {
                (Some((sats, _)), Some(bound)) => fails(sats.get(), bound.get(), limit.kind, false),
                _ => false,
            }
        }
    }
}

/// Whether `value` fails a `kind` limit of `bound`: exactly, or beyond
/// [`LENIENCY_PERCENT`] when either side was converted.
fn fails(value: u64, bound: u64, kind: LimitKind, exact: bool) -> bool {
    let (value, bound) = (u128::from(value), u128::from(bound));
    let leniency = if exact {
        0
    } else {
        u128::from(LENIENCY_PERCENT)
    };
    match kind {
        LimitKind::Min => value * 100 < bound * (100 - leniency),
        LimitKind::Max => value * 100 > bound * (100 + leniency),
    }
}

/// An amount for the viewer: `2,100 sats`, or `5.00 USD`.
pub fn describe_amount(amount: &Amount) -> String {
    match amount {
        Amount::Btc(sats) => {
            let digits = sats.get().to_string();
            let mut grouped = String::new();
            for (i, digit) in digits.chars().enumerate() {
                if i > 0 && (digits.len() - i) % 3 == 0 {
                    grouped.push(',');
                }
                grouped.push(digit);
            }
            format!("{grouped} sats")
        }
        Amount::Fiat(amount) => {
            format!("{} {}", amount.to_value_string(), amount.currency().code())
        }
    }
}

/// A limit for the viewer: `at least 1.00 USD`, `at most 100,000 sats by
/// Lightning`.
pub fn describe_limit(limit: &Limit) -> String {
    let bound = match limit.kind {
        LimitKind::Min => "at least",
        LimitKind::Max => "at most",
    };
    let method = match limit.method {
        Some(Method::Lightning) => " by Lightning",
        Some(Method::Ark) => " by Ark",
        None => "",
    };
    format!("{bound} {}{method}", describe_amount(&limit.amount))
}

#[cfg(test)]
mod tests {
    use cheerflow_proto::kind;

    use super::*;
    use crate::{signed, test_keys};

    fn usd() -> Denomination {
        Denomination::parse("USD").unwrap()
    }

    fn endpoint(tags: &[&[&str]]) -> Endpoint {
        let identity = test_keys(1);
        let service = test_keys(2).public_key().to_hex();
        let p = ["p", service.as_str(), "", "service"];
        let mut all: Vec<&[&str]> = vec![&["d", "main"], &p, &["relay", "wss://relay.example"]];
        all.extend_from_slice(tags);
        let event = signed(&identity, kind::ENDPOINT, 1_000, &all);
        Endpoint::from_event(&event).unwrap()
    }

    #[test]
    fn reads_fiat_as_typed() {
        for (input, value) in [
            ("5", "5.00"),
            ("5.5", "5.50"),
            ("5,5", "5.50"),
            ("005.10", "5.10"),
            (".5", "0.50"),
            ("5.", "5.00"),
            ("5.000", "5.00"),
            (" 1 000 ", "1000.00"),
        ] {
            let amount = read_amount(input, usd()).unwrap();
            assert_eq!(amount.to_value_string(), value, "{input}");
        }
        let jpy = Denomination::parse("JPY").unwrap();
        assert_eq!(read_amount("500", jpy).unwrap().to_value_string(), "500");
        assert_eq!(
            read_amount("500.5", jpy),
            Err(FormError::TooPrecise { places: 0 })
        );
    }

    #[test]
    fn refuses_bad_fiat() {
        for (input, error) in [
            ("", FormError::NoAmount),
            ("abc", FormError::NotANumber),
            ("5.5.5", FormError::NotANumber),
            ("-5", FormError::NotANumber),
            (".", FormError::NotANumber),
            ("0", FormError::Zero),
            ("0.00", FormError::Zero),
            ("5.123", FormError::TooPrecise { places: 2 }),
        ] {
            assert_eq!(read_amount(input, usd()), Err(error), "{input}");
        }
    }

    #[test]
    fn reads_bitcoin_in_sats() {
        let amount = read_amount("2,100", Denomination::Btc).unwrap();
        assert_eq!(amount.to_value_string(), "0.00002100");
        assert_eq!(read_amount("0", Denomination::Btc), Err(FormError::Zero));
        assert_eq!(
            read_amount("1.5", Denomination::Btc),
            Err(FormError::NotANumber)
        );
        assert_eq!(
            read_amount("2100000000000001", Denomination::Btc),
            Err(FormError::OutOfRange)
        );
    }

    #[test]
    fn describes_amounts_and_limits() {
        let sats = |n| Amount::Btc(Sats::new(n).unwrap());
        assert_eq!(describe_amount(&sats(1)), "1 sats");
        assert_eq!(describe_amount(&sats(2_100)), "2,100 sats");
        assert_eq!(describe_amount(&sats(1_000_000)), "1,000,000 sats");
        let usd = read_amount("5", usd()).unwrap();
        assert_eq!(describe_amount(&usd), "5.00 USD");
        let limit = Limit {
            kind: LimitKind::Max,
            amount: sats(100_000),
            method: Some(Method::Lightning),
        };
        assert_eq!(describe_limit(&limit), "at most 100,000 sats by Lightning");
    }

    #[test]
    fn counts_code_points() {
        let e = endpoint(&[
            &["method", "lightning"],
            &["max_len", "name", "3"],
            &["max_len", "message", "4"],
        ]);
        assert_eq!(
            check_text(&e, " Ада ", "ßßßß"),
            Ok((Some("Ада".to_owned()), "ßßßß".to_owned()))
        );
        assert_eq!(check_text(&e, "  ", "").unwrap().0, None);
        assert_eq!(
            check_text(&e, "Adam", ""),
            Err(FormError::NameTooLong { max: 3 })
        );
        assert_eq!(
            check_text(&e, "", "hello"),
            Err(FormError::MessageTooLong { max: 4 })
        );
    }

    #[test]
    fn wants_the_rates_it_could_use() {
        let code = |codes: Vec<Currency>| {
            codes
                .iter()
                .map(|c| c.code().to_owned())
                .collect::<Vec<_>>()
        };
        let e = endpoint(&[
            &["method", "lightning"],
            &["min", "1.00", "EUR"],
            &["max", "0.00100000", "BTC"],
        ]);
        assert_eq!(code(rates_wanted(&e, Denomination::Btc)), ["EUR", "USD"]);
        let gbp = Denomination::parse("GBP").unwrap();
        assert_eq!(code(rates_wanted(&e, gbp)), ["GBP", "EUR", "USD"]);
        let e = endpoint(&[&["method", "lightning"]]);
        assert_eq!(code(rates_wanted(&e, usd())), ["USD"]);
    }

    #[test]
    fn asks_again_above_fifty_dollars() {
        let sats = |n| Amount::Btc(Sats::new(n).unwrap());
        let usd_amount = |v| read_amount(v, usd()).unwrap();
        let no_rate = |_| None;
        // USD exactly, rate or not.
        assert!(!is_large(&usd_amount("50"), no_rate));
        assert!(is_large(&usd_amount("50.01"), no_rate));
        // Sats at 1 USD = 1,000 sats: 50 USD is 50,000 sats.
        assert!(!is_large(&sats(50_000), usd_rate));
        assert!(is_large(&sats(50_001), usd_rate));
        // Without a rate, it can't tell, so doesn't ask.
        assert!(!is_large(&sats(10_000_000), no_rate));
        // Another currency needs its rate and USD's.
        let eur =
            Amount::Fiat(FiatAmount::parse("60.00", Currency::from_code("EUR").unwrap()).unwrap());
        assert!(!is_large(&eur, |c: Currency| (c.code() == "USD")
            .then(|| Rate::parse("100000").unwrap())));
        assert!(is_large(&eur, |_| Some(Rate::parse("100000").unwrap())));
    }

    fn usd_rate(_: Currency) -> Option<Rate> {
        // 1 USD = 1,000 sats.
        Some(Rate::parse("100000").unwrap())
    }

    #[test]
    fn checks_its_own_currency_and_bitcoin_exactly() {
        let e = endpoint(&[
            &["method", "lightning"],
            &["min", "1.00", "USD"],
            &["max", "0.00010000", "BTC"],
        ]);
        let usd_amount = |v| read_amount(v, usd()).unwrap();
        let no_rate = |_| None;
        assert_eq!(precheck(&e, &usd_amount("1"), no_rate), Precheck::Send);
        assert!(matches!(
            precheck(&e, &usd_amount("0.99"), no_rate),
            Precheck::Outside(Limit {
                kind: LimitKind::Min,
                ..
            })
        ));
        let sats = |n| Amount::Btc(Sats::new(n).unwrap());
        assert_eq!(precheck(&e, &sats(10_000), no_rate), Precheck::Send);
        assert!(matches!(
            precheck(&e, &sats(10_001), no_rate),
            Precheck::Outside(Limit {
                kind: LimitKind::Max,
                ..
            })
        ));
        // A USD request against the BTC max needs a rate, with leniency:
        // 10.30 USD is 10,300 sats, within 3% of 10,000.
        assert_eq!(precheck(&e, &usd_amount("10.30"), no_rate), Precheck::Send);
        assert_eq!(precheck(&e, &usd_amount("10.30"), usd_rate), Precheck::Send);
        assert!(matches!(
            precheck(&e, &usd_amount("10.31"), usd_rate),
            Precheck::Outside(_)
        ));
    }

    #[test]
    fn sends_if_any_method_could_take_it() {
        let e = endpoint(&[
            &["method", "lightning"],
            &["method", "ark"],
            &["min_vtxo", "0.00001000", "BTC"],
            &["min", "0.00000100", "BTC"],
        ]);
        let sats = |n| Amount::Btc(Sats::new(n).unwrap());
        // Too small for Ark, fine for Lightning.
        assert_eq!(precheck(&e, &sats(500), |_| None), Precheck::Send);
        assert!(matches!(
            precheck(&e, &sats(99), |_| None),
            Precheck::Outside(Limit { method: None, .. })
        ));
        let ark_only = endpoint(&[&["method", "ark"], &["min_vtxo", "0.00001000", "BTC"]]);
        assert_eq!(
            precheck(&ark_only, &sats(500), |_| None),
            Precheck::Outside(Limit {
                kind: LimitKind::Min,
                amount: sats(1000),
                method: Some(Method::Ark),
            })
        );
    }
}
