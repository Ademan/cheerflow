//! Amounts, rates, the sats-from-fiat formula and limits.
//!
//! A value is a plain decimal: an integer part with no leading zeros, then
//! optionally `.` and one or more digits. Trailing zeros after the `.` don't
//! change it, and values are compared numerically. All arithmetic fits in
//! 64-bit integers.

use std::cmp::Ordering;
use std::fmt;

use crate::currency::Currency;
use crate::method::Method;

/// Satoshis per bitcoin.
pub const SATS_PER_BTC: u64 = 100_000_000;
/// The largest amount of bitcoin there can be: 21 million BTC, in sats.
/// The same as rust-bitcoin's `Amount::MAX_MONEY`, written out because
/// `Amount::to_sat` isn't a `const fn` in bitcoin 0.32.
pub const MAX_SATS: u64 = 21_000_000 * SATS_PER_BTC;

/// The largest mantissa a value may have: 2^63 − 1.
const MAX_MANTISSA: u64 = i64::MAX as u64;
/// The most decimals a value may have, after removing trailing zeros.
const MAX_DECIMALS: u8 = 18;
/// The most decimals a rate may have, after removing trailing zeros.
const MAX_RATE_DECIMALS: u8 = 10;
/// The longest a value may be, in characters.
const MAX_LENGTH: usize = 64;
const BTC_DECIMALS: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// Not a value, not a whole number of sats for `BTC`, not a
    /// denomination, or a rate of zero.
    Malformed,
    /// A well-formed value that is out of range: its mantissa or decimals are
    /// too large, or it is more than 21 million BTC. A service replies
    /// `amount_out_of_range` to a request for one.
    OutOfRange,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ParseError::Malformed => "malformed amount",
            ParseError::OutOfRange => "amount out of range",
        })
    }
}

impl std::error::Error for ParseError {}

/// A value, `mantissa × 10^(−decimals)`, with trailing zeros removed from
/// the fractional part, so each value has one representation: `"5"`,
/// `"5.0"` and `"5.00"` are all `5 × 10^0`. The mantissa is at most
/// 2^63 − 1 and the decimals at most 18.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Decimal {
    mantissa: u64,
    decimals: u8,
}

impl Decimal {
    pub const ZERO: Decimal = Decimal {
        mantissa: 0,
        decimals: 0,
    };

    /// `mantissa × 10^(−decimals)`, normalized. `None` if out of range.
    pub fn new(mut mantissa: u64, mut decimals: u8) -> Option<Decimal> {
        while decimals > 0 && mantissa.is_multiple_of(10) {
            mantissa /= 10;
            decimals -= 1;
        }
        (mantissa <= MAX_MANTISSA && decimals <= MAX_DECIMALS)
            .then_some(Decimal { mantissa, decimals })
    }

    pub fn parse(value: &str) -> Result<Decimal, ParseError> {
        if value.len() > MAX_LENGTH {
            return Err(ParseError::Malformed);
        }
        let (integer, fraction) = match value.split_once('.') {
            Some((integer, fraction)) => (integer, Some(fraction)),
            None => (value, None),
        };
        let digits_ok = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let well_formed = digits_ok(integer)
            && (integer == "0" || !integer.starts_with('0'))
            && fraction.is_none_or(digits_ok);
        if !well_formed {
            return Err(ParseError::Malformed);
        }
        let fraction = fraction.unwrap_or("").trim_end_matches('0');
        let decimals = u8::try_from(fraction.len())
            .ok()
            .filter(|&d| d <= MAX_DECIMALS)
            .ok_or(ParseError::OutOfRange)?;
        let mantissa = integer
            .bytes()
            .chain(fraction.bytes())
            .try_fold(0u64, |acc, digit| {
                acc.checked_mul(10)?.checked_add(u64::from(digit - b'0'))
            })
            .filter(|&m| m <= MAX_MANTISSA)
            .ok_or(ParseError::OutOfRange)?;
        Ok(Decimal { mantissa, decimals })
    }

    pub fn mantissa(self) -> u64 {
        self.mantissa
    }

    pub fn decimals(self) -> u8 {
        self.decimals
    }

