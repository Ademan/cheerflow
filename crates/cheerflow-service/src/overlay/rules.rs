//! The alert rules (`browser-source.md` §5.4.1): what an alert widget shows
//! for a cheer, and when. The overlay's alert widgets apply them in the
//! helper library (`cheerflow-widget.js`); Streamlabs, which runs no code of
//! ours, will get them from the service. Both implementations run the same
//! cases, `tests/alert-rules.json`, so they can't drift.
//!
//! Everything is worked out from the cheer's recorded data (its payments'
//! `seq` and `at`, `expires_at`, `requested_at`) and the service's clock,
//! never from when a page saw what, so every page decides the same way.

use serde_json::{Value, json};

/// A top-up group closes once this long passes with no further payment.
pub const GROUP_WINDOW: u64 = 20;

/// What the rules read of a cheer (`browser-source.md` §5.3).
#[derive(Debug, Clone)]
pub struct Cheer {
    pub id: String,
    pub requested_at: u64,
    pub expires_at: u64,
    pub invoiced_sats: u64,
    pub min_sats: u64,
    pub payments: Vec<Payment>,
}

#[derive(Debug, Clone)]
pub struct Payment {
    pub seq: i64,
    pub at: u64,
    pub sats: u64,
    pub counted: bool,
    pub credited: Option<Money>,
    pub local: Option<Money>,
}

/// An amount as the feed carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Money {
    pub value: String,
    pub currency: String,
}

/// The alert box's settings for the rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// Rule 2: a short cheer alerts at expiry.
    pub short_cheers: bool,
    /// Rule 4: a top-up group that meets `min` replays the alert.
    pub replays: bool,
    /// Rule 4: seconds since the previous alert before a replay.
    pub cooldown: u64,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            short_cheers: false,
            replays: true,
            cooldown: 60,
        }
    }
}

/// Where a cheer stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Not yet paid in full, and not expired.
    Pending,
    /// Paid in full (and at least `min`).
    Complete,
    /// Expired short of the invoiced amount, but at least `min`.
    Short,
    /// Expired below `min`.
    BelowMin,
}

/// Which rule an alert comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Rule 1: paid in full.
    Alert,
    /// Rule 2: short at expiry.
    Short,
    /// Rule 4: a top-up group.
    Replay,
}

/// Something to show once (`browser-source.md` §5.4.2), with its amount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occurrence {
    pub key: String,
    pub kind: Kind,
    /// The payment it depends on.
    pub seq: i64,
    /// When it fell due.
    pub at: u64,
    pub cheer: String,
    pub sats: u64,
    pub credited: Option<Money>,
    pub local: Option<Money>,
}

/// The alerts due for a cheer by now, and when to look again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub due: Vec<Occurrence>,
    /// The next time something could fall due without a new payment.
    pub next: Option<u64>,
}

impl Cheer {
    /// The rules' view of a cheer object; `None` if it isn't one.
    pub fn from_json(cheer: &Value) -> Option<Cheer> {
        Some(Cheer {
            id: cheer["id"].as_str()?.to_owned(),
            requested_at: cheer["requested_at"].as_u64()?,
            expires_at: cheer["expires_at"].as_u64()?,
            invoiced_sats: cheer["invoiced_sats"].as_u64()?,
            min_sats: cheer["min_sats"].as_u64()?,
            payments: cheer["payments"]
                .as_array()?
                .iter()
                .map(Payment::from_json)
                .collect::<Option<_>>()?,
        })
    }
}

impl Payment {
    fn from_json(payment: &Value) -> Option<Payment> {
        Some(Payment {
            seq: payment["seq"].as_i64()?,
            at: payment["at"].as_u64()?,
            sats: payment["sats"].as_u64()?,
            counted: payment["counted"].as_bool()?,
            credited: Money::from_json(&payment["credited"]),
            local: Money::from_json(&payment["local"]),
        })
    }
}

impl Money {
    fn from_json(money: &Value) -> Option<Money> {
        Some(Money {
            value: money["value"].as_str()?.to_owned(),
            currency: money["currency"].as_str()?.to_owned(),
        })
    }

    fn to_json(money: &Option<Money>) -> Value {
        match money {
            Some(money) => json!({ "value": money.value, "currency": money.currency }),
            None => Value::Null,
        }
    }
}

