//! Amounts, rates, the sats-from-fiat formula and limits.
//!
//! Every value has exactly one spelling: an integer part with no leading
//! zeros, then `.` and exactly as many digits as the denomination has decimal
//! places (8 for `BTC`, the ISO 4217 minor units for fiat). All arithmetic is
//! exact integer arithmetic.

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

const BTC_DECIMALS: u8 = 8;
const RATE_DECIMALS: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// Not a canonical value for the denomination, or not a known spelling of
    /// a denomination at all.
    Malformed,
    /// Three upper-case letters, but not an ISO 4217 code with minor units.
    /// A service replies `unsupported_currency` to a request in one.
    UnknownCurrency,
    /// Well formed, but too large: more than 21 million BTC, or too many
    /// digits to hold.
    OutOfRange,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ParseError::Malformed => "malformed amount",
            ParseError::UnknownCurrency => "unknown currency",
            ParseError::OutOfRange => "amount out of range",
        })
    }
}

impl std::error::Error for ParseError {}

/// A whole number of satoshis, at most [`MAX_SATS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sats(u64);

impl Sats {
    pub const ZERO: Sats = Sats(0);

    pub fn new(sats: u64) -> Option<Sats> {
        (sats <= MAX_SATS).then_some(Sats(sats))
    }

    pub fn get(self) -> u64 {
        self.0
    }

    /// `None` if `amount` is more than [`MAX_SATS`].
    pub fn from_amount(amount: bitcoin::Amount) -> Option<Sats> {
        Sats::new(amount.to_sat())
    }

    /// Parses a `BTC` value, e.g. `"0.00021000"`.
    pub fn parse_btc(value: &str) -> Result<Sats, ParseError> {
        let sats = parse_fixed(value, BTC_DECIMALS, BTC_DECIMALS)
            .ok_or(ParseError::Malformed)?
            .ok_or(ParseError::OutOfRange)?;
        u64::try_from(sats)
            .ok()
            .and_then(Sats::new)
            .ok_or(ParseError::OutOfRange)
    }

    /// Formats as a `BTC` value, e.g. `"0.00021000"`.
    pub fn to_btc_string(self) -> String {
        format_fixed(self.0.into(), BTC_DECIMALS)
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

/// An amount in a fiat currency, held in its minor units.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FiatAmount {
    currency: Currency,
    minor: u128,
}

impl FiatAmount {
    pub fn new(currency: Currency, minor: u128) -> FiatAmount {
        FiatAmount { currency, minor }
    }

    /// Parses a value in `currency`, e.g. `"5.00"` in `USD`.
    pub fn parse(value: &str, currency: Currency) -> Result<FiatAmount, ParseError> {
        let decimals = currency.minor_units();
        let minor = parse_fixed(value, decimals, decimals)
            .ok_or(ParseError::Malformed)?
            .ok_or(ParseError::OutOfRange)?;
        Ok(FiatAmount { currency, minor })
    }

    pub fn currency(&self) -> Currency {
        self.currency
    }

    /// The amount in the currency's minor units, e.g. 500 for 5.00 USD.
    pub fn minor(&self) -> u128 {
        self.minor
    }

    pub fn to_value_string(&self) -> String {
        format_fixed(self.minor, self.currency.minor_units())
    }

    /// The amount × 10¹⁶: the formula's `N`, the amount in units of 10⁻¹⁶,
    /// so it can be compared with a sats amount times a [`Rate`]. `None` on
    /// overflow.
    fn scaled(&self) -> Option<u128> {
        let shift = 16 - u32::from(self.currency.minor_units());
        self.minor.checked_mul(10u128.pow(shift))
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
        if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_uppercase()) {
            return Err(ParseError::Malformed);
        }
        Currency::from_code(code)
            .map(Denomination::Fiat)
            .ok_or(ParseError::UnknownCurrency)
    }

    pub fn code(self) -> &'static str {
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
    /// Parses a value and denomination. The denomination is checked first,
    /// so a request in an unknown currency gives
    /// [`ParseError::UnknownCurrency`] whatever its value.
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
            Amount::Fiat(amount) => amount.minor == 0,
        }
    }
}