    pub fn is_zero(self) -> bool {
        self.mantissa == 0
    }

    /// The integer part and the fractional part × 10^18, which order values
    /// correctly as a pair and both fit in a `u64`.
    fn parts(self) -> (u64, u64) {
        let unit = 10u64.pow(self.decimals.into());
        let scale = 10u64.pow((MAX_DECIMALS - self.decimals).into());
        (self.mantissa / unit, self.mantissa % unit * scale)
    }
}

impl Ord for Decimal {
    fn cmp(&self, other: &Decimal) -> Ordering {
        self.parts().cmp(&other.parts())
    }
}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Decimal) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The shortest spelling: no trailing zeros after the `.`, and no `.` for a
/// whole number.
impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (integer, _) = self.parts();
        if self.decimals == 0 {
            return write!(f, "{integer}");
        }
        let unit = 10u64.pow(self.decimals.into());
        let fraction = self.mantissa % unit;
        let width = usize::from(self.decimals);
        write!(f, "{integer}.{fraction:0width$}")
    }
}

/// A whole number of satoshis, at most [`MAX_SATS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sats(u64);

impl Sats {
    pub const ZERO: Sats = Sats(0);

    pub const fn new(sats: u64) -> Option<Sats> {
        if sats <= MAX_SATS {
            Some(Sats(sats))
        } else {
            None
        }
    }

    pub fn get(self) -> u64 {
        self.0
    }

    /// `None` if `amount` is more than [`MAX_SATS`].
    pub fn from_amount(amount: bitcoin::Amount) -> Option<Sats> {
        Sats::new(amount.to_sat())
    }

    /// Parses a `BTC` value, e.g. `"0.00021"` or `"0.00021000"`. It must be
    /// a whole number of sats.
    pub fn parse_btc(value: &str) -> Result<Sats, ParseError> {
        let value = Decimal::parse(value)?;
        if value.decimals > BTC_DECIMALS {
            return Err(ParseError::Malformed);
        }
        value
            .mantissa
            .checked_mul(10u64.pow((BTC_DECIMALS - value.decimals).into()))
            .and_then(Sats::new)
            .ok_or(ParseError::OutOfRange)
    }

    /// Formats as a `BTC` value with 8 decimals, e.g. `"0.00021000"`.
    pub fn to_btc_string(self) -> String {
        format!("{}.{:08}", self.0 / SATS_PER_BTC, self.0 % SATS_PER_BTC)
    }

    pub fn checked_add(self, other: Sats) -> Option<Sats> {
        self.0.checked_add(other.0).and_then(Sats::new)
    }
}

impl From<Sats> for bitcoin::Amount {
    fn from(sats: Sats) -> bitcoin::Amount {
        bitcoin::Amount::from_sat(sats.0)
    }
}

/// An amount in a fiat currency. It may have more decimals than the
/// currency's minor units.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FiatAmount {
    currency: Currency,
    value: Decimal,
}

impl FiatAmount {
    pub fn new(currency: Currency, value: Decimal) -> FiatAmount {
        FiatAmount { currency, value }
    }

    /// Parses a value in `currency`, e.g. `"5.00"` in `USD`.
    pub fn parse(value: &str, currency: Currency) -> Result<FiatAmount, ParseError> {
        Ok(FiatAmount::new(currency, Decimal::parse(value)?))
    }

    pub fn currency(&self) -> Currency {
        self.currency
    }

    pub fn value(&self) -> Decimal {
        self.value
    }

    /// Formats with at least the currency's minor units, where known, e.g.
    /// `"5.00"` in `USD`, and more decimals only if the value has them.
    pub fn to_value_string(&self) -> String {
        let decimals = self.currency.minor_units().unwrap_or(0);
        if self.value.decimals >= decimals {
            return self.value.to_string();
        }
        let (integer, fraction) = self.value.parts();
        let fraction = fraction / 10u64.pow((MAX_DECIMALS - decimals).into());
        let width = usize::from(decimals);
        format!("{integer}.{fraction:0width$}")
    }
}

/// `BTC` or a fiat currency.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Denomination {
    Btc,
    Fiat(Currency),
}