impl Settings {
    /// From the alert box's settings, with the defaults for what's missing.
    pub fn from_json(settings: &Value) -> Settings {
        let default = Settings::default();
        Settings {
            short_cheers: settings["short_cheers"]
                .as_bool()
                .unwrap_or(default.short_cheers),
            replays: settings["replays"].as_bool().unwrap_or(default.replays),
            cooldown: settings["cooldown"].as_u64().unwrap_or(default.cooldown),
        }
    }
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Pending => "pending",
            State::Complete => "complete",
            State::Short => "short",
            State::BelowMin => "below_min",
        }
    }
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Alert => "alert",
            Kind::Short => "short",
            Kind::Replay => "replay",
        }
    }
}

impl Occurrence {
    pub fn to_json(&self) -> Value {
        json!({
            "key": self.key,
            "kind": self.kind.name(),
            "seq": self.seq,
            "at": self.at,
            "cheer": self.cheer,
            "sats": self.sats,
            "credited": Money::to_json(&self.credited),
            "local": Money::to_json(&self.local),
        })
    }
}

/// The cheer's state at `now`.
pub fn state(cheer: &Cheer, now: u64) -> State {
    let total: u64 = cheer
        .payments
        .iter()
        .filter(|p| p.counted)
        .map(|p| p.sats)
        .sum();
    if total >= cheer.invoiced_sats && total >= cheer.min_sats && total > 0 {
        State::Complete
    } else if now < cheer.expires_at {
        State::Pending
    } else if total >= cheer.min_sats && total > 0 {
        State::Short
    } else {
        State::BelowMin
    }
}

/// The alerts due for `cheer` by `now` (rules 1, 2, 4 and 5), oldest first.
pub fn alerts_due(cheer: &Cheer, settings: &Settings, alert_age: u64, now: u64) -> Due {
    // Rule 5: nothing alerts at or after this.
    let deadline = cheer.requested_at.saturating_add(alert_age);
    let mut counted: Vec<(usize, &Payment)> = cheer
        .payments
        .iter()
        .enumerate()
        .filter(|(_, p)| p.counted)
        .collect();
    counted.sort_by_key(|(_, p)| p.seq);
    let min = cheer.min_sats;
    let mut due = Vec::new();
    let mut next: Option<u64> = None;
    let wake = |at: u64, next: &mut Option<u64>| {
        if at < deadline {
            *next = Some(next.map_or(at, |n| n.min(at)));
        }
    };

    // Rule 1: the payment at which the total first reaches the invoiced
    // amount (and `min`).
    let mut total = 0u64;
    let mut completion = None;
    for (n, (_, p)) in counted.iter().enumerate() {
        total += p.sats;
        if total >= cheer.invoiced_sats && total >= min && total > 0 {
            completion = Some(n);
            break;
        }
    }
    // Rule 2: short at expiry, if allowed.
    let mut short = None;
    if settings.short_cheers {
        if now >= cheer.expires_at {
            let before: Vec<usize> = (0..counted.len())
                .filter(|&n| counted[n].1.at <= cheer.expires_at)
                .collect();
            let paid: u64 = before.iter().map(|&n| counted[n].1.sats).sum();
            if paid > 0 && paid >= min && paid < cheer.invoiced_sats {
                short = before.last().copied().map(|last| (last, before));
            }
        } else if completion.is_none() {
            wake(cheer.expires_at, &mut next);
        }
    }
    // The first alert. A short cheer was short at expiry, so if it was
    // completed at all, that was later, by a late payment: short comes first.
    let first = match (short, completion) {
        (Some((last, before)), _) => Some((Kind::Short, last, cheer.expires_at, before)),
        (None, Some(n)) => Some((Kind::Alert, n, counted[n].1.at, (0..=n).collect::<Vec<_>>())),
        (None, None) => None,
    };
    let Some((kind, last, at, covered)) = first else {
        return Due { due, next };
    };
    if at >= deadline {
        return Due { due, next: None };
    }
    let amounts: Vec<&Payment> = covered.iter().map(|&n| counted[n].1).collect();
    due.push(occurrence(
        cheer,
        format!("{}/alert", cheer.id),
        kind,
        counted[last].1.seq,
        at,
        &amounts,
    ));

    // Rule 4: top-ups, before expiry, in groups.
    let first_seq = counted[last].1.seq;
    let candidates: Vec<(usize, &Payment)> = counted
        .iter()
        .filter(|(_, p)| p.seq > first_seq && p.at <= cheer.expires_at)
        .copied()
        .collect();
    let mut groups: Vec<Vec<(usize, &Payment)>> = Vec::new();
    for candidate in candidates {
        match groups.last_mut() {
            Some(group) if candidate.1.at < group.last().unwrap().1.at + GROUP_WINDOW => {
                group.push(candidate)
            }
            _ => groups.push(vec![candidate]),
        }
    }
    let mut previous = at;
    for group in groups {
        let close = group.last().unwrap().1.at + GROUP_WINDOW;
        if close > now {
            wake(close, &mut next);
            break;
        }
        let sats: u64 = group.iter().map(|(_, p)| p.sats).sum();
        if !settings.replays
            || sats < min
            || close.saturating_sub(previous) < settings.cooldown
            || close >= deadline
        {
            continue;
        }
        let payments: Vec<&Payment> = group.iter().map(|(_, p)| *p).collect();
        due.push(occurrence(
            cheer,
            format!("{}/topup/{}", cheer.id, group[0].0),
            Kind::Replay,
            group.last().unwrap().1.seq,
            close,
            &payments,
        ));
        previous = close;
    }
    Due { due, next }
}