/// The price of 1 BTC in some currency, as in a `quote` tag: a positive
/// decimal with 0 to 8 decimal places. Held as the formula's `R`, the rate
/// × 10⁸.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Rate(u128);

impl Rate {
    /// From `R`, the rate × 10⁸. `None` if zero.
    pub fn from_scaled(scaled: u128) -> Option<Rate> {
        (scaled > 0).then_some(Rate(scaled))
    }

    /// The rate × 10⁸.
    pub fn scaled(self) -> u128 {
        self.0
    }

    pub fn parse(value: &str) -> Result<Rate, ParseError> {
        let scaled = parse_fixed(value, 0, RATE_DECIMALS)
            .ok_or(ParseError::Malformed)?
            .ok_or(ParseError::OutOfRange)?;
        Rate::from_scaled(scaled).ok_or(ParseError::Malformed)
    }

    /// Formats with as few decimal places as represent the rate exactly,
    /// e.g. `"105000"` or `"65432.1"`.
    pub fn to_value_string(self) -> String {
        let mut decimals = RATE_DECIMALS;
        let mut scaled = self.0;
        while decimals > 0 && scaled.is_multiple_of(10) {
            scaled /= 10;
            decimals -= 1;
        }
        format_fixed(scaled, decimals)
    }
}

/// Why [`sats_from_fiat`] has no amount to invoice. A service replies
/// `amount_out_of_range` to either.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SatsError {
    /// The amount rounds to 0 sats.
    Zero,
    /// The amount is worth more than 21 million BTC.
    TooLarge,
}

/// The NIP's "Sats from fiat": `sats = ⌊(2N + R) / (2R)⌋`, where
/// `N = f × 10^(16 − x)`, i.e. the fiat amount divided by the rate, in sats,
/// rounded half up.
pub fn sats_from_fiat(amount: &FiatAmount, rate: Rate) -> Result<Sats, SatsError> {
    let n = amount.scaled().ok_or(SatsError::TooLarge)?;
    let r = rate.0;
    // The same, without overflow: ⌊N / R⌋, plus one if the remainder is at
    // least half of R.
    let remainder = n % r;
    let sats = n / r + u128::from(remainder >= r - remainder);
    match u64::try_from(sats).ok().and_then(Sats::new) {
        Some(Sats(0)) => Err(SatsError::Zero),
        Some(sats) => Ok(sats),
        None => Err(SatsError::TooLarge),
    }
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
    /// fiat limit in a currency other than the request's; there, `None`
    /// (no rate for that currency) gives `None`.
    pub fn check(&self, requested: &Amount, sats: Sats, rate: Option<Rate>) -> Option<bool> {
        let ordering = match (&self.amount, requested) {
            (Amount::Btc(limit), _) => sats.cmp(limit),
            (Amount::Fiat(limit), Amount::Fiat(requested))
                if limit.currency == requested.currency =>
            {
                requested.minor.cmp(&limit.minor)
            }
            // sats × rate against limit × 10⁸, both × 10⁸: sats × R against N.
            (Amount::Fiat(limit), _) => {
                let rate = rate?;
                let limit = limit.scaled_wide();
                mul_wide(u128::from(sats.0), rate.0).cmp(&limit)
            }
        };
        Some(match self.kind {
            LimitKind::Min => ordering != Ordering::Less,
            LimitKind::Max => ordering != Ordering::Greater,
        })
    }
}

impl FiatAmount {
    /// [`FiatAmount::scaled`] without overflow, as a 256-bit (high, low) pair.
    fn scaled_wide(&self) -> (u128, u128) {
        let shift = 16 - u32::from(self.currency.minor_units());
        mul_wide(self.minor, 10u128.pow(shift))
    }
}

