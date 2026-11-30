//! The pay screen (`cheerflow-spa.md` §3.8) and what has been received for
//! a request (§3.9). Used for the cheer being made and for history entries.

use cheerflow_payer::clock::Clock;
use cheerflow_payer::form;
use cheerflow_payer::outcome::{Outcome, Payable};
use cheerflow_payer::pay::{self, Countdown, Tab};
use cheerflow_proto::amount::{Amount, Sats};
use cheerflow_proto::method::Method;
use cheerflow_proto::receipt::ReceiptStatus;
use cheerflow_proto::reply::Quote;
use dioxus::prelude::*;

use crate::browser;

/// The pay screen: a tab per way to pay, each with its QR, copy button and
/// "open in wallet" link. With `arrived` (the invoice's arrival on the
/// page's monotonic clock), a countdown withdraws the QR 30 s before
/// expiry and offers `on_new_invoice`, if given; without, it is a history
/// entry's details, shown as they are. A Lightning invoice withheld after a
/// partial payment can be shown again, with what it would overpay. Its
/// title is an `h2` with `heading`, a paragraph without (in the history,
/// below the history's own `h2`).
#[component]
pub fn Pay(
    payable: Payable,
    arrived: Option<f64>,
    requested: Option<Amount>,
    /// The page's own rates, where it has them, to check the quote against.
    #[props(default)]
    own_rates: Vec<Quote>,
    ark_advice: Option<String>,
    clock: Clock,
    on_new_invoice: Option<EventHandler<()>>,
    #[props(default = true)] heading: bool,
) -> Element {
    let mut show_lightning = use_signal(|| false);
    let mut withheld = payable.withheld_lightning.clone();
    let mut checked = payable.checked.clone();
    if show_lightning() && withheld.is_some() {
        checked.lightning = withheld.clone();
    }
    let mut chosen = use_signal(|| None::<Tab>);
    // The tab last copied from, and whether it worked.
    let mut copied = use_signal(|| None::<(Tab, bool)>);
    let mut now = use_signal(browser::monotonic_secs);
    use_future(move || async move {
        loop {
            browser::sleep(1000).await;
            now.set(browser::monotonic_secs());
        }
    });
    let countdown = arrived.map(|arrived| Countdown::new(&checked, arrived));
    // The Lightning invoice's own expiry, when it comes before the
    // invoice's: only Lightning goes, and Ark payments still count.
    let lightning_expired = (checked.lightning.is_some() || withheld.is_some())
        && countdown.is_some_and(|countdown| !countdown.lightning_payable(now()));
    if lightning_expired {
        checked.lightning = None;
        withheld = None;
    }
    let due = payable.due;
    let tabs = pay::tabs(&checked);

    let tab = chosen()
        .filter(|tab| tabs.contains(tab))
        .or(tabs.first().copied());
    let destination = tab.and_then(|tab| pay::destination(&checked, tab, due));
    // With Lightning gone and nothing else to pay with, the invoice is done.
    let payable_now =
        countdown.is_none_or(|countdown| countdown.payable(now())) && !tabs.is_empty();
    let partly_paid = due < checked.invoice.amount;
    let sats = form::describe_amount(&Amount::Btc(due));
    let in_currency = requested
        .filter(|amount| matches!(amount, Amount::Fiat(_)) && !partly_paid)
        .map(|amount| form::describe_amount(&amount));
    let quote = match requested {
        Some(Amount::Fiat(fiat)) => checked
            .invoice
            .quotes
            .iter()
            .find(|quote| quote.currency == fiat.currency())
            .map(|quote| pay::describe_quote(quote, clock.current())),
        _ => None,
    };
    let own_quote = match requested {
        Some(Amount::Fiat(fiat)) => own_rates
            .iter()
            .find(|quote| quote.currency == fiat.currency())
            .map(|quote| pay::describe_quote(quote, clock.current())),
        _ => None,
    };
    let description = match tab {
        Some(Tab::Combined | Tab::Lightning) => {
            checked.lightning.as_ref().and_then(pay::bolt11_description)
        }
        _ => None,
    };
    let advice = match tab {
        Some(Tab::Combined | Tab::Ark(_)) => ark_advice,
        _ => None,
    };
    let qr = destination.as_ref().and_then(|d| qr_svg(&d.qr));
    let overpay =
        (withheld.is_some() && show_lightning() && tab == Some(Tab::Lightning)).then(|| {
            (
                form::describe_amount(&Amount::Btc(checked.invoice.amount)),
                form::describe_amount(&Amount::Btc(payable.lightning_overpay())),
            )
        });

    rsx! {
        {
            let title = if partly_paid {
                format!("Pay the remaining {sats}")
            } else {
                format!("Pay {sats}")
            };
            if heading {
                rsx! { h2 { "{title}" } }
            } else {
                rsx! { p { "{title}" } }
            }
        }
        if let Some(in_currency) = in_currency {
            p { "That's {in_currency}." }
        }
        if let Some(quote) = quote {
            p { class: "small", "Streamer's rate: {quote}" }
            // Closed by default: most viewers won't need it.
            details { class: "small",
                summary { "Check the rate" }
                if let Some(own) = own_quote {
                    p { "This page's rate: {own}" }
                } else {
                    p { "This page couldn't get a rate of its own." }
                }
                p {
                    "This page's sources: "
                    for (i, (host, url)) in browser::rate_sources().into_iter().enumerate() {
                        if i > 0 { ", " }
                        a { href: "{url}", target: "_blank", rel: "noopener noreferrer", "{host}" }
                    }
                }
            }
        }
        for warning in checked.warnings.iter() {
            if warning.is_strong() {
                p { class: "strong", strong { "{warning.text()}" } }
            } else {
                p { class: "notice", "{warning.text()}" }
            }
        }
        for note in payable.notes.iter() {
            p { class: "notice", "{note}" }
        }
        if lightning_expired && payable_now {
            p { class: "notice", "The Lightning invoice has expired. You can still pay with Ark until the time below runs out." }
        }
        if !payable_now {
            if partly_paid {
                p { class: "notice",
                    "This invoice is about to expire. You can still top up from your cheers below, or abandon this cheer."
                }
            } else {
                p { class: "notice",
                    if lightning_expired && tabs.is_empty() {
                        "This Lightning invoice has expired. Get a new one to pay."
                    } else {
                        "This invoice is about to expire. Get a new one to pay."
                    }
                }
                if let Some(on_new_invoice) = on_new_invoice {
                    button { onclick: move |_| on_new_invoice.call(()), "New invoice" }
                }
            }
        } else if let (Some(tab), Some(destination)) = (tab, destination) {
            if tabs.len() > 1 {
                div { class: "tabs", role: "group", aria_label: "Pay with",
                    for each in tabs.iter().copied() {
                        button {
                            class: if each == tab { "chosen" },
                            aria_pressed: "{each == tab}",
                            onclick: move |_| chosen.set(Some(each)),
                            "{each.label(&checked)}"
                        }
                    }
                }
            }
            if let Some((whole, extra)) = overpay {
                p { class: "strong",
                    strong {
                        "This Lightning invoice is for the whole {whole}. You've already paid part of it, so paying this sends {extra} more than is due."
                    }
                }
            }
            if let Some(svg) = qr {
                div {
                    class: "qr",
                    role: "img",
                    aria_label: "QR code to pay with {tab.label(&checked)}",
                    dangerous_inner_html: "{svg}",
                }
            }
            if let Some(countdown) = countdown {
                // A timer isn't announced as it ticks.
                p { class: "small", role: "timer",
                    "Time left to pay: {countdown.describe(now())}"
                }
            }
            if let Some(description) = description {
                p { class: "small", "Your wallet should show: {description}" }
            }
            if let Some(advice) = advice {
                p { class: "notice", "{advice}" }
            }
            p { code { "{destination.copy}" } }
            div { class: "actions",
                button {
                    onclick: move |_| {
                        let text = destination.copy.clone();
                        spawn(async move {
                            let done = browser::copy(&text).await;
                            copied.set(Some((tab, done)));
                        });
                    },
                    "Copy"
                }
                a { href: "{destination.open}", "Open in wallet" }
                // Always there, so screen readers announce it.
                output { class: "small",
                    match copied() {
                        Some((each, true)) if each == tab => "Copied.",
                        Some((each, false)) if each == tab => "Couldn't copy: select the text above and copy it.",
                        _ => "",
                    }
                }
            }
        }
        if payable_now && withheld.is_some() && !show_lightning() {
            p { class: "small",
                "Lightning is hidden: its invoice is for the whole amount, so paying it now would overpay. "
                button {
                    class: "link",
                    onclick: move |_| {
                        show_lightning.set(true);
                        chosen.set(Some(Tab::Lightning));
                    },
                    "Show it anyway"
                }
            }
        }
    }
}