fn occurrence(
    cheer: &Cheer,
    key: String,
    kind: Kind,
    seq: i64,
    at: u64,
    payments: &[&Payment],
) -> Occurrence {
    Occurrence {
        key,
        kind,
        seq,
        at,
        cheer: cheer.id.clone(),
        sats: payments.iter().map(|p| p.sats).sum(),
        credited: sum(payments.iter().map(|p| p.credited.as_ref())),
        local: sum(payments.iter().map(|p| p.local.as_ref())),
    }
}

/// The sum of amounts in one currency, with as many places as the most
/// precise; `None` if any is missing, or they differ in currency.
fn sum<'a>(amounts: impl Iterator<Item = Option<&'a Money>>) -> Option<Money> {
    let mut currency: Option<&str> = None;
    let mut places = 0usize;
    let mut parts = Vec::new();
    for amount in amounts {
        let amount = amount?;
        if *currency.get_or_insert(&amount.currency) != amount.currency {
            return None;
        }
        let (whole, fraction) = amount.value.split_once('.').unwrap_or((&amount.value, ""));
        places = places.max(fraction.len());
        parts.push((whole, fraction));
    }
    let mut total: u128 = 0;
    for (whole, fraction) in parts {
        let digits = format!("{whole}{fraction:0<places$}");
        total = total.checked_add(digits.parse().ok()?)?;
    }
    let text = format!("{total:0>width$}", width = places + 1);
    let (whole, fraction) = text.split_at(text.len() - places);
    Some(Money {
        value: if places == 0 {
            whole.to_owned()
        } else {
            format!("{whole}.{fraction}")
        },
        currency: currency?.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cases the helper library runs too (`tests/alert-rules.test.js`).
    const CASES: &str = include_str!("../../tests/alert-rules.json");

    #[test]
    fn the_shared_cases_pass() {
        let cases: Value = serde_json::from_str(CASES).unwrap();
        let cases = cases["cases"].as_array().unwrap();
        assert!(!cases.is_empty());
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let cheer = Cheer::from_json(&case["cheer"]).unwrap();
            let settings = Settings::from_json(&case["settings"]);
            let age = case["alert_age"].as_u64().unwrap();
            let now = case["now"].as_u64().unwrap();
            assert_eq!(state(&cheer, now).name(), case["state"], "{name}: state");
            let due = alerts_due(&cheer, &settings, age, now);
            let got: Vec<Value> = due
                .due
                .iter()
                .map(|occurrence| {
                    let mut value = occurrence.to_json();
                    assert_eq!(value["cheer"], "r_a");
                    value.as_object_mut().unwrap().remove("cheer");
                    value
                })
                .collect();
            assert_eq!(Value::from(got), case["due"], "{name}: due");
            assert_eq!(json!(due.next), case["next"], "{name}: next");
        }
    }

    #[test]
    fn sums_amounts_exactly() {
        let money = |value: &str| Money {
            value: value.to_owned(),
            currency: "EUR".to_owned(),
        };
        let (a, b, c) = (money("2.10"), money("2.90"), money("0.5"));
        assert_eq!(sum([Some(&a), Some(&b)].into_iter()).unwrap().value, "5.00");
        assert_eq!(sum([Some(&a), Some(&c)].into_iter()).unwrap().value, "2.60");
        assert_eq!(sum([Some(&a), None].into_iter()), None);
        let yen = Money {
            value: "500".to_owned(),
            currency: "JPY".to_owned(),
        };
        assert_eq!(
            sum([Some(&yen), Some(&yen)].into_iter()).unwrap().value,
            "1000"
        );
        assert_eq!(sum([Some(&a), Some(&yen)].into_iter()), None);
    }
}