/// The full 256-bit product of two `u128`s, as (high, low) halves, which
/// compare in the right order as a tuple.
fn mul_wide(a: u128, b: u128) -> (u128, u128) {
    const MASK: u128 = u64::MAX as u128;
    let (a_hi, a_lo) = (a >> 64, a & MASK);
    let (b_hi, b_lo) = (b >> 64, b & MASK);
    let lo_lo = a_lo * b_lo;
    let hi_lo = a_hi * b_lo;
    let lo_hi = a_lo * b_hi;
    let hi_hi = a_hi * b_hi;
    // The middle column, plus the carry out of the low half.
    let middle = (lo_lo >> 64) + (hi_lo & MASK) + (lo_hi & MASK);
    let low = (middle << 64) | (lo_lo & MASK);
    let high = hi_hi + (hi_lo >> 64) + (lo_hi >> 64) + (middle >> 64);
    (high, low)
}

/// Parses a non-negative decimal with between `min_decimals` and
/// `max_decimals` decimal places, scaled by 10^`max_decimals`. `None` if it
/// isn't canonical; `Some(None)` if it is but doesn't fit in a `u128`.
fn parse_fixed(value: &str, min_decimals: u8, max_decimals: u8) -> Option<Option<u128>> {
    let (integer, fraction) = match value.split_once('.') {
        Some((integer, fraction)) => (integer, Some(fraction)),
        None => (value, None),
    };
    let decimals = fraction.map_or(0, str::len);
    let digits_ok = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let canonical = digits_ok(integer)
        && (integer == "0" || !integer.starts_with('0'))
        && fraction.is_none_or(digits_ok)
        && (usize::from(min_decimals)..=usize::from(max_decimals)).contains(&decimals);
    if !canonical {
        return None;
    }
    let padding = usize::from(max_decimals) - decimals;
    let all_digits = integer.bytes().chain(fraction.unwrap_or("").bytes());
    let value = all_digits
        .chain(std::iter::repeat_n(b'0', padding))
        .try_fold(0u128, |acc, digit| {
            acc.checked_mul(10)?.checked_add(u128::from(digit - b'0'))
        });
    Some(value)
}

