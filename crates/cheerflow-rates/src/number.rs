//! Turning a price as a source spells it into a [`Rate`] with at most 8
//! decimals, without going through floating point.

use cheerflow_proto::amount::{Decimal, Rate};

/// Decimals every rate is rounded to (`cheerflow-wallet.md` §3.11).
pub const RATE_DECIMALS: u32 = 8;

/// A rate in units of 10^−8, the form aggregation works in.
pub type Units = u128;

/// The largest mantissa a [`Decimal`] takes: 2^63 − 1.
const MAX_MANTISSA: Units = i64::MAX as Units;

/// Parses a non-negative decimal such as `"75586.22"`, `"9214619.870210286641388323"`
/// or `"1.1682226141E8"`, rounded half up to 8 decimals. `None` if it is
/// malformed, zero after rounding, or too large for a [`Decimal`].
pub fn parse_units(text: &str) -> Option<Units> {
    let (significand, exponent) = match text.split_once(['e', 'E']) {
        Some((significand, exponent)) => (significand, exponent.parse::<i32>().ok()?),
        None => (text, 0),
    };
    let (integer, fraction) = significand.split_once('.').unwrap_or((significand, ""));
    let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if integer.is_empty() || !all_digits(integer) || !all_digits(fraction) {
        return None;
    }
    // The value is digits × 10^(exponent − fraction.len()). Bound the work:
    // nothing a source sends has hundreds of digits.
    let digits: Vec<u8> = integer
        .bytes()
        .chain(fraction.bytes())
        .map(|b| b - b'0')
        .skip_while(|&d| d == 0)
        .collect();
    if digits.len() > 60 {
        return None;
    }
    let fraction_len = i32::try_from(fraction.len()).ok()?;
    // Shift so the value is digits × 10^shift units of 10^−8.
    let shift = exponent
        .checked_sub(fraction_len)?
        .checked_add(RATE_DECIMALS as i32)?;
    let units = if shift >= 0 {
        let mut units: Units = 0;
        for &d in &digits {
            units = units.checked_mul(10)?.checked_add(d.into())?;
        }
        units.checked_mul(Units::from(10u8).checked_pow(shift.try_into().ok()?)?)?
    } else {
        let drop = usize::try_from(-shift).ok()?;
        if drop > digits.len() {
            0
        } else {
            let (kept, dropped) = digits.split_at(digits.len() - drop);
            let mut units: Units = 0;
            for &d in kept {
                units = units.checked_mul(10)?.checked_add(d.into())?;
            }
            units + Units::from(dropped.first().is_some_and(|&d| d >= 5))
        }
    };
    (units != 0 && units <= MAX_MANTISSA).then_some(units)
}

/// Parses a price from a JSON string or number.
pub fn units_from_json(value: &serde_json::Value) -> Option<Units> {
    match value {
        serde_json::Value::String(text) => parse_units(text),
        serde_json::Value::Number(number) => parse_units(&number.to_string()),
        _ => None,
    }
}

/// The rate `units × 10^−8`.
pub fn to_rate(units: Units) -> Option<Rate> {
    let mantissa = u64::try_from(units)
        .ok()
        .filter(|&m| Units::from(m) <= MAX_MANTISSA)?;
    Rate::new(Decimal::new(mantissa, RATE_DECIMALS as u8)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate(text: &str) -> Option<String> {
        parse_units(text)
            .and_then(to_rate)
            .map(Rate::to_value_string)
    }

    #[test]
    fn parses_and_rounds_to_8_decimals() {
        assert_eq!(rate("75586.22").as_deref(), Some("75586.22"));
        assert_eq!(rate("75630").as_deref(), Some("75630"));
        assert_eq!(rate("110100.40000").as_deref(), Some("110100.4"));
        assert_eq!(
            rate("9214619.870210286641388323").as_deref(),
            Some("9214619.87021029")
        );
        assert_eq!(rate("0.000000004").as_deref(), None);
        assert_eq!(rate("0.000000005").as_deref(), Some("0.00000001"));
        assert_eq!(rate("1.000000004999").as_deref(), Some("1"));
        assert_eq!(rate("1.000000005").as_deref(), Some("1.00000001"));
    }

    #[test]
    fn parses_exponents() {
        assert_eq!(rate("1.1682226141E8").as_deref(), Some("116822261.41"));
        assert_eq!(rate("7.391425725e7").as_deref(), Some("73914257.25"));
        assert_eq!(rate("1e4").as_deref(), Some("10000"));
        assert_eq!(rate("1e16"), None);
        assert_eq!(rate("12345e-2").as_deref(), Some("123.45"));
    }

    #[test]
    fn rejects() {
        for text in [
            "", ".5", "1.2.3", "-1", "1,5", "abc", "0", "0.0", "1e", "1e999",
        ] {
            assert_eq!(rate(text), None, "{text}");
        }
        // Too large for a Decimal's mantissa at 8 decimals.
        assert_eq!(rate("100000000000"), None);
    }

    #[test]
    fn reads_json_strings_and_numbers() {
        let value: serde_json::Value =
            serde_json::from_str(r#"["75586.22", 75630, 1.1682226141E8, null]"#).unwrap();
        let units: Vec<_> = value
            .as_array()
            .unwrap()
            .iter()
            .map(units_from_json)
            .collect();
        assert_eq!(
            units,
            [
                Some(7_558_622_000_000),
                Some(7_563_000_000_000),
                Some(11_682_226_141_000_000),
                None
            ]
        );
    }
}