impl Denomination {
    pub fn parse(code: &str) -> Result<Denomination, ParseError> {
        if code == "BTC" {
            return Ok(Denomination::Btc);
        }
        Currency::from_code(code)
            .map(Denomination::Fiat)
            .ok_or(ParseError::Malformed)
    }

    pub fn code(&self) -> &str {
        match self {
            Denomination::Btc => "BTC",
            Denomination::Fiat(currency) => currency.code(),
        }
    }
}

/// An amount in some denomination: the value and denomination of an amount
/// tag, e.g. `["amount", "5.00", "USD"]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Amount {
    Btc(Sats),
    Fiat(FiatAmount),
}

impl Amount {
    /// Parses a value and denomination. The denomination is checked first.
    pub fn parse(value: &str, denomination: &str) -> Result<Amount, ParseError> {
        match Denomination::parse(denomination)? {
            Denomination::Btc => Sats::parse_btc(value).map(Amount::Btc),
            Denomination::Fiat(currency) => FiatAmount::parse(value, currency).map(Amount::Fiat),
        }
    }

    pub fn denomination(&self) -> Denomination {
        match self {
            Amount::Btc(_) => Denomination::Btc,
            Amount::Fiat(amount) => Denomination::Fiat(amount.currency),
        }
    }

    pub fn to_value_string(&self) -> String {
        match self {
            Amount::Btc(sats) => sats.to_btc_string(),
            Amount::Fiat(amount) => amount.to_value_string(),
        }
    }

    pub fn is_zero(&self) -> bool {
        match self {
            Amount::Btc(sats) => sats.get() == 0,
            Amount::Fiat(amount) => amount.value.is_zero(),
        }
    }
}

/// The price of 1 BTC in some currency, as in a `quote` tag: a value that
/// isn't zero and has at most 10 decimals.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Rate(Decimal);

impl Rate {
    /// `None` if `value` is zero or has more than 10 decimals.
    pub fn new(value: Decimal) -> Option<Rate> {
        (!value.is_zero() && value.decimals <= MAX_RATE_DECIMALS).then_some(Rate(value))
    }

    pub fn parse(value: &str) -> Result<Rate, ParseError> {
        let value = Decimal::parse(value)?;
        if value.is_zero() {
            return Err(ParseError::Malformed);
        }
        Rate::new(value).ok_or(ParseError::OutOfRange)
    }

    pub fn value(self) -> Decimal {
        self.0
    }

    /// Formats with as few decimals as represent the rate exactly, e.g.
    /// `"105000"` or `"65432.1"`.
    pub fn to_value_string(self) -> String {
        self.0.to_string()
    }
}

/// The NIP's "Sats from fiat": with the amount `a × 10^(−p)` and the rate
/// `r × 10^(−q)`, `N = a × 10^(8 + q)` and `D = r × 10^p`, and the result
/// is `N / D` rounded half up. `None` if `N` or `D` is more than 2^63 − 1,
/// or the result is more than 21 million BTC: the amount is out of range.
///
/// The result can be 0 sats, which a service can't invoice; it replies
/// `amount_out_of_range`.
pub fn sats_from_fiat(amount: &FiatAmount, rate: Rate) -> Option<Sats> {
    let (a, p) = (amount.value.mantissa, amount.value.decimals);
    let (r, q) = (rate.0.mantissa, rate.0.decimals);
    // 10^(8 + q) ≤ 10^18 and 10^p ≤ 10^18 both fit in a u64.
    let n = a
        .checked_mul(10u64.pow(u32::from(BTC_DECIMALS + q)))
        .filter(|&n| n <= MAX_MANTISSA)?;
    let d = r
        .checked_mul(10u64.pow(p.into()))
        .filter(|&d| d <= MAX_MANTISSA)?;
    // Plus one if the remainder is at least half of D, without computing
    // 2 × remainder.
    let remainder = n % d;
    Sats::new(n / d + u64::from(remainder >= d - remainder))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LimitKind {
    Min,
    Max,
}

/// A `min` or `max` tag of an endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Limit {
    pub kind: LimitKind,
    pub amount: Amount,
    /// The method the limit applies to; `None` for every method.
    pub method: Option<Method>,
}

