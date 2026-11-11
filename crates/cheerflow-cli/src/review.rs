//! The review queue's commands on `serve`'s stdin (`cheerflow-wallet.md`
//! §3.17): what Cheerflow couldn't settle on its own, and the streamer's
//! actions on it. The service's loop carries them out on its ledger.

use anyhow::Context;
use cheerflow_service::review::{Action, Answer, Field, Item};
use cheerflow_service::run::Command;
use nostr::types::Timestamp;
use tokio::sync::{mpsc, oneshot};

/// The help line for the review commands.
pub const HELP: &str = "review | review requests | attach p<n> <request> | keep p<n> | \
                        edit d<n> name|message <text> | retry d<n> | posted d<n> | drop d<n>|c<n>";

/// Carries out a review command; `None` if `line` isn't one.
pub async fn command(commands: &mpsc::Sender<Command>, line: &str) -> Option<anyhow::Result<()>> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let action = match words.as_slice() {
        ["review"] => Ok(Action::List),
        ["review", "requests"] => Ok(Action::Candidates),
        ["attach", payment, request] => id(payment, 'p').map(|payment| Action::Attach {
            payment,
            request: (*request).to_owned(),
        }),
        ["keep", payment] => id(payment, 'p').map(|payment| Action::Keep { payment }),
        ["edit", delivery, field @ ("name" | "message"), ..] => {
            // The text is the rest of the line, as typed.
            let text = line
                .trim_start()
                .splitn(4, char::is_whitespace)
                .nth(3)
                .unwrap_or("")
                .trim();
            id(delivery, 'd').map(|delivery| Action::Edit {
                delivery,
                field: if *field == "name" {
                    Field::Name
                } else {
                    Field::Message
                },
                text: text.to_owned(),
            })
        }
        ["retry", delivery] => id(delivery, 'd').map(|delivery| Action::Retry { delivery }),
        ["posted", delivery] => id(delivery, 'd').map(|delivery| Action::Settle {
            delivery,
            posted: true,
        }),
        ["drop", credit] if credit.starts_with('c') => {
            id(credit, 'c').map(|credit| Action::DropWaiting { credit })
        }
        ["drop", delivery] => id(delivery, 'd').map(|delivery| Action::Settle {
            delivery,
            posted: false,
        }),
        _ => return None,
    };
    Some(
        async {
            let action = action?;
            let (reply, answer) = oneshot::channel();
            commands
                .send(Command::Review(action.clone(), reply))
                .await?;
            let answer = answer.await.context("the service stopped")??;
            print(&action, answer);
            Ok(())
        }
        .await,
    )
}

/// How long ago `then` was, roughly.
fn ago(then: Timestamp) -> String {
    let secs = Timestamp::now().as_secs().saturating_sub(then.as_secs());
    match secs {
        0..60 => "just now".to_owned(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86400 => format!("{} h ago", secs / 3600),
        _ => format!("{} days ago", secs / 86400),
    }
}

/// One line on `item`, for the notice that it arrived.
pub fn summary(item: &Item) -> String {
    let label = item.label();
    match item {
        Item::Unmatched { sats, .. } => format!("{label}: {sats} sats matched to no request"),
        Item::Delivery {
            sink, stuck: true, ..
        } => format!("{label}: stuck, not posted to {sink}"),
        Item::Delivery { sink, .. } => format!("{label}: refused by {sink}"),
        Item::Waiting { sink, currency, .. } => {
            format!("{label}: waiting for a {currency} rate to post to {sink}")
        }
    }
}

/// `p12` → 12.
fn id(word: &str, prefix: char) -> anyhow::Result<i64> {
    word.strip_prefix(prefix)
        .and_then(|n| n.parse().ok())
        .with_context(|| format!("an item id like {prefix}12, from `review`"))
}

fn print(action: &Action, answer: Answer) {
    match answer {
        Answer::Items(items) if items.is_empty() => println!("Nothing to review."),
        Answer::Items(items) => {
            for item in items {
                match item {
                    Item::Unmatched {
                        id,
                        received_on,
                        sats,
                        vtxos,
                        first_seen_at,
                    } => println!(
                        "p{id}  {sats} sats matched to no request, {}, {vtxos} VTXOs, to {}\n      \
                         `review requests`, then `attach p{id} <request>`; or `keep p{id}`",
                        ago(first_seen_at),
                        if received_on.is_empty() {
                            "no address Bark named"
                        } else {
                            &received_on
                        },
                    ),
                    Item::Delivery {
                        id,
                        sink,
                        stuck,
                        request_id,
                        name,
                        message,
                        amount,
                        currency,
                        error,
                        prepared_at,
                    } => {
                        let what = if stuck {
                            "stuck, not posted"
                        } else {
                            "refused"
                        };
                        println!(
                            "d{id}  {amount} {currency} from {name:?} to {sink}, {what} (prepared \
                             {}; request {})",
                            ago(prepared_at),
                            &request_id[..12.min(request_id.len())],
                        );
                        if !message.is_empty() {
                            println!("      message: {message:?}");
                        }
                        if let Some(error) = error {
                            println!("      {error}");
                        }
                        let edit = if stuck {
                            String::new()
                        } else {
                            format!("`edit d{id} name|message …`, ")
                        };
                        println!(
                            "      {edit}`retry d{id}`, `posted d{id}` (it's there) or `drop d{id}`"
                        );
                    }
                    Item::Waiting {
                        id,
                        sink,
                        request_id,
                        name,
                        sats,
                        currency,
                        credited_at,
                    } => println!(
                        "c{id}  {sats} sats from {:?} for {sink}, credited {}, waiting for a \
                         {currency} rate (request {})\n      \
                         it posts once a rate is had; or `drop c{id}` from {sink}",
                        name.as_deref().unwrap_or("no name"),
                        ago(credited_at),
                        &request_id[..12.min(request_id.len())],
                    ),
                }
            }
        }
        Answer::Candidates(candidates) if candidates.is_empty() => {
            println!("No requests that expired unpaid or are below min.")
        }
        Answer::Candidates(candidates) => {
            for c in candidates {
                println!(
                    "{}  {}  {} ({} sats invoiced, {} paid), {}, {}",
                    &c.request_id[..12],
                    ago(c.received_at),
                    c.amount,
                    c.invoiced_sats,
                    c.paid_sats,
                    c.name.as_deref().unwrap_or("no name"),
                    if c.why == "expired" {
                        "expired unpaid"
                    } else {
                        "below min"
                    },
                );
            }
        }
        Answer::Attached(request) => println!(
            "Attached to request {}; crediting it now (it gets a receipt).",
            &request[..12.min(request.len())]
        ),
        Answer::Edited(value) => println!("Now {value:?}; `retry` to post it."),
        Answer::Done => match action {
            Action::Keep { payment } => println!("Kept p{payment} undelivered."),
            Action::Retry { delivery } => println!("Posting d{delivery} again."),
            Action::Settle {
                delivery,
                posted: true,
            } => println!("Marked d{delivery} as posted."),
            Action::Settle { delivery, .. } => println!("Dropped d{delivery}."),
            Action::DropWaiting { credit } => println!("Dropped c{credit}; it won't be posted."),
            _ => {}
        },
    }
}