/// What has been received for a request, against `amount`, its invoiced
/// amount: the status, the payments, problems, and the receipt to save.
/// An `abandoned` cheer isn't prompted for a top-up.
#[component]
pub fn Received(
    outcome: Outcome,
    amount: Sats,
    label: Option<String>,
    #[props(default)] abandoned: bool,
) -> Element {
    let received = outcome.received();
    let paid = form::describe_amount(&Amount::Btc(Sats::new(received).unwrap_or(outcome.total)));
    let asked = form::describe_amount(&Amount::Btc(amount));
    let total = form::describe_amount(&Amount::Btc(outcome.total));
    let remaining = form::describe_amount(&Amount::Btc(outcome.remaining(amount)));
    let class = match outcome.status {
        Some(ReceiptStatus::Accepted) => "thanks",
        _ => "notice",
    };
    let receipt = outcome.receipt.as_ref().map(|(receipt, json)| {
        let short = receipt.request.to_hex()[..8].to_owned();
        (
            browser::json_data_url(json),
            format!("cheer-receipt-{short}.json"),
        )
    });
    rsx! {
        if let Some(label) = label {
            p { class: "small", "{label}" }
        }
        p { class, "{outcome.headline()}" }
        if outcome.accepted() {
            if received != amount.get() {
                p { "You paid {paid} (requested {asked})." }
            }
        } else if abandoned {
            p { "Counted: {total}, short by {remaining}. You abandoned this cheer; anything that still arrives counts." }
        } else {
            p { "Counted so far: {total}; {remaining} to go." }
            p { class: "small",
                "Top up soon: a cheer that reaches the minimum long after it was sent goes on without an on-stream alert."
            }
        }
        ul { class: "payments",
            for payment in outcome.payments.iter() {
                li {
                    "{form::describe_amount(&Amount::Btc(payment.amount))} by {method_name(payment.method())}"
                    if !payment.counted {
                        " (received, not counted)"
                    }
                }
            }
        }
        for problem in outcome.problems.iter() {
            p { class: "strong",
                strong { "Something in the streamer's acknowledgements doesn't add up: {problem}" }
            }
        }
        if let Some((href, file)) = receipt {
            p {
                a { href: "{href}", download: "{file}", "Save receipt" }
                span { class: "small",
                    " The streamer's signed statement of this cheer, to show others. It holds no payment details."
                }
            }
        }
    }
}

fn method_name(method: Option<Method>) -> &'static str {
    match method {
        Some(Method::Lightning) => "Lightning",
        Some(Method::Ark) => "Ark",
        None => "another method",
    }
}

/// `text` as an SVG QR code.
fn qr_svg(text: &str) -> Option<String> {
    let code = qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::M).ok()?;
    Some(
        code.render::<qrcode::render::svg::Color>()
            .min_dimensions(256, 256)
            .quiet_zone(true)
            .build(),
    )
}