impl Limit {
    pub fn applies_to(&self, method: Method) -> bool {
        self.method.is_none_or(|m| m == method)
    }

    /// Whether a request for `requested`, worth `sats`, passes this limit,
    /// following steps 2–4 of the NIP's "Limits".
    ///
    /// `rate` is the rate for the limit's currency. It is used only for a
    /// fiat limit in a currency other than the request's, which is converted
    /// to sats at that rate; the limit fails if that is out of range. `None`
    /// (no rate for that currency) gives `None`: the service fails the
    /// limit, but a client can only guess.
    pub fn check(&self, requested: &Amount, sats: Sats, rate: Option<Rate>) -> Option<bool> {
        let ordering = match (&self.amount, requested) {
            (Amount::Btc(limit), _) => sats.cmp(limit),
            (Amount::Fiat(limit), Amount::Fiat(requested))
                if limit.currency == requested.currency =>
            {
                requested.value.cmp(&limit.value)
            }
            (Amount::Fiat(limit), _) => match sats_from_fiat(limit, rate?) {
                Some(limit) => sats.cmp(&limit),
                None => return Some(false),
            },
        };
        Some(match self.kind {
            LimitKind::Min => ordering != Ordering::Less,
            LimitKind::Max => ordering != Ordering::Greater,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use proptest::prelude::{Strategy, any, prop_assert, prop_assert_eq, proptest};

    /// A fiat amount, e.g. `fiat("5.00", "USD")`.
    pub(crate) fn fiat(value: &str, code: &str) -> FiatAmount {
        FiatAmount::parse(value, Currency::from_code(code).unwrap()).unwrap()
    }

    fn decimal(value: &str) -> Decimal {
        Decimal::parse(value).unwrap()
    }

    fn rate(value: &str) -> Rate {
        Rate::parse(value).unwrap()
    }

    #[test]
    fn values() {
        for (value, mantissa, decimals) in [
            ("5.00", 5, 0),
            ("5", 5, 0),
            ("5.10", 51, 1),
            ("0", 0, 0),
            ("0.0", 0, 0),
            ("100", 100, 0),
            ("0.05", 5, 2),
            ("0.000000000000000001", 1, 18),
            ("9223372036854775807", MAX_MANTISSA, 0),
            ("922337203685477580.7", MAX_MANTISSA, 1),
        ] {
            let parsed = decimal(value);
            assert_eq!(
                (parsed.mantissa(), parsed.decimals()),
                (mantissa, decimals),
                "{value}"
            );
        }
        assert_eq!(decimal("5"), decimal("5.00"));
        assert_eq!(decimal("5.10").to_string(), "5.1");
        assert_eq!(decimal("100.0").to_string(), "100");
        assert_eq!(decimal("0.05").to_string(), "0.05");
        assert_eq!(Decimal::new(500, 2), Some(decimal("5")));
        assert_eq!(Decimal::new(1, 19), None);
        // 64 characters is the most a value may have.
        let longest = format!("1.{}", "0".repeat(62));
        assert_eq!(Decimal::parse(&longest), Ok(decimal("1")));
        assert_eq!(
            Decimal::parse(&format!("{longest}0")),
            Err(ParseError::Malformed)
        );
    }

    #[test]
    fn malformed_values() {
        for value in [
            "", ".", ".5", "5.", "05", "00", "00.5", "+5", "-5", "5e0", "5E0", "5,00", "1,000.00",
            " 5", "5 ", "1_000", "0x10", "٥", "５", "5..0", "Infinity", "NaN",
        ] {
            assert_eq!(
                Decimal::parse(value),
                Err(ParseError::Malformed),
                "{value:?}"
            );
        }
    }

    #[test]
    fn out_of_range_values() {
        for value in [
            "9223372036854775808",
            "92233720368547758.080",
            "0.0000000000000000001",
            "99999999999999999999999999999999999999999",
        ] {
            assert_eq!(
                Decimal::parse(value),
                Err(ParseError::OutOfRange),
                "{value}"
            );
        }
    }

    #[test]
    fn btc_values() {
        for value in ["0.00021000", "0.00021", "0.000210000"] {
            assert_eq!(Sats::parse_btc(value), Ok(Sats(21_000)), "{value}");
        }
        assert_eq!(Sats::parse_btc("1"), Ok(Sats(SATS_PER_BTC)));
        assert_eq!(Sats::parse_btc("21000000"), Ok(Sats(MAX_SATS)));
        assert_eq!(Sats(21_000).to_btc_string(), "0.00021000");
        for value in ["0.000000001", "0.0000000010", "0.123456789"] {
            assert_eq!(
                Sats::parse_btc(value),
                Err(ParseError::Malformed),
                "{value}"
            );
        }
        for value in ["21000000.00000001", "92233720368.54775808"] {
            assert_eq!(
                Sats::parse_btc(value),
                Err(ParseError::OutOfRange),
                "{value}"
            );
        }
    }

    #[test]
    fn bitcoin_amounts() {
        assert_eq!(MAX_SATS, bitcoin::Amount::MAX_MONEY.to_sat());
        let max = Sats::from_amount(bitcoin::Amount::MAX_MONEY);
        assert_eq!(max, Some(Sats(MAX_SATS)));
        assert_eq!(
            max.map(bitcoin::Amount::from),
            Some(bitcoin::Amount::MAX_MONEY)
        );
        assert_eq!(
            Sats::from_amount(bitcoin::Amount::from_sat(MAX_SATS + 1)),
            None
        );
    }

    #[test]
    fn denominations() {
        assert_eq!(Denomination::parse("BTC"), Ok(Denomination::Btc));
        for code in ["EUR", "XAU", "ABC"] {
            assert_eq!(Denomination::parse(code).unwrap().code(), code);
        }
        for code in ["usd", "btc", "US", "USDT", "", "US1", "sats"] {
            assert_eq!(
                Denomination::parse(code),
                Err(ParseError::Malformed),
                "{code}"
            );
        }
        // The denomination is checked before the value.
        assert_eq!(Amount::parse("garbage", "usd"), Err(ParseError::Malformed));
        assert_eq!(
            Amount::parse("5.00", "ABC"),
            Ok(Amount::Fiat(fiat("5", "ABC")))
        );
        // Written with at least the minor units, where known.
        assert_eq!(fiat("5", "USD").to_value_string(), "5.00");
        assert_eq!(fiat("5.1", "USD").to_value_string(), "5.10");
        assert_eq!(fiat("500.0", "JPY").to_value_string(), "500");
        assert_eq!(fiat("5.1", "ABC").to_value_string(), "5.1");
        // More decimals than the currency's minor units are fine.
        assert_eq!(fiat("0.001", "USD").to_value_string(), "0.001");
    }

    #[test]
    fn rates() {
        assert_eq!(rate("105000.00"), rate("105000"));
        assert_eq!(rate("65432.10").to_value_string(), "65432.1");
        assert_eq!(rate("0.5").to_value_string(), "0.5");
        assert_eq!(rate("1.0000000001").value().decimals(), 10);
        for value in ["0", "0.0", "01", "1.", ".5", "-1", "1e5", ""] {
            assert_eq!(Rate::parse(value), Err(ParseError::Malformed), "{value:?}");
        }
        assert_eq!(Rate::parse("1.00000000001"), Err(ParseError::OutOfRange));
    }

    #[test]
    fn sats_from_fiat_examples() {
        let sats =
            |amount: &str, rate_value: &str| sats_from_fiat(&fiat(amount, "USD"), rate(rate_value));
        // The NIP's invoice example: 5.00 USD at 105000 USD/BTC.
        assert_eq!(sats("5.00", "105000"), Some(Sats(4762)));
        assert_eq!(sats("5", "105000.00000000"), Some(Sats(4762)));
        assert_eq!(sats("1", "1"), Some(Sats(SATS_PER_BTC)));
        // Exactly half a sat rounds up; just under half rounds down.
        assert_eq!(sats("0.01", "2000000"), Some(Sats(1)));
        assert_eq!(sats("0.01", "2000000.00000001"), Some(Sats(0)));
        assert_eq!(sats("0.03", "2000000"), Some(Sats(2)));
        assert_eq!(sats("1", "80000000"), Some(Sats(1)));
        assert_eq!(sats("0.001", "100000"), Some(Sats(1)));
        assert_eq!(sats("0", "105000"), Some(Sats(0)));
        // N = a × 10^(8 + q) must fit: 9 × 10^18 does, 10^19 doesn't.
        assert_eq!(sats("9", "105000.1234567891"), Some(Sats(8571)));
        assert_eq!(sats("10", "105000.1234567891"), None);
        // D = r × 10^p must fit.
        assert_eq!(sats("0.0000000000001", "105000"), Some(Sats(0)));
        assert_eq!(sats("0.00000000000001", "105000"), None);
        // 21 million BTC is allowed; more is not.
        assert_eq!(sats("21000000", "1"), Some(Sats(MAX_SATS)));
        assert_eq!(sats("21000000.01", "1"), None);
        assert_eq!(sats("92233720368", "1"), None);
    }

    fn limit(kind: LimitKind, value: &str, denomination: &str) -> Limit {
        let amount = Amount::parse(value, denomination).unwrap();
        Limit {
            kind,
            amount,
            method: None,
        }
    }

    #[test]
    fn limits() {
        let min_usd = limit(LimitKind::Min, "1.00", "USD");
        let max_btc = limit(LimitKind::Max, "0.01", "BTC");
        let min_eur = limit(LimitKind::Min, "4.50", "EUR");
        let five_usd = Amount::Fiat(fiat("5.00", "USD"));
        let sats = Sats(4762);

        assert_eq!(min_usd.check(&five_usd, sats, None), Some(true));
        assert_eq!(max_btc.check(&five_usd, sats, None), Some(true));
        assert_eq!(max_btc.check(&five_usd, Sats(1_000_001), None), Some(false));
        assert_eq!(max_btc.check(&five_usd, Sats(1_000_000), None), Some(true));
        // Another currency needs the service's rate for it.
        assert_eq!(min_eur.check(&five_usd, sats, None), None);
        // 4.50 EUR at 90000 EUR/BTC is 5000 sats.
        assert_eq!(
            min_eur.check(&five_usd, sats, Some(rate("90000"))),
            Some(false)
        );
        assert_eq!(
            min_eur.check(&five_usd, Sats(5000), Some(rate("90000"))),
            Some(true)
        );
        // The limit is converted to sats and rounded: 4.2858 EUR is exactly
        // 4762 sats, and 4.2853 EUR rounds to 4761.
        let max_eur = |value| limit(LimitKind::Max, value, "EUR");
        assert_eq!(
            max_eur("4.2858").check(&five_usd, sats, Some(rate("90000"))),
            Some(true)
        );
        assert_eq!(
            max_eur("4.2853").check(&five_usd, sats, Some(rate("90000"))),
            Some(false)
        );
        // A limit whose conversion is out of range fails, max or min.
        let huge_rate = Some(rate("2700000000.5"));
        assert_eq!(
            limit(LimitKind::Max, "100000000000", "VND").check(&five_usd, sats, huge_rate),
            Some(false)
        );
        assert_eq!(
            limit(LimitKind::Min, "100000000000", "VND").check(&five_usd, sats, huge_rate),
            Some(false)
        );
        // The request's own currency compares the fiat values, not sats.
        let one_usd = Amount::Fiat(fiat("1", "USD"));
        assert_eq!(min_usd.check(&one_usd, Sats(1), None), Some(true));
        let almost = Amount::Fiat(fiat("0.999", "USD"));
        assert_eq!(min_usd.check(&almost, Sats(MAX_SATS), None), Some(false));
    }

    #[test]
    fn limit_methods() {
        let mut max = limit(LimitKind::Max, "0.01", "BTC");
        assert!(max.applies_to(Method::Lightning) && max.applies_to(Method::Ark));
        max.method = Some(Method::Lightning);
        assert!(max.applies_to(Method::Lightning) && !max.applies_to(Method::Ark));
    }

    fn any_decimal() -> impl Strategy<Value = Decimal> {
        (0..=MAX_MANTISSA, 0..=MAX_DECIMALS)
            .prop_filter_map("in range", |(m, d)| Decimal::new(m, d))
    }

    /// `value × 10^18`, exactly.
    fn wide(value: Decimal) -> u128 {
        u128::from(value.mantissa) * 10u128.pow(u32::from(MAX_DECIMALS - value.decimals))
    }

    proptest! {
        #[test]
        fn decimal_round_trips(value in any_decimal(), zeros in 0..4usize) {
            let mut string = value.to_string();
            prop_assert_eq!(Decimal::parse(&string), Ok(value));
            // Trailing zeros don't change it.
            if zeros > 0 {
                if !string.contains('.') {
                    string.push('.');
                }
                string.push_str(&"0".repeat(zeros));
                prop_assert_eq!(Decimal::parse(&string), Ok(value));
            }
        }

        #[test]
        fn fiat_round_trips(value in any_decimal(), code in "USD|JPY|KWD|ABC") {
            let amount = FiatAmount::new(Currency::from_code(&code).unwrap(), value);
            prop_assert_eq!(FiatAmount::parse(&amount.to_value_string(), amount.currency), Ok(amount));
        }

        #[test]
        fn decimal_order_is_numeric(a in any_decimal(), b in any_decimal()) {
            prop_assert_eq!(a.cmp(&b), wide(a).cmp(&wide(b)));
        }

        #[test]
        fn btc_round_trips(sats in 0..=MAX_SATS) {
            let string = Sats(sats).to_btc_string();
            prop_assert_eq!(Sats::parse_btc(&string), Ok(Sats(sats)));
        }

        // Against the formula computed in u128, rounded half up as
        // ⌊(2N + D) / 2D⌋.
        #[test]
        fn sats_matches_formula(amount in any_decimal(), rate in any_decimal()) {
            let Some(rate) = Rate::new(rate) else { return Ok(()) };
            let (a, p) = (u128::from(amount.mantissa), amount.decimals);
            let (r, q) = (u128::from(rate.0.mantissa), rate.0.decimals);
            let n = a * 10u128.pow(u32::from(8 + q));
            let d = r * 10u128.pow(p.into());
            let fits = n <= u128::from(MAX_MANTISSA) && d <= u128::from(MAX_MANTISSA);
            let expected = fits
                .then(|| (2 * n + d) / (2 * d))
                .and_then(|sats| u64::try_from(sats).ok())
                .and_then(Sats::new);
            let usd = Currency::from_code("USD").unwrap();
            prop_assert_eq!(sats_from_fiat(&FiatAmount::new(usd, amount), rate), expected);
        }

        #[test]
        fn sats_is_monotonic(a in 0..10u64.pow(12), b in 0..10u64.pow(12), p in 0..=4u8, rate in 1..10u64.pow(12), q in 0..=4u8) {
            let usd = Currency::from_code("USD").unwrap();
            let rate = Rate::new(Decimal::new(rate, q).unwrap()).unwrap();
            let sats = |m| {
                let amount = FiatAmount::new(usd, Decimal::new(m, p).unwrap());
                sats_from_fiat(&amount, rate)
            };
            // Only where both are in range: whether `D` fits depends on the
            // amount's decimals, so a smaller amount can be out of range.
            if let (Some(low), Some(high)) = (sats(a.min(b)), sats(a.max(b))) {
                prop_assert!(low <= high);
            }
        }

        // A fiat limit in another currency is converted to sats at the rate,
        // then compared.
        #[test]
        fn fiat_limit_converts(sats in 0..=MAX_SATS, value in any_decimal(), rate in any_decimal(), min in any::<bool>()) {
            let Some(rate) = Rate::new(rate) else { return Ok(()) };
            let eur = Currency::from_code("EUR").unwrap();
            let kind = if min { LimitKind::Min } else { LimitKind::Max };
            let limit = Limit { kind, amount: Amount::Fiat(FiatAmount::new(eur, value)), method: None };
            let expected = match sats_from_fiat(&FiatAmount::new(eur, value), rate) {
                None => false,
                Some(limit) if min => Sats(sats) >= limit,
                Some(limit) => Sats(sats) <= limit,
            };
            let requested = Amount::Btc(Sats(sats));
            prop_assert_eq!(limit.check(&requested, Sats(sats), Some(rate)), Some(expected));
        }
    }
}