/// Formats `scaled` / 10^`decimals` with exactly `decimals` decimal places.
fn format_fixed(scaled: u128, decimals: u8) -> String {
    if decimals == 0 {
        return scaled.to_string();
    }
    let unit = 10u128.pow(u32::from(decimals));
    format!(
        "{}.{:0width$}",
        scaled / unit,
        scaled % unit,
        width = usize::from(decimals)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::{
        Just, Strategy, any, prop_assert, prop_assert_eq, prop_oneof, proptest,
    };

    fn usd() -> Currency {
        Currency::from_code("USD").unwrap()
    }

    fn fiat(value: &str, code: &str) -> FiatAmount {
        FiatAmount::parse(value, Currency::from_code(code).unwrap()).unwrap()
    }

    fn rate(value: &str) -> Rate {
        Rate::parse(value).unwrap()
    }

    #[test]
    fn canonical_values() {
        assert_eq!(
            Amount::parse("5.00", "USD"),
            Ok(Amount::Fiat(FiatAmount::new(usd(), 500)))
        );
        assert_eq!(
            Amount::parse("0.00", "USD"),
            Ok(Amount::Fiat(FiatAmount::new(usd(), 0)))
        );
        assert_eq!(fiat("500", "JPY").minor(), 500);
        assert_eq!(fiat("1.234", "KWD").minor(), 1234);
        assert_eq!(fiat("0.0001", "CLF").minor(), 1);
        assert_eq!(
            Amount::parse("0.00021000", "BTC"),
            Ok(Amount::Btc(Sats(21_000)))
        );
        assert_eq!(Sats::parse_btc("21000000.00000000"), Ok(Sats(MAX_SATS)));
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
    fn non_canonical_values() {
        for value in [
            ".50", "5.", "05.00", "5,00", "5.0", "5.000", "+5.00", "-5.00", "5e0", "1,000.00",
            " 5.00", "5.00 ", "", ".", "00.00", "5..00", "５.00",
        ] {
            assert_eq!(
                Amount::parse(value, "USD"),
                Err(ParseError::Malformed),
                "{value:?}"
            );
        }
        for value in ["500.0", "5.00", "0500"] {
            assert_eq!(
                Amount::parse(value, "JPY"),
                Err(ParseError::Malformed),
                "{value:?}"
            );
        }
        for value in ["0.0002100", "0.000210000", "1", "1.0"] {
            assert_eq!(
                Amount::parse(value, "BTC"),
                Err(ParseError::Malformed),
                "{value:?}"
            );
        }
    }

    #[test]
    fn out_of_range_values() {
        assert_eq!(
            Sats::parse_btc("21000000.00000001"),
            Err(ParseError::OutOfRange)
        );
        assert_eq!(
            Sats::parse_btc("99999999999999999999999999999999999999999.00000000"),
            Err(ParseError::OutOfRange)
        );
        let huge = format!("{}.00", "9".repeat(40));
        assert_eq!(Amount::parse(&huge, "USD"), Err(ParseError::OutOfRange));
    }

    #[test]
    fn denominations() {
        assert_eq!(Denomination::parse("BTC"), Ok(Denomination::Btc));
        assert_eq!(
            Denomination::parse("EUR").map(Denomination::code),
            Ok("EUR")
        );
        for code in ["XBT", "ABC", "XAU", "XTS"] {
            assert_eq!(
                Denomination::parse(code),
                Err(ParseError::UnknownCurrency),
                "{code}"
            );
        }
        for code in ["usd", "btc", "US", "USDT", "", "US1", "sats"] {
            assert_eq!(
                Denomination::parse(code),
                Err(ParseError::Malformed),
                "{code}"
            );
        }
        // The denomination is checked before the value.
        assert_eq!(
            Amount::parse("garbage", "ABC"),
            Err(ParseError::UnknownCurrency)
        );
        assert_eq!(Amount::parse("garbage", "usd"), Err(ParseError::Malformed));
    }

    #[test]
    fn rates() {
        assert_eq!(rate("105000").scaled(), 10_500_000_000_000);
        assert_eq!(rate("65432.1").scaled(), 6_543_210_000_000);
        assert_eq!(rate("65432.10").scaled(), 6_543_210_000_000);
        assert_eq!(rate("0.00000001").scaled(), 1);
        assert_eq!(rate("65432.10").to_value_string(), "65432.1");
        assert_eq!(rate("105000.00000000").to_value_string(), "105000");
        assert_eq!(rate("0.5").to_value_string(), "0.5");
        for value in [
            "0",
            "0.0",
            "0.00000000",
            "1.000000001",
            "01",
            "1.",
            ".5",
            "-1",
            "1e5",
            "",
        ] {
            assert!(Rate::parse(value).is_err(), "{value:?}");
        }
    }

    #[test]
    fn sats_from_fiat_examples() {
        // The NIP's invoice example: 5.00 USD at 105000 USD/BTC.
        assert_eq!(
            sats_from_fiat(&fiat("5.00", "USD"), rate("105000")),
            Ok(Sats(4762))
        );
        assert_eq!(
            sats_from_fiat(&fiat("500", "JPY"), rate("15000000")),
            Ok(Sats(3333))
        );
        assert_eq!(
            sats_from_fiat(&fiat("1.000", "KWD"), rate("30000")),
            Ok(Sats(3333))
        );
        // 1 USD at 1 USD/BTC is exactly 1 BTC.
        assert_eq!(
            sats_from_fiat(&fiat("1.00", "USD"), rate("1")),
            Ok(Sats(SATS_PER_BTC))
        );
        // Exactly half a sat rounds up; just under half rounds down.
        assert_eq!(
            sats_from_fiat(&fiat("0.01", "USD"), rate("2000000")),
            Ok(Sats(1))
        );
        assert_eq!(
            sats_from_fiat(&fiat("0.01", "USD"), rate("2000000.00000001")),
            Err(SatsError::Zero)
        );
        assert_eq!(
            sats_from_fiat(&fiat("0.00", "USD"), rate("1")),
            Err(SatsError::Zero)
        );
        // 21 million BTC is allowed; a sat more is not.
        assert_eq!(
            sats_from_fiat(&fiat("21000000.00", "USD"), rate("1")),
            Ok(Sats(MAX_SATS))
        );
        assert_eq!(
            sats_from_fiat(&fiat("2100000000.00", "USD"), rate("99.99999999")),
            Err(SatsError::TooLarge)
        );
        let huge = FiatAmount::new(usd(), u128::MAX);
        assert_eq!(sats_from_fiat(&huge, rate("1")), Err(SatsError::TooLarge));
        let tiny = FiatAmount::new(usd(), 1);
        assert_eq!(sats_from_fiat(&tiny, Rate(u128::MAX)), Err(SatsError::Zero));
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
        let max_btc = limit(LimitKind::Max, "0.01000000", "BTC");
        let min_eur = limit(LimitKind::Min, "1.00", "EUR");
        let five_usd = Amount::Fiat(fiat("5.00", "USD"));
        let sats = Sats(4762);

        assert_eq!(min_usd.check(&five_usd, sats, None), Some(true));
        assert_eq!(max_btc.check(&five_usd, sats, None), Some(true));
        assert_eq!(max_btc.check(&five_usd, Sats(1_000_001), None), Some(false));
        assert_eq!(max_btc.check(&five_usd, Sats(1_000_000), None), Some(true));
        // Another currency needs the service's rate for it.
        assert_eq!(min_eur.check(&five_usd, sats, None), None);
        // 4762 sats at 21000 EUR/BTC is 1.00002 EUR.
        assert_eq!(
            min_eur.check(&five_usd, sats, Some(rate("21000"))),
            Some(true)
        );
        // At 20999.5 it is 0.99999619 EUR.
        assert_eq!(
            min_eur.check(&five_usd, sats, Some(rate("20999.5"))),
            Some(false)
        );
        // A BTC request against a fiat limit: exactly 1.00 USD passes min.
        let btc = Amount::Btc(Sats(1000));
        assert_eq!(
            min_usd.check(&btc, Sats(1000), Some(rate("100000"))),
            Some(true)
        );
        assert_eq!(
            min_usd.check(&btc, Sats(999), Some(rate("100000"))),
            Some(false)
        );
        let max_usd = limit(LimitKind::Max, "1.00", "USD");
        assert_eq!(
            max_usd.check(&btc, Sats(1000), Some(rate("100000"))),
            Some(true)
        );
        assert_eq!(
            max_usd.check(&btc, Sats(1001), Some(rate("100000"))),
            Some(false)
        );
        // The request's own currency compares the fiat amounts, not sats.
        let one_usd = Amount::Fiat(fiat("1.00", "USD"));
        assert_eq!(
            min_usd.check(&one_usd, Sats(1), Some(rate("1"))),
            Some(true)
        );
        assert_eq!(
            min_usd.check(&Amount::Fiat(fiat("0.99", "USD")), Sats(MAX_SATS), None),
            Some(false)
        );
    }

    #[test]
    fn limit_methods() {
        let mut max = limit(LimitKind::Max, "0.01000000", "BTC");
        assert!(max.applies_to(Method::Lightning) && max.applies_to(Method::Ark));
        max.method = Some(Method::Lightning);
        assert!(max.applies_to(Method::Lightning) && !max.applies_to(Method::Ark));
    }

    #[test]
    fn mul_wide_edges() {
        assert_eq!(mul_wide(0, u128::MAX), (0, 0));
        assert_eq!(mul_wide(u128::MAX, 1), (0, u128::MAX));
        assert_eq!(mul_wide(1 << 64, 1 << 64), (1, 0));
        // (2¹²⁸ − 1)² = 2²⁵⁶ − 2¹²⁹ + 1.
        assert_eq!(mul_wide(u128::MAX, u128::MAX), (u128::MAX - 1, 1));
    }

    fn currency() -> impl Strategy<Value = Currency> {
        prop_oneof![
            Just("USD"),
            Just("EUR"),
            Just("JPY"),
            Just("KWD"),
            Just("CLF"),
            Just("GBP")
        ]
        .prop_map(|code| Currency::from_code(code).unwrap())
    }

    proptest! {
        #[test]
        fn btc_round_trips(sats in 0..=MAX_SATS) {
            let string = Sats(sats).to_btc_string();
            prop_assert_eq!(Sats::parse_btc(&string), Ok(Sats(sats)));
        }

        #[test]
        fn fiat_round_trips(currency in currency(), minor in any::<u128>()) {
            let amount = FiatAmount::new(currency, minor);
            prop_assert_eq!(FiatAmount::parse(&amount.to_value_string(), currency), Ok(amount));
        }

        #[test]
        fn rate_round_trips(scaled in 1..=u128::MAX) {
            let rate = Rate(scaled);
            prop_assert_eq!(Rate::parse(&rate.to_value_string()), Ok(rate));
        }

        // Every value has one spelling: whatever parses formats back to itself.
        #[test]
        fn spelling_is_unique(value in "[0-9.]{1,12}", code in prop_oneof![Just("BTC"), Just("USD"), Just("JPY"), Just("KWD")]) {
            if let Ok(amount) = Amount::parse(&value, code) {
                prop_assert_eq!(amount.to_value_string(), value);
            }
        }

        // Against the NIP's formula as written, wherever it fits in a u128.
        #[test]
        fn sats_matches_formula(currency in currency(), minor in 0..10u128.pow(20), scaled in 1..10u128.pow(20)) {
            let amount = FiatAmount::new(currency, minor);
            let n = amount.scaled().unwrap();
            let expected = (2 * n + scaled) / (2 * scaled);
            let result = sats_from_fiat(&amount, Rate(scaled));
            match u64::try_from(expected).ok().and_then(Sats::new) {
                Some(Sats(0)) => prop_assert_eq!(result, Err(SatsError::Zero)),
                Some(sats) => prop_assert_eq!(result, Ok(sats)),
                None => prop_assert_eq!(result, Err(SatsError::TooLarge)),
            }
        }

        #[test]
        fn sats_is_monotonic(currency in currency(), a in 0..10u128.pow(18), b in 0..10u128.pow(18), scaled in 1..10u128.pow(16)) {
            let (low, high) = (a.min(b), a.max(b));
            let sats = |minor| match sats_from_fiat(&FiatAmount::new(currency, minor), Rate(scaled)) {
                Ok(sats) => sats.get(),
                Err(SatsError::Zero) => 0,
                Err(SatsError::TooLarge) => u64::MAX,
            };
            prop_assert!(sats(low) <= sats(high));
        }

        #[test]
        fn mul_wide_matches_u128(a in any::<u64>(), b in any::<u64>()) {
            prop_assert_eq!(mul_wide(a.into(), b.into()), (0, u128::from(a) * u128::from(b)));
        }

        #[test]
        fn mul_wide_is_exact(a in any::<u128>(), b in any::<u128>()) {
            // The low half is the product modulo 2¹²⁸, and the high half is
            // zero exactly when the product fits.
            let (high, low) = mul_wide(a, b);
            prop_assert_eq!(low, a.wrapping_mul(b));
            prop_assert_eq!(high == 0, a.checked_mul(b).is_some());
        }

        // A fiat limit in another currency agrees with the direct formula
        // `sats × rate ≥ m × 10⁸` wherever that fits in a u128.
        #[test]
        fn fiat_limit_matches_formula(sats in 0..=MAX_SATS, scaled in 1..10u128.pow(14), minor in 0..10u128.pow(12), min in any::<bool>()) {
            let eur = Currency::from_code("EUR").unwrap();
            let kind = if min { LimitKind::Min } else { LimitKind::Max };
            let limit = Limit { kind, amount: Amount::Fiat(FiatAmount::new(eur, minor)), method: None };
            let left = u128::from(sats) * scaled;
            let right = minor * 10u128.pow(14);
            let expected = if min { left >= right } else { left <= right };
            let requested = Amount::Btc(Sats(sats));
            prop_assert_eq!(limit.check(&requested, Sats(sats), Some(Rate(scaled))), Some(expected));
        }
    }
}
