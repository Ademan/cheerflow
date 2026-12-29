//! The Send screen: paying the streamer's funds out to a Lightning invoice,
//! an Ark address or an on-chain address (or a BIP 321 URI), after a
//! confirmation that shows the amount, the fee and the destination.

use dioxus::prelude::*;

use crate::Channels;
use crate::service::Request;
use crate::state::{Balance, SendQuote, Sending, group};

#[component]
pub fn SendView(sending: Option<Sending>, balance: Option<Balance>, running: bool) -> Element {
    let channels = use_context::<Channels>();
    let mut destination = use_signal(String::new);
    let mut amount = use_signal(String::new);
    let requests = channels.requests.clone();
    let review = move |event: FormEvent| {
        event.prevent_default();
        let _ = requests.send(Request::QuoteSend {
            destination: destination(),
            amount: amount(),
        });
    };
    let (confirm, cancel) = (channels.requests.clone(), channels.requests.clone());
    let busy = matches!(sending, Some(Sending::Quoting | Sending::InProgress(_)));
    let spendable = balance.map(|balance| balance.spendable);
    rsx! {
        section { class: "card settings send",
            h2 { "Send" }
            p { class: "muted",
                "Pay a Lightning invoice, an Ark address or an on-chain address from this wallet. "
                if let Some(spendable) = spendable {
                    "{group(spendable)} sats can be spent now."
                }
            }
            match &sending {
                Some(Sending::Quoted(quote)) => rsx! {
                    div { role: "alertdialog", aria_label: "Confirm the payment",
                        Summary { quote: quote.clone() }
                        p { "Check the destination: a payment can't be taken back." }
                        div { class: "controls",
                            button {
                                class: "danger",
                                disabled: !running,
                                onclick: move |_| { let _ = confirm.send(Request::ConfirmSend); },
                                "Send {group(quote.amount)} sats"
                            }
                            button { onclick: move |_| { let _ = cancel.send(Request::CancelSend); }, "Cancel" }
                        }
                    }
                },
                Some(Sending::InProgress(quote)) => rsx! {
                    Summary { quote: quote.clone() }
                    p { role: "status", "Sending… Keep Cheerflow open until it's done." }
                },
                Some(Sending::Sent { quote, reference }) => rsx! {
                    Summary { quote: quote.clone() }
                    p { role: "status", "Sent." }
                    p { class: "hint", "Reference: ", code { class: "wrap", "{reference}" } }
                    div { class: "controls",
                        button {
                            onclick: move |_| {
                                destination.set(String::new());
                                amount.set(String::new());
                                let _ = cancel.send(Request::CancelSend);
                            },
                            "Done"
                        }
                    }
                },
                _ => rsx! {
                    form { onsubmit: review,
                        label { r#for: "send-to", "Invoice or address" }
                        textarea {
                            id: "send-to",
                            rows: "3",
                            spellcheck: "false",
                            placeholder: "lnbc…, ark1…, bc1… or bitcoin:…",
                            value: "{destination}",
                            oninput: move |event| destination.set(event.value()),
                        }
                        label { r#for: "send-amount", "Amount (sats)" }
                        input {
                            id: "send-amount",
                            inputmode: "numeric",
                            placeholder: "Empty if the invoice has one",
                            value: "{amount}",
                            oninput: move |event| amount.set(event.value()),
                        }
                        div { class: "controls",
                            button {
                                class: "primary",
                                r#type: "submit",
                                disabled: !running || busy || destination.read().trim().is_empty(),
                                "Review"
                            }
                            output { role: "status",
                                match &sending {
                                    Some(Sending::Quoting) => rsx! { "Working out the fee…" },
                                    Some(Sending::Failed(why)) => rsx! { span { class: "error", "{why}" } },
                                    _ => rsx! {},
                                }
                            }
                        }
                    }
                },
            }
        }
    }
}

/// What a payment sends, where, and what it costs.
#[component]
fn Summary(quote: SendQuote) -> Element {
    rsx! {
        dl { class: "summary",
            dt { "To ({quote.kind})" }
            dd { code { class: "wrap", "{quote.destination}" } }
            if let Some(note) = &quote.note {
                dt { "Note" }
                dd { "{note}" }
            }
            dt { "Amount" }
            dd { "{group(quote.amount)} sats" }
            dt { "Fee" }
            dd { "{group(quote.fee)} sats" }
            dt { "Total from the wallet" }
            dd { strong { "{group(quote.total)} sats" } }
        }
    }
}
