//! The review queue as the window shows it (`cheerflow-wallet.md` §3.17):
//! what each item is and what the streamer's choices did, in words. The
//! queue and its actions are the service's (`cheerflow_service::review`).
//! Kept apart from the Dioxus code so it's tested natively.

use cheerflow_service::review::{Action, Answer, Candidate, Item};
use nostr::types::Timestamp;

use crate::state::group;

/// How long ago `then` was, roughly: "just now", "5 min ago", "3 h ago",
/// "2 days ago".
pub fn ago(then: Timestamp, now: Timestamp) -> String {
    let secs = now.as_secs().saturating_sub(then.as_secs());
    match secs {
        0..60 => "just now".to_owned(),
        60..3_600 => format!("{} min ago", secs / 60),
        3_600..86_400 => format!("{} h ago", secs / 3_600),
        86_400..172_800 => "1 day ago".to_owned(),
        _ => format!("{} days ago", secs / 86_400),
    }
}

/// An item's heading.
pub fn title(item: &Item) -> String {
    match item {
        Item::Unmatched { sats, .. } => {
            format!("{} sats arrived that match no cheer", group(*sats))
        }
        Item::Delivery {
            sink, stuck: true, ..
        } => format!("A cheer hasn't reached {sink} for an hour"),
        Item::Delivery { sink, .. } => format!("{sink} refused a cheer"),
        Item::Waiting { sink, currency, .. } => {
            format!("A cheer waits for a {currency} price before it can go to {sink}")
        }
    }
}

/// What else the streamer needs to decide, line by line.
pub fn details(item: &Item, now: Timestamp) -> Vec<String> {
    match item {
        Item::Unmatched {
            received_on,
            vtxos,
            first_seen_at,
            ..
        } => {
            let mut lines = vec![format!(
                "Received {} as {vtxos} Ark payment{}, to {}.",
                ago(*first_seen_at, now),
                if *vtxos == 1 { "" } else { "s" },
                if received_on.is_empty() {
                    "an address Bark didn't name"
                } else {
                    received_on
                },
            )];
            lines.push(
                "The money is in your wallet either way. Attach it to the cheer it was meant for, or keep it without a cheer."
                    .to_owned(),
            );
            lines
        }
        Item::Delivery {
            name,
            message,
            amount,
            currency,
            error,
            prepared_at,
            ..
        } => {
            let mut lines = vec![format!(
                "{} cheered {amount} {currency}, {}.",
                shown_name(Some(name)),
                ago(*prepared_at, now)
            )];
            if !message.is_empty() {
                lines.push(format!("\"{message}\""));
            }
            if let Some(error) = error {
                lines.push(format!("It said: {error}"));
            }
            lines
        }
        Item::Waiting {
            name,
            sats,
            credited_at,
            ..
        } => vec![
            format!(
                "{} cheered {} sats, {}.",
                shown_name(name.as_ref()),
                group(*sats),
                ago(*credited_at, now)
            ),
            "It goes out by itself once a price is found.".to_owned(),
        ],
    }
}

fn shown_name(name: Option<&String>) -> String {
    name.map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .unwrap_or("Someone")
        .to_owned()
}

/// A request a payment could be attached to, in one line.
pub fn candidate(candidate: &Candidate, now: Timestamp) -> String {
    let why = match candidate.why {
        "expired" => "expired unpaid",
        "below_min" => "paid less than your minimum",
        other => other,
    };
    format!(
        "{} asked to cheer {} ({} of {} sats paid, {why}), {}",
        shown_name(candidate.name.as_ref()),
        candidate.amount,
        group(candidate.paid_sats),
        group(candidate.invoiced_sats),
        ago(candidate.received_at, now)
    )
}

/// What an action did, for the streamer.
pub fn done(action: &Action, answer: &Answer) -> String {
    match (action, answer) {
        (_, Answer::Attached(_)) => "Attached: it's credited and shown as that cheer.".to_owned(),
        (_, Answer::Edited(text)) => format!("Changed to \"{text}\". Post it again to send it."),
        (Action::Keep { .. }, _) => "Kept in your wallet, without a cheer.".to_owned(),
        (Action::Retry { .. }, _) => "Posting it again.".to_owned(),
        (Action::Settle { posted: true, .. }, _) => "Marked as already there.".to_owned(),
        (Action::Settle { posted: false, .. }, _) => "It won't be posted.".to_owned(),
        (Action::DropWaiting { .. }, _) => "It won't be posted.".to_owned(),
        _ => "Done.".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_how_long_ago() {
        let now = Timestamp::from_secs(1_000_000);
        let at = |secs: u64| Timestamp::from_secs(1_000_000 - secs);
        assert_eq!(ago(at(5), now), "just now");
        assert_eq!(ago(at(300), now), "5 min ago");
        assert_eq!(ago(at(3 * 3_600), now), "3 h ago");
        assert_eq!(ago(at(90_000), now), "1 day ago");
        assert_eq!(ago(at(3 * 86_400), now), "3 days ago");
        // A clock that went back.
        assert_eq!(ago(Timestamp::from_secs(2_000_000), now), "just now");
    }

    #[test]
    fn describes_items() {
        let now = Timestamp::from_secs(10_000);
        let unmatched = Item::Unmatched {
            id: 3,
            received_on: String::new(),
            sats: 2_100,
            vtxos: 1,
            first_seen_at: Timestamp::from_secs(9_400),
        };
        assert_eq!(title(&unmatched), "2,100 sats arrived that match no cheer");
        assert!(
            details(&unmatched, now)[0]
                .starts_with("Received 10 min ago as 1 Ark payment, to an address")
        );
        let refused = Item::Delivery {
            id: 4,
            sink: "Streamlabs".to_owned(),
            stuck: false,
            request_id: "ab".repeat(32),
            name: " ".to_owned(),
            message: "gm".to_owned(),
            amount: "5.00".to_owned(),
            currency: "USD".to_owned(),
            error: Some("bad name".to_owned()),
            prepared_at: now,
        };
        assert_eq!(title(&refused), "Streamlabs refused a cheer");
        assert_eq!(
            details(&refused, now),
            vec![
                "Someone cheered 5.00 USD, just now.",
                "\"gm\"",
                "It said: bad name"
            ]
        );
    }

    #[test]
    fn says_what_an_action_did() {
        let keep = Action::Keep { payment: 3 };
        assert_eq!(
            done(&keep, &Answer::Done),
            "Kept in your wallet, without a cheer."
        );
        let attach = Action::Attach {
            payment: 3,
            request: "ab".to_owned(),
        };
        assert!(done(&attach, &Answer::Attached("ab".to_owned())).starts_with("Attached"));
    }
}
