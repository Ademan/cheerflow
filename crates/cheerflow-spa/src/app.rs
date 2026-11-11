//! The page (`cheerflow-spa.md` §2.3), Phase D steps 1 to 5: resolve the
//! link, show the status, take the form, send the request and wait, check
//! the invoice and show the pay screen. Receipts and the payments list come
//! next (step 6).

use cheerflow_payer::clock::Clock;
use cheerflow_payer::form::{self, Precheck};
use cheerflow_payer::link::Link;
use cheerflow_payer::pay::{self, Countdown, Tab};
use cheerflow_payer::resolve::{self, LiveState, Resolved};
use cheerflow_payer::send::{self, Draft, GIVE_UP, Received, STILL_WAITING};
use cheerflow_payer::verify::{self, Checked};
use cheerflow_proto::amount::{Amount, Denomination};
use cheerflow_proto::endpoint::Endpoint;
use cheerflow_proto::method::Method;
use cheerflow_proto::receipt::{Acknowledgement, ReceiptStatus, Statement};
use cheerflow_proto::reply::{ErrorCode, ErrorReply, ReplyBody};
use dioxus::core::Task;
use dioxus::prelude::*;
use nostr_pow_worker::Progress;

use crate::browser::{self, WorkerMiner};

const STYLE: &str = "
body { font-family: system-ui, sans-serif; max-width: 32rem; margin: 2rem auto; padding: 0 1rem; }
label { display: block; margin-top: 1rem; }
input, textarea, select { font: inherit; width: 100%; box-sizing: border-box; }
.row { display: flex; gap: .5rem; } .row input { flex: 1; } .row select { width: auto; }
.notice { background: #fff4d6; padding: .5rem .75rem; border-radius: .25rem; }
.error { color: #a00; }
.strong { background: #fde2e2; color: #800; padding: .5rem .75rem; border-radius: .25rem; }
.test { background: #222; color: #fff; padding: .25rem .75rem; text-align: center; }
.count { font-size: .8rem; color: #666; text-align: right; }
code { word-break: break-all; }
button { font: inherit; margin-top: 1rem; padding: .5rem 1rem; }
.tabs { display: flex; flex-wrap: wrap; gap: .25rem; margin-top: 1rem; }
.tabs button { margin: 0; padding: .25rem .75rem; border: 1px solid #999; background: #fff; border-radius: .25rem; }
.tabs button.chosen { background: #222; color: #fff; }
.qr { display: block; width: 100%; max-width: 20rem; margin: 1rem auto; background: #fff; }
.qr svg { display: block; width: 100%; height: auto; }
.actions { display: flex; flex-wrap: wrap; gap: .5rem; align-items: center; }
.actions button { margin: 0; }
.small { font-size: .85rem; color: #555; }
";

#[component]
pub fn App() -> Element {
    let resolved = use_resource(|| async {
        let link = Link::parse(&browser::query()).map_err(|error| error.to_string())?;
        let clock = browser::clock().await;
        let resolved = resolve::resolve(&link, clock.current())
            .await
            .map_err(|error| error.to_string())?;
        Ok::<_, String>((link, clock, resolved))
    });
    let body = match &*resolved.read() {
        None => rsx! { p { "Finding the streamer…" } },
        Some(Err(error)) => rsx! { p { class: "error", "{error}" } },
        Some(Ok((link, clock, resolved))) => rsx! {
            Cheer { link: link.clone(), clock: *clock, resolved: resolved.clone() }
        },
    };
    let network = browser::network();
    rsx! {
        style { {STYLE} }
        if network != bitcoin::Network::Bitcoin {
            p { class: "test", "Test build: {network}. Payments here aren't real bitcoin." }
        }
        h1 { "Cheer" }
        {body}
    }
}

/// Where a request is.
#[derive(Clone, Debug, PartialEq)]
enum Phase {
    Form,
    Mining {
        bits: u8,
    },
    Sending,
    Waiting {
        still: bool,
    },
    GaveUp,
    Failed(String),
    Refused(ErrorReply),
    /// The invoice failed a check that makes it unusable.
    Unusable(String),
    /// A checked invoice, arrived at `arrived` on the page's monotonic
    /// clock.
    Invoiced {
        checked: Checked,
        arrived: f64,
    },
}

#[component]
fn Cheer(link: Link, clock: Clock, resolved: Resolved) -> Element {
    let endpoint = resolved.endpoint.clone();
    let currency = endpoint
        .currency
        .filter(|denomination| *denomination != Denomination::Btc);
    let mut denomination = use_signal(|| currency.unwrap_or(Denomination::Btc));
    let mut name = use_signal(String::new);
    let mut message = use_signal(String::new);
    let mut amount = use_signal(String::new);
    let mut problem = use_signal(|| None::<String>);
    let mut phase = use_signal(|| Phase::Form);
    let mut acknowledgements = use_signal(Vec::<Acknowledgement>::new);
    let progress = use_signal(|| None::<Progress>);
    let mut task = use_signal(|| None::<Task>);
    // The request before a "New invoice", still listening in case it was
    // paid just before its QR was withdrawn.
    let mut previous = use_signal(|| None::<Task>);
    let mut draft = use_signal(|| None::<Draft>);

    let methods = describe_methods(&endpoint.methods);
    let max_message = endpoint.max_len_message;
    let message_count = message.read().chars().count();

    let send_endpoint = endpoint.clone();
    let live_event = link.live_event().cloned();
    let submit = move |_| {
        let endpoint = send_endpoint.clone();
        let amount = match form::read_amount(&amount.read(), denomination()) {
            Ok(amount) => amount,
            Err(error) => return problem.set(Some(error.to_string())),
        };
        let (name, message) = match form::check_text(&endpoint, &name.read(), &message.read()) {
            Ok(text) => text,
            Err(error) => return problem.set(Some(error.to_string())),
        };
        if let Precheck::Outside(limit) = form::precheck(&endpoint, &amount, |_| None) {
            let limit = form::describe_limit(&limit);
            return problem.set(Some(format!("The streamer takes cheers of {limit}.")));
        }
        problem.set(None);
        // A new cheer replaces the last one, which may still be listening.
        for running in [task.take(), previous.take()].into_iter().flatten() {
            running.cancel();
        }
        acknowledgements.set(Vec::new());
        let new = Draft {
            amount,
            name,
            message,
            live_event: live_event.clone(),
        };
        draft.set(Some(new.clone()));
        let running = spawn(async move {
            run(endpoint, new, clock, phase, acknowledgements, progress).await;
        });
        task.set(Some(running));
    };
    let cancel = move |_| {
        for running in [task.take(), previous.take()].into_iter().flatten() {
            running.cancel();
        }
        phase.set(Phase::Form);
    };
    // The same cheer again, for a fresh invoice (§3.8).
    let again_endpoint = endpoint.clone();
    let new_invoice = move |_| {
        let Some(again) = draft() else { return };
        let endpoint = again_endpoint.clone();
        if let Some(older) = previous.take() {
            older.cancel();
        }
        previous.set(task.take());
        let running = spawn(async move {
            run(endpoint, again, clock, phase, acknowledgements, progress).await;
        });
        task.set(Some(running));
    };

    let busy = matches!(
        phase(),
        Phase::Mining { .. } | Phase::Sending | Phase::Waiting { .. }
    );
    rsx! {
        if !endpoint.description.is_empty() {
            p { "{endpoint.description}" }
        }
        if !resolved.accepting {
            p { class: "notice",
                "It looks like the streamer isn't accepting cheers right now. You can still try."
            }
        }
        if resolved.live == Some(LiveState::Ended) {
            p { class: "notice", "This stream has ended. You can still cheer." }
        }
        if endpoint.methods.is_empty() {
            p { class: "error", "This streamer takes no payment method this page knows." }
        } else {
            p { "{methods}" }
        }

        label { "Name (optional)"
            input {
                value: "{name}",
                disabled: busy,
                oninput: move |e| name.set(e.value()),
            }
        }
        label { "Message"
            textarea {
                rows: "3",
                value: "{message}",
                disabled: busy,
                oninput: move |e| message.set(e.value()),
            }
        }
        if let Some(max) = max_message {
            p { class: "count", "{message_count}/{max}" }
        }
        label { "Amount" }
        div { class: "row",
            input {
                inputmode: "decimal",
                value: "{amount}",
                disabled: busy,
                oninput: move |e| amount.set(e.value()),
            }
            select {
                disabled: busy,
                onchange: move |e| {
                    if let Ok(chosen) = Denomination::parse(&e.value()) {
                        denomination.set(chosen);
                    }
                },
                if let Some(currency) = currency {
                    option {
                        value: "{currency.code()}",
                        selected: denomination() == currency,
                        "{currency.code()}"
                    }
                }
                option { value: "BTC", selected: denomination() == Denomination::Btc, "sats" }
            }
        }
        if let Some(problem) = problem() {
            p { class: "error", "{problem}" }
        }
        if busy {
            button { onclick: cancel, "Cancel" }
        } else {
            button { onclick: submit, "Cheer" }
        }

        if let Phase::Invoiced { checked, arrived } = phase() {
            Pay {
                checked,
                arrived,
                requested: draft().map(|draft| draft.amount),
                ark_advice: pay::ark_advice(&endpoint),
                clock,
                on_new_invoice: new_invoice,
            }
        } else {
            Status {
                phase: phase(),
                rate: progress().map_or(0.0, |p| p.hashes_per_sec() / 1000.0),
                endpoint_limits: limits_text(&endpoint),
            }
        }
        for ack in acknowledgements() {
            Payment { ack }
        }
    }
}

/// Sends the request, mining when the endpoint or the service asks, and
/// waits for the reply, then for acknowledgements.
async fn run(
    endpoint: Endpoint,
    draft: Draft,
    clock: Clock,
    mut phase: Signal<Phase>,
    mut acknowledgements: Signal<Vec<Acknowledgement>>,
    progress: Signal<Option<Progress>>,
) {
    let mut miner = WorkerMiner::new(progress);
    let mut bits = None;
    loop {
        let wanted = bits.max(endpoint.pow).unwrap_or(0);
        phase.set(if wanted > 0 {
            Phase::Mining { bits: wanted }
        } else {
            Phase::Sending
        });
        let mut pending = match send::send(&endpoint, &draft, clock, bits, &mut miner).await {
            Ok(pending) => pending,
            Err(error) => return phase.set(Phase::Failed(error.to_string())),
        };
        phase.set(Phase::Waiting { still: false });
        let mut reply = next_reply(&mut pending, STILL_WAITING).await;
        if reply.is_none() {
            phase.set(Phase::Waiting { still: true });
            reply = next_reply(&mut pending, GIVE_UP - STILL_WAITING).await;
        }
        let Some(reply) = reply else {
            pending.close().await;
            return phase.set(Phase::GaveUp);
        };
        match reply.body {
            ReplyBody::Error(ErrorReply {
                code: ErrorCode::PowRequired(asked),
                ..
            }) => {
                pending.close().await;
                // A reply must say how much; if it doesn't, ask for more
                // than was sent.
                bits = Some(asked.unwrap_or(wanted.saturating_add(4).max(8)));
            }
            ReplyBody::Error(error) => {
                pending.close().await;
                return phase.set(Phase::Refused(error));
            }
            ReplyBody::Invoice(invoice) => {
                // The page's own rates come with step 7.
                let checked = verify::check(
                    invoice,
                    reply.created_at,
                    &draft.amount,
                    &endpoint,
                    browser::network(),
                    |_| None,
                );
                match checked {
                    Ok(checked) => phase.set(Phase::Invoiced {
                        checked,
                        arrived: browser::monotonic_secs(),
                    }),
                    Err(unusable) => {
                        pending.close().await;
                        return phase.set(Phase::Unusable(unusable.to_string()));
                    }
                }
                // Acknowledgements, while the page is open (§3.9).
                loop {
                    if let Some(Received::Acknowledgement(ack)) =
                        pending.next(std::time::Duration::from_secs(3600)).await
                    {
                        acknowledgements.write().push(ack);
                    }
                }
            }
        }
    }
}

/// The next reply within `wait`, passing over acknowledgements that come
/// first.
async fn next_reply(
    pending: &mut send::Pending,
    wait: std::time::Duration,
) -> Option<cheerflow_proto::reply::Reply> {
    match pending.next(wait).await? {
        Received::Reply(reply) => Some(reply),
        Received::Acknowledgement(_) => Box::pin(next_reply(pending, wait)).await,
    }
}

#[component]
fn Status(phase: Phase, rate: f64, endpoint_limits: String) -> Element {
    match phase {
        Phase::Form => rsx! {},
        Phase::Mining { bits } => rsx! {
            p { "Working for the streamer's spam protection ({bits} bits, {rate:.0} kH/s)…" }
        },
        Phase::Sending => rsx! { p { "Sending…" } },
        Phase::Waiting { still: false } => rsx! { p { "Waiting for the streamer…" } },
        Phase::Waiting { still: true } => rsx! { p { "Still waiting…" } },
        Phase::GaveUp => rsx! {
            p { class: "error",
                "The streamer may not be accepting cheers right now. Try again in a moment."
            }
        },
        Phase::Failed(error) | Phase::Unusable(error) => rsx! { p { class: "error", "{error}" } },
        Phase::Refused(error) => {
            let text = match &error.code {
                ErrorCode::Busy => match error.retry_after {
                    Some(seconds) => format!("The streamer is busy; try again in {seconds} s."),
                    None => "The streamer is busy; try again shortly.".to_owned(),
                },
                ErrorCode::AmountOutOfRange => {
                    format!("The amount is outside what the streamer takes. {endpoint_limits}")
                }
                ErrorCode::UnsupportedCurrency(codes) => {
                    let codes: Vec<&str> = codes.iter().map(Denomination::code).collect();
                    format!("The streamer takes: {}.", codes.join(", "))
                }
                ErrorCode::PowRequired(_) => "The streamer asked for more work.".to_owned(),
                ErrorCode::Invalid | ErrorCode::Unknown(_) => {
                    format!("The streamer refused the cheer: {}", error.message)
                }
            };
            rsx! { p { class: "error", "{text}" } }
        }
        // Shown by `Pay`.
        Phase::Invoiced { .. } => rsx! {},
    }
}

/// The pay screen (§3.8): a tab per way to pay, each with its QR, copy
/// button and "open in wallet" link; the QR is withdrawn 30 s before the
/// invoice expires, with a "New invoice" in its place.
#[component]
fn Pay(
    checked: Checked,
    arrived: f64,
    requested: Option<Amount>,
    ark_advice: Option<String>,
    clock: Clock,
    on_new_invoice: EventHandler<()>,
) -> Element {
    let tabs = pay::tabs(&checked);
    let mut chosen = use_signal(|| None::<Tab>);
    let mut copied = use_signal(|| None::<Tab>);
    let mut now = use_signal(browser::monotonic_secs);
    use_future(move || async move {
        loop {
            browser::sleep(1000).await;
            now.set(browser::monotonic_secs());
        }
    });

    let tab = chosen()
        .filter(|tab| tabs.contains(tab))
        .or(tabs.first().copied());
    let destination = tab.and_then(|tab| pay::destination(&checked, tab));
    let countdown = Countdown::new(&checked, arrived);
    let payable = countdown.payable(now());
    let sats = form::describe_amount(&Amount::Btc(checked.invoice.amount));
    let in_currency = requested
        .filter(|amount| matches!(amount, Amount::Fiat(_)))
        .map(|amount| form::describe_amount(&amount));
    let quote = in_currency.as_ref().and_then(|_| {
        let currency = match requested? {
            Amount::Fiat(fiat) => fiat.currency(),
            Amount::Btc(_) => return None,
        };
        let quote = checked
            .invoice
            .quotes
            .iter()
            .find(|q| q.currency == currency)?;
        Some(pay::describe_quote(quote, clock.current()))
    });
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

    rsx! {
        h2 { "Pay {sats}" }
        if let Some(in_currency) = in_currency {
            p { "That's {in_currency}." }
        }
        if let Some(quote) = quote {
            p { class: "small", "Streamer's rate: {quote}" }
        }
        for warning in checked.warnings.iter() {
            p { class: if warning.is_strong() { "strong" } else { "notice" }, "{warning.text()}" }
        }
        if !payable {
            p { class: "notice", "This invoice is about to expire. Get a new one to pay." }
            button { onclick: move |_| on_new_invoice.call(()), "New invoice" }
        } else if let (Some(tab), Some(destination)) = (tab, destination) {
            if tabs.len() > 1 {
                div { class: "tabs",
                    for each in tabs.iter().copied() {
                        button {
                            class: if each == tab { "chosen" },
                            onclick: move |_| chosen.set(Some(each)),
                            "{each.label(&checked)}"
                        }
                    }
                }
            }
            if let Some(svg) = qr {
                div { class: "qr", dangerous_inner_html: "{svg}" }
            }
            p { class: "small", "Time left to pay: {countdown.describe(now())}" }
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
                            if browser::copy(&text).await {
                                copied.set(Some(tab));
                            }
                        });
                    },
                    "Copy"
                }
                a { href: "{destination.open}", "Open in wallet" }
                if copied() == Some(tab) {
                    span { class: "small", "Copied." }
                }
            }
        }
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

#[component]
fn Payment(ack: Acknowledgement) -> Element {
    let total = form::describe_amount(&cheerflow_proto::amount::Amount::Btc(ack.total()));
    // Receipts are checked properly with the payments list (step 6).
    let status = match &ack.statement {
        Statement::Status(status) => Some(*status),
        Statement::Receipt(_) => ack.receipt().and_then(Result::ok).map(|r| r.status),
    };
    let status = match status {
        Some(ReceiptStatus::Accepted) => "Received, thank you!",
        Some(ReceiptStatus::BelowMin) => {
            "Received, but below the minimum: your name and message won't be shown unless the rest arrives."
        }
        None => "Received.",
    };
    rsx! { p { "{status} ({total} so far)" } }
}

fn describe_methods(methods: &[Method]) -> String {
    match (
        methods.contains(&Method::Lightning),
        methods.contains(&Method::Ark),
    ) {
        (true, true) => "Pay with Lightning or Ark.",
        (true, false) => "Pay with Lightning.",
        (false, true) => "Pay with Ark.",
        (false, false) => "",
    }
    .to_owned()
}

fn limits_text(endpoint: &Endpoint) -> String {
    let limits: Vec<String> = endpoint.limits.iter().map(form::describe_limit).collect();
    if limits.is_empty() {
        String::new()
    } else {
        format!("It takes cheers of {}.", limits.join(", "))
    }
}
