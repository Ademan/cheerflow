//! The settings form (`cheerflow-wallet.md` §3.16): the default endpoint's
//! settings the streamer can change while the service runs, as text fields,
//! and turning them back into settings. Kept apart from the Dioxus code so
//! it's tested natively.

use cheerflow_proto::amount::{Amount, Limit, LimitKind};
use cheerflow_proto::currency::Currency;
use cheerflow_service::endpoints::EndpointSettings;
use cheerflow_service::refresh::Thresholds;
use nostr::types::RelayUrl;

/// The longest name the streamer can set, in characters.
pub const MAX_NAME: usize = 100;

/// The currency choice meaning "bitcoin only": no fiat currency.
pub const BTC: &str = "BTC";

/// The form's fields. Limits are the ones for every method; limits for one
/// method only (set with the CLI) are kept as they are.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Form {
    /// Empty for the name derived from the identity key.
    pub name: String,
    /// A currency code, or [`BTC`].
    pub currency: String,
    /// The least a cheer can be, in `currency`; empty for none.
    pub min: String,
    /// The most a cheer can be, in `currency`; empty for none.
    pub max: String,
}

impl Form {
    pub fn from_settings(settings: &EndpointSettings) -> Form {
        let limit = |kind: LimitKind| {
            settings
                .limits
                .iter()
                .find(|limit| limit.kind == kind && limit.method.is_none())
                .map(|limit| limit.amount.to_value_string())
                .unwrap_or_default()
        };
        Form {
            name: settings.name.clone(),
            currency: settings
                .currency
                .map_or(BTC.to_owned(), |currency| currency.code().to_owned()),
            min: limit(LimitKind::Min),
            max: limit(LimitKind::Max),
        }
    }

    /// `current` changed as the form says, or what's wrong with the form,
    /// for the streamer.
    pub fn apply(&self, current: &EndpointSettings) -> Result<EndpointSettings, String> {
        let name = self.name.trim();
        if name.chars().count() > MAX_NAME {
            return Err(format!("A name has at most {MAX_NAME} characters."));
        }
        let code = self.currency.trim();
        let currency = if code == BTC {
            None
        } else {
            Some(
                Currency::from_code(code)
                    .filter(|currency| currency.minor_units().is_some())
                    .ok_or_else(|| format!("{code} isn't a currency Cheerflow knows."))?,
            )
        };
        let read = |value: &str, what: &str| -> Result<Option<Amount>, String> {
            let value = value.trim();
            if value.is_empty() {
                return Ok(None);
            }
            let amount = Amount::parse(value, code)
                .map_err(|_| format!("The {what} \"{value}\" isn't an amount in {code}."))?;
            if amount.is_zero() {
                return Err(format!("A {what} of zero means none: leave it empty."));
            }
            Ok(Some(amount))
        };
        let min = read(&self.min, "minimum")?;
        let max = read(&self.max, "maximum")?;
        if let (Some(min), Some(max)) = (&min, &max)
            && greater(min, max)
        {
            return Err("The minimum is more than the maximum.".to_owned());
        }

        let mut limits: Vec<Limit> = current
            .limits
            .iter()
            .filter(|limit| limit.method.is_some())
            .cloned()
            .collect();
        for (kind, amount) in [(LimitKind::Min, min), (LimitKind::Max, max)] {
            if let Some(amount) = amount {
                limits.push(Limit {
                    kind,
                    amount,
                    method: None,
                });
            }
        }
        Ok(EndpointSettings {
            currency,
            name: name.to_owned(),
            limits,
            relays: current.relays.clone(),
        })
    }
}

/// Whether `a` is more than `b`, both in the same denomination.
fn greater(a: &Amount, b: &Amount) -> bool {
    match (a, b) {
        (Amount::Btc(a), Amount::Btc(b)) => a > b,
        (Amount::Fiat(a), Amount::Fiat(b)) => a.value() > b.value(),
        _ => false,
    }
}

/// The most relays an endpoint lists here: each is connected to and
/// published to, and the link names them.
pub const MAX_RELAYS: usize = 10;

/// Relays, one URL per line (blank lines skipped, repeats dropped), or
/// what's wrong with them, for the streamer. These are the streamer's
/// choice, so Cheerflow may connect to them (`cheerflow-wallet.md` §3.2).
pub fn parse_relays(text: &str) -> Result<Vec<RelayUrl>, String> {
    let mut relays: Vec<RelayUrl> = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let relay = RelayUrl::parse(line)
            .map_err(|_| format!("\"{line}\" isn't a relay address (wss://…)."))?;
        if !relays.contains(&relay) {
            relays.push(relay);
        }
    }
    if relays.is_empty() {
        return Err("Cheerflow needs at least one relay.".to_owned());
    }
    if relays.len() > MAX_RELAYS {
        return Err(format!("At most {MAX_RELAYS} relays."));
    }
    Ok(relays)
}

