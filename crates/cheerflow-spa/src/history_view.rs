//! The payment history (`cheerflow-spa.md` §3.11): this browser's cheers,
//! each with its invoice, what was received and its receipt; "check for
//! receipts" while the reply key is kept; payment details behind a
//! warning; delete, clear and download.

use cheerflow_payer::clock::Clock;
use cheerflow_payer::form;
use cheerflow_payer::history::{self, Entry, History};
use cheerflow_payer::outcome;
use cheerflow_payer::pay;
use cheerflow_proto::amount::Amount;
use dioxus::prelude::*;
use nostr::types::Timestamp;

use crate::browser;
use crate::pay_view::{Pay, Received};

/// The history list. Times use the local clock, without the page host's
/// correction: nothing here depends on it more than roughly.
#[component]
pub fn HistoryView() -> Element {
    let clock = Clock::default();
    let history = use_context::<Signal<History>>();
    let mut open = use_signal(|| None::<String>);
    let entries = history.read().entries.clone();
    if entries.is_empty() {
        return rsx! {};
    }
    let now = clock.current();
    let download = browser::json_data_url(&history.read().export());
    let clear = move |_| {
        if browser::confirm("Delete your whole cheer history from this browser?") {
            browser::remember(history, |history| history.entries.clear());
        }
    };
    rsx! {
        h2 { "Your cheers" }
        p { class: "small",
            "Kept only in this browser. The download leaves out the keys used to fetch receipts."
        }
        div { class: "actions",
            a { href: "{download}", download: "cheerflow-history.json", "Download" }
            button { onclick: clear, "Clear history" }
        }
        for entry in entries {
            {
                let request = entry.request.clone();
                let is_open = open().as_deref() == Some(request.as_str());
                let requested = entry
                    .requested()
                    .map_or_else(|| "?".to_owned(), |amount| form::describe_amount(&amount));
                let when = browser::local_time(entry.sent_at);
                let state = entry.state(now);
                rsx! {
                    div { class: "entry", key: "{request}",
                        button {
                            class: "link",
                            onclick: move |_| {
                                let request = request.clone();
                                open.set(if is_open { None } else { Some(request) });
                            },
                            "{when} · {requested} · {state}"
                        }
                        if is_open {
                            EntryView { entry, clock }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn EntryView(entry: Entry, clock: Clock) -> Element {
    let history = use_context::<Signal<History>>();
    let mut details = use_signal(|| false);
    let mut checking = use_signal(|| None::<String>);
    let endpoint = entry.endpoint();
    let invoice = entry.invoice();
    let outcome = entry.outcome();
    let lookup = entry.lookup();
    let checked = entry.checked(browser::network());
    let request = entry.request.clone();

    let check = move |_| {
        let Some(lookup) = lookup.clone() else { return };
        let request = request.clone();
        checking.set(Some("Checking…".to_owned()));
        spawn(async move {
            let found = history::check_for_receipts(&lookup).await;
            let mut added = 0;
            browser::remember(history, |history| {
                if let Some(entry) = history.get_mut(&request) {
                    added = found
                        .iter()
                        .filter(|ack| entry.add_acknowledgement(ack))
                        .count();
                }
            });
            checking.set(Some(match added {
                0 => "Nothing new.".to_owned(),
                1 => "Found 1 new acknowledgement.".to_owned(),
                n => format!("Found {n} new acknowledgements."),
            }));
        });
    };
    let request = entry.request.clone();
    let delete = move |_| {
        if browser::confirm("Delete this cheer from your history?") {
            let request = request.clone();
            browser::remember(history, |history| history.remove(&request));
        }
    };
    let request = entry.request.clone();
    let abandon = move |_| {
        if browser::confirm(
            "Abandon this part-paid cheer? What you've paid stays with the streamer; anything that still arrives counts.",
        ) {
            browser::remember(history, |history| {
                if let Some(entry) = history.get_mut(&request) {
                    entry.abandoned = true;
                }
            });
        }
    };
    let can_abandon = !entry.abandoned
        && outcome
            .as_ref()
            .is_some_and(|outcome| !outcome.accepted() && !outcome.payments.is_empty());
    let now = Timestamp::now();

    rsx! {
        div { class: "details",
            if let Some(endpoint) = &endpoint {
                if !endpoint.description.is_empty() {
                    p { "{endpoint.description}" }
                }
            }
            p {
                "Name: {entry.name.as_deref().unwrap_or(\"(none)\")}"
                br {}
                "Message: {entry.message}"
            }
            if let Some(invoice) = &invoice {
                p {
                    "Invoice: {form::describe_amount(&Amount::Btc(invoice.amount))}, "
                    if invoice.expiration < now {
                        "expired {browser::local_time(invoice.expiration.as_secs())}."
                    } else {
                        "expires {browser::local_time(invoice.expiration.as_secs())}."
                    }
                }
            } else {
                p { "No invoice came." }
            }
            match (&outcome, &invoice) {
                (Some(outcome), Some(invoice)) => rsx! {
                    Received {
                        outcome: outcome.clone(),
                        amount: invoice.amount,
                        label: None,
                        abandoned: entry.abandoned,
                    }
                },
                _ => rsx! {},
            }
            div { class: "actions",
                if entry.lookup().is_some() {
                    button { onclick: check, "Check for receipts" }
                }
                if let Some(status) = checking() {
                    span { class: "small", "{status}" }
                }
                if checked.is_some() && !outcome.as_ref().is_some_and(|o| o.accepted()) {
                    button {
                        onclick: move |_| details.set(!details()),
                        if details() { "Hide payment details" } else { "Show payment details" }
                    }
                }
                if can_abandon {
                    button { onclick: abandon, "Abandon" }
                }
                button { onclick: delete, "Delete" }
            }
            if details() {
                if let (Some(checked), Some(endpoint)) = (&checked, &endpoint) {
                    p { class: "strong",
                        "This is a historical invoice, do not pay it again unless you know what you are doing!"
                    }
                    Pay {
                        payable: outcome::payable(checked, outcome.as_ref(), endpoint),
                        arrived: None,
                        requested: entry.requested(),
                        ark_advice: pay::ark_advice(endpoint),
                        clock,
                        on_new_invoice: None,
                    }
                }
            }
        }
    }
}