/// The refresh thresholds from the form's two fields, in sats, or what's
/// wrong with them, for the streamer.
pub fn parse_thresholds(on_pause: &str, while_accepting: &str) -> Result<Thresholds, String> {
    let read = |text: &str, which: &str| {
        let digits: String = text
            .chars()
            .filter(|c| !matches!(c, ',' | ' ' | '_'))
            .collect();
        digits
            .parse::<u64>()
            .map_err(|_| format!("The threshold {which} is a whole number of sats."))
    };
    let thresholds = Thresholds {
        on_pause: read(on_pause, "when paused")?,
        while_accepting: read(while_accepting, "while accepting")?,
    };
    thresholds.check()?;
    Ok(thresholds)
}

/// The currency choices: [`BTC`], then every ISO 4217 currency by code.
pub fn currency_choices() -> Vec<String> {
    std::iter::once(BTC.to_owned())
        .chain(Currency::all().map(|currency| currency.code().to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use cheerflow_proto::method::Method;
    use cheerflow_service::host;

    use super::*;

    fn current() -> EndpointSettings {
        let mut settings = host::default_settings(host::default_relays());
        settings.limits.push(Limit {
            kind: LimitKind::Min,
            amount: Amount::parse("1", "EUR").unwrap(),
            method: Some(Method::Ark),
        });
        settings
    }

    fn form(name: &str, currency: &str, min: &str, max: &str) -> Form {
        Form {
            name: name.to_owned(),
            currency: currency.to_owned(),
            min: min.to_owned(),
            max: max.to_owned(),
        }
    }

    #[test]
    fn round_trips_the_settings() {
        let current = current();
        let form = Form::from_settings(&current);
        assert_eq!(form, self::form("", "USD", "", ""));
        assert_eq!(form.apply(&current).unwrap(), current);
    }

    #[test]
    fn sets_limits_and_keeps_method_limits() {
        let current = current();
        let applied = form(" Ada ", "EUR", "2.50", "100").apply(&current).unwrap();
        assert_eq!(applied.name, "Ada");
        assert_eq!(applied.currency, Currency::from_code("EUR"));
        assert_eq!(applied.limits.len(), 3, "{:?}", applied.limits);
        assert_eq!(applied.relays, current.relays);
        let shown = Form::from_settings(&applied);
        // Shown with the currency's decimal places.
        assert_eq!((shown.min.as_str(), shown.max.as_str()), ("2.50", "100.00"));

        let btc = form("", BTC, "0.0001", "").apply(&current).unwrap();
        assert_eq!(btc.currency, None);
        assert_eq!(Form::from_settings(&btc).currency, BTC);
    }

    #[test]
    fn refuses_what_it_cant_use() {
        let current = current();
        for (bad, why) in [
            (form("", "XYZ", "", ""), "unknown currency"),
            (form("", "usd", "", ""), "lower case"),
            (form("", "USD", "lots", ""), "not an amount"),
            (form("", "USD", "0", ""), "zero"),
            (form("", "USD", "10", "5"), "min above max"),
            (form(&"x".repeat(MAX_NAME + 1), "USD", "", ""), "long name"),
        ] {
            assert!(bad.apply(&current).is_err(), "{why}");
        }
        assert!(
            form(&"x".repeat(MAX_NAME), "USD", "5", "5")
                .apply(&current)
                .is_ok()
        );
    }

    #[test]
    fn reads_relays() {
        let relays =
            parse_relays(" wss://relay.one \n\nwss://relay.one\nws://localhost:7777\n").unwrap();
        assert_eq!(relays.len(), 2, "{relays:?}");
        assert!(parse_relays(" \n").is_err(), "none");
        assert!(parse_relays("https://example.com").is_err(), "not a relay");
        let many: String = (0..=MAX_RELAYS)
            .map(|n| format!("wss://r{n}.example\n"))
            .collect();
        assert!(parse_relays(&many).is_err(), "too many");
    }

    #[test]
    fn reads_thresholds() {
        let thresholds = parse_thresholds("10,000", " 250000 ").unwrap();
        assert_eq!(
            (thresholds.on_pause, thresholds.while_accepting),
            (10_000, 250_000)
        );
        assert!(parse_thresholds("ten", "250000").is_err());
        assert!(parse_thresholds("300000", "250000").is_err(), "backwards");
        assert!(parse_thresholds("10", "250000").is_err(), "too low");
    }

    #[test]
    fn offers_btc_then_currencies() {
        let choices = currency_choices();
        assert_eq!(choices[0], BTC);
        assert!(choices.contains(&"USD".to_owned()));
    }
}
