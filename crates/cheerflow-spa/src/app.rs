//! The page (`cheerflow-spa.md` §2.3), Phase D steps 1 to 7: resolve the
//! link, show the status and keep it current (§3.2.1), take the form and
//! check it with the page's own rates (§3.10), send the request and wait,
//! check the invoice, show the pay screen and what has been received, and
//! keep the payment history.

use cheerflow_payer::clock::Clock;
use cheerflow_payer::form::{self, Precheck};
use cheerflow_payer::history::{Entry, History};
use cheerflow_payer::link::Link;
use cheerflow_payer::outcome::{self, Outcome};
use cheerflow_payer::pay;
use cheerflow_payer::resolve::{self, LiveState, Resolved};
use cheerflow_payer::send::{self, Draft, GIVE_UP, Received, STILL_WAITING};
use cheerflow_payer::verify::{self, Checked};
use cheerflow_payer::watch::Watch;
use cheerflow_proto::amount::Denomination;
use cheerflow_proto::currency::Currency;
use cheerflow_proto::endpoint::Endpoint;
use cheerflow_proto::method::Method;
use cheerflow_proto::receipt::Acknowledgement;
use cheerflow_proto::reply::{ErrorCode, ErrorReply, Quote, ReplyBody};
use dioxus::core::Task;
use dioxus::prelude::*;
use nostr::event::Event;
use nostr::types::Timestamp;
use nostr_pow_worker::Progress;

use crate::browser::{self, Rates, WorkerMiner};
use crate::history_view::HistoryView;
use crate::pay_view::{Pay, Received as ReceivedView};

const STYLE: &str = "
body { font-family: var(--cf-font); background: var(--cf-bg); color: var(--cf-text); line-height: 1.5; max-width: 32rem; margin: 2rem auto; padding: 0 1rem; }
h1, h2 { line-height: 1.2; letter-spacing: -.02em; }
h1 { overflow-wrap: anywhere; }
a, summary, button.link { color: var(--cf-primary); }
:focus-visible { outline: 2px solid var(--cf-primary); outline-offset: 2px; }
label { display: block; margin-top: 1rem; }
input, textarea, select { font: inherit; width: 100%; box-sizing: border-box; color: var(--cf-text); background: var(--cf-surface); border: 1px solid var(--cf-border-strong); border-radius: .375rem; padding: .375rem .5rem; }
.row { display: flex; gap: .5rem; } .row input { flex: 1; } .row select { width: auto; }
.notice, .strong, .thanks { background: var(--cf-surface); border: 1px solid var(--cf-border); border-radius: .5rem; padding: .5rem .75rem; }
.strong { border-left: .25rem solid var(--cf-warning); }
.thanks { border-left: .25rem solid var(--cf-secondary); color: var(--cf-secondary); }
.error { color: var(--cf-danger); }
.test { background: var(--cf-warning); color: var(--cf-bg); padding: .25rem .75rem; text-align: center; }
.count { display: block; font-size: .8rem; color: var(--cf-muted); text-align: right; }
code { word-break: break-all; }
button { font: inherit; font-weight: 600; margin-top: 1rem; padding: .5rem 1rem; color: var(--cf-text); background: var(--cf-surface); border: 1px solid var(--cf-border-strong); border-radius: .375rem; cursor: pointer; }
button:hover { background: var(--cf-raised); }
button.primary { background: var(--cf-primary); color: var(--cf-on-primary); border-color: transparent; }
button.primary:hover { filter: brightness(1.08); }
.tabs { display: flex; flex-wrap: wrap; gap: .25rem; margin-top: 1rem; }
.tabs button { margin: 0; padding: .25rem .75rem; }
.tabs button.chosen { background: var(--cf-primary); color: var(--cf-on-primary); border-color: transparent; }
/* QR codes stay dark on white, whatever the theme, for scanners. */
.qr { display: block; width: 100%; max-width: 20rem; margin: 1rem auto; background: #fff; border-radius: .5rem; overflow: hidden; }
.qr svg { display: block; width: 100%; height: auto; }
.actions { display: flex; flex-wrap: wrap; gap: .5rem; align-items: center; }
.actions button { margin: 0; }
.small { font-size: .85rem; color: var(--cf-muted); }
.payments { margin: .25rem 0; padding-left: 1.25rem; }
.history { list-style: none; margin: 0; padding: 0; }
.entry { border-top: 1px solid var(--cf-border); padding: .25rem 0; }
.entry .details { padding: 0 0 .5rem .75rem; }
button.link { background: none; border: none; padding: .25rem 0; margin: 0; text-align: left; font-weight: inherit; }
.fields { display: grid; grid-template-columns: auto 1fr; gap: .25rem .75rem; }
.fields dt { color: var(--cf-muted); } .fields dd { margin: 0; overflow-wrap: anywhere; }
.strong strong { font-weight: inherit; }
summary { margin-top: 1rem; cursor: pointer; }
.entry summary { margin: 0; padding: .25rem 0; }
";

#[component]
pub fn App() -> Element {
    // The payment history, shared by the cheer and the history list. Reply
    // keys past their time go as the page loads.
    use_context_provider(|| {
        let mut history = browser::load_history();
        if history.forget_old_keys(Timestamp::now()) {
            browser::save_history(&history);
        }
        Signal::new(history)
    });
    use_context_provider(Rates::new);
    let resolved = use_resource(|| async {
        let link = Link::parse(&browser::query()).map_err(|error| error.to_string())?;
        let clock = browser::clock().await;
        let resolved = resolve::resolve(&link, clock.current())
            .await
            .map_err(|error| error.to_string())?;
        Ok::<_, String>((link, clock, resolved))
    });
    // The heading names the streamer once their profile is known, so the
    // resolved link's view draws it.
    let body = match &*resolved.read() {
        None => rsx! {
            h1 { "Cheer" }
            p { "Finding the streamer…" }
        },
        Some(Err(error)) => rsx! {
            h1 { "Cheer" }
            p { class: "error", role: "alert", "{error}" }
        },
        Some(Ok((link, clock, resolved))) => rsx! {
            Cheer { link: link.clone(), clock: *clock, resolved: resolved.clone() }
        },
    };
    let network = browser::network();
    rsx! {
        style { {cheerflow_theme::CSS} }
        style { {STYLE} }
        if network != bitcoin::Network::Bitcoin {
            p { class: "test", "Test build: {network}. Payments here aren't real bitcoin." }
        }
        main {
            {body}
            HistoryView {}
        }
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
        /// The request id, hex.
        request: String,
        /// The page's own rates for the invoice's quotes, where it got them.
        own_rates: Vec<Quote>,
    },
}

#[component]
fn Cheer(link: Link, clock: Clock, resolved: Resolved) -> Element {
    // What the link resolves to now: watched for as long as the page is
    // open (§3.2.1). The watch also wakes when a status or the endpoint
    // expires, so what's shown is rechecked then.
    let mut current = use_signal(|| resolved.clone());
    let watch_link = link.clone();
    use_future(move || {
        let link = watch_link.clone();
        let start = current.peek().clone();
        async move {
            let mut watch = Watch::start(&link, start).await;
            loop {
                let now = watch.changed(clock).await.clone();
                current.set(now);
            }
        }
    });
    let resolved = current();
    let now = clock.current();
    let endpoint = resolved.endpoint.clone();
    let event = resolved.event.clone();
    let expired = endpoint.is_expired(now);
    // The endpoint the cheer in progress was sent with: its new invoices,
    // its checks and its pay screen keep to it, whatever arrives since.
    let mut sent = use_signal(|| None::<(Endpoint, Event)>);
    let history = use_context::<Signal<History>>();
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
    let rates = use_context::<Rates>();
    // Fetching rates for the checks before sending.
    let mut checking = use_signal(|| false);

    let methods = describe_methods(&endpoint.methods);
    let max_message = endpoint.max_len_message;
    let message_count = message.read().chars().count();

    let send_endpoint = endpoint.clone();
    let send_event = event.clone();
    let live_event = link.live_event().cloned();
    let submit_rates = rates.clone();
    let submit = move |_| {
        let endpoint = send_endpoint.clone();
        let event = send_event.clone();
        let amount = match form::read_amount(&amount.read(), denomination()) {
            Ok(amount) => amount,
            Err(error) => return problem.set(Some(error.to_string())),
        };
        let (name, message) = match form::check_text(&endpoint, &name.read(), &message.read()) {
            Ok(text) => text,
            Err(error) => return problem.set(Some(error.to_string())),
        };
        problem.set(None);
        checking.set(true);
        let rates = submit_rates.clone();
        let live_event = live_event.clone();
        spawn(async move {
            // Usually already fetched, as the amount was typed.
            let wanted = form::rates_wanted(&endpoint, amount.denomination());
            let own = rates.get(&wanted, clock.current()).await;
            checking.set(false);
            let rate_for = |currency: Currency| own.get(&currency).map(|quote| quote.rate);
            if let Precheck::Outside(limit) = form::precheck(&endpoint, &amount, rate_for) {
                let limit = form::describe_limit(&limit);
                return problem.set(Some(format!("The streamer takes cheers of {limit}.")));
            }
            if form::is_large(&amount, rate_for) {
                let asked = form::describe_amount(&amount);
                let large = format!(
                    "That's more than about {} USD. Cheer {asked}?",
                    form::LARGE_USD
                );
                if !browser::confirm(&large) {
                    return;
                }
            }
            // A part-paid cheer is given up only knowingly.
            if !part_paid(&acknowledgements.read()).is_empty() {
                if !browser::confirm(ABANDON) {
                    return;
                }
                mark_abandoned(history, &acknowledgements.read());
            }
            // A new cheer replaces the last one, which may still be
            // listening.
            for running in [task.take(), previous.take()].into_iter().flatten() {
                running.cancel();
            }
            acknowledgements.set(Vec::new());
            let new = Draft {
                amount,
                name,
                message,
                live_event,
            };
            draft.set(Some(new.clone()));
            sent.set(Some((endpoint.clone(), event.clone())));
            let running = spawn(async move {
                let signals = Signals {
                    phase,
                    acknowledgements,
                    progress,
                    history,
                };
                run(endpoint, event, new, clock, rates, signals).await;
            });
            task.set(Some(running));
        });
    };
    // Fetches the rates the checks may need while the amount is typed, so
    // sending needn't wait for them.
    let prefetch_endpoint = endpoint.clone();
    let prefetch_rates = rates.clone();
    let prefetch = move |_| {
        let wanted = form::rates_wanted(&prefetch_endpoint, denomination());
        let rates = prefetch_rates.clone();
        spawn(async move {
            rates.get(&wanted, clock.current()).await;
        });
    };
    let cancel = move |_| {
        for running in [task.take(), previous.take()].into_iter().flatten() {
            running.cancel();
        }
        phase.set(Phase::Form);
    };
    // Gives up on a part-paid cheer (§3.9): back to the form, and its
    // history entry marked, so nothing prompts for a top-up.
    let abandon = move |_| {
        if !browser::confirm(ABANDON) {
            return;
        }
        mark_abandoned(history, &acknowledgements.read());
        for running in [task.take(), previous.take()].into_iter().flatten() {
            running.cancel();
        }
        acknowledgements.set(Vec::new());
        phase.set(Phase::Form);
    };
    // The same cheer again, for a fresh invoice (§3.8), to the endpoint it
    // was first sent with.
    let new_invoice_rates = rates.clone();
    let new_invoice = move |_| {
        let (Some(again), Some((endpoint, event))) = (draft(), sent()) else {
            return;
        };
        if let Some(older) = previous.take() {
            older.cancel();
        }
        let rates = new_invoice_rates.clone();
        previous.set(task.take());
        let running = spawn(async move {
            let signals = Signals {
                phase,
                acknowledgements,
                progress,
                history,
            };
            run(endpoint, event, again, clock, rates, signals).await;
        });
        task.set(Some(running));
    };

    let busy = matches!(
        phase(),
        Phase::Mining { .. } | Phase::Sending | Phase::Waiting { .. }
    );
    let sent_endpoint = sent().map_or_else(|| endpoint.clone(), |(endpoint, _)| endpoint);
    rsx! {
        // From the streamer's profile (§3.1 item 8): plain text, kept current.
        match resolved.streamer_name() {
            Some(name) => rsx! { h1 { "Cheer for {name}" } },
            None => rsx! { h1 { "Cheer" } },
        }
        if !endpoint.description.is_empty() {
            p { "{endpoint.description}" }
        }
        // Always there, so screen readers announce the notices as they
        // come and go.
        div { role: "status",
            if expired {
                p { class: "error", "This cheer link has expired." }
            } else if !resolved.accepting(now) {
                p { class: "notice",
                    "It looks like the streamer isn't accepting cheers right now. You can still try."
                }
            }
            if resolved.live_state() == Some(LiveState::Ended) {
                p { class: "notice", "This stream has ended. You can still cheer." }
            }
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
                id: "message",
                rows: "3",
                value: "{message}",
                disabled: busy,
                oninput: move |e| message.set(e.value()),
            }
        }
        if let Some(max) = max_message {
            // Not announced as it changes: it would speak at every key.
            output { class: "count", "for": "message", aria_live: "off", "{message_count}/{max}" }
        }
        label { r#for: "amount", "Amount" }
        div { class: "row",
            input {
                id: "amount",
                inputmode: "decimal",
                value: "{amount}",
                disabled: busy,
                onfocus: prefetch,
                oninput: move |e| amount.set(e.value()),
            }
            select {
                aria_label: "Currency",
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
                // Chosen before a newer endpoint changed its currency: kept,
                // and shown, rather than silently swapped.
                if denomination() != Denomination::Btc && Some(denomination()) != currency {
                    option { value: "{denomination().code()}", selected: true, "{denomination().code()}" }
                }
            }
        }
        if let Some(problem) = problem() {
            p { class: "error", role: "alert", "{problem}" }
        }
        if busy {
            button { onclick: cancel, "Cancel" }
        } else if !expired {
            button { class: "primary", disabled: checking(), onclick: submit, "Cheer" }
        }

        // Always there, so screen readers announce the changes in it.
        div { role: "status",
            Status {
                phase: phase(),
                rate: progress().map_or(0.0, |p| p.hashes_per_sec() / 1000.0),
                endpoint_limits: limits_text(&sent_endpoint),
            }
        }
        if let Phase::Invoiced { checked, arrived, request, own_rates } = phase() {
            Invoiced {
                checked,
                arrived,
                request,
                own_rates,
                acknowledgements: acknowledgements(),
                requested: draft().map(|draft| draft.amount),
                ark_advice: pay::ark_advice(&sent_endpoint),
                endpoint: sent_endpoint.clone(),
                clock,
                on_new_invoice: new_invoice,
                on_abandon: abandon,
            }
        }
    }
}

/// What a running request updates.
#[derive(Clone, Copy)]
struct Signals {
    phase: Signal<Phase>,
    /// Every acknowledgement for this cheer's requests.
    acknowledgements: Signal<Vec<Acknowledgement>>,
    progress: Signal<Option<Progress>>,
    history: Signal<History>,
}

/// Sends the request, mining when the endpoint or the service asks, and
/// waits for the reply, then for acknowledgements. An invoice and each
/// acknowledgement go into the history as they come.
async fn run(
    endpoint: Endpoint,
    event: Event,
    draft: Draft,
    clock: Clock,
    rates: Rates,
    signals: Signals,
) {
    let Signals {
        mut phase,
        mut acknowledgements,
        progress,
        history,
    } = signals;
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
        match reply.body.clone() {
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
                let quoted: Vec<Currency> =
                    invoice.quotes.iter().map(|quote| quote.currency).collect();
                let own = rates.get(&quoted, clock.current()).await;
                let checked = verify::check(
                    invoice,
                    reply.created_at,
                    &draft.amount,
                    &endpoint,
                    browser::network(),
                    |currency| own.get(&currency).map(|quote| quote.rate),
                );
                let request = pending.request.to_hex();
                match checked {
                    Ok(checked) => phase.set(Phase::Invoiced {
                        checked,
                        arrived: browser::monotonic_secs(),
                        request: request.clone(),
                        own_rates: own.into_values().collect(),
                    }),
                    Err(unusable) => {
                        pending.close().await;
                        return phase.set(Phase::Unusable(unusable.to_string()));
                    }
                }
                let mut entry = Entry::new(pending.request, &event, &draft, clock.current());
                entry.set_invoice(&reply, pending.reply_keys());
                browser::remember(history, |history| history.put(entry));
                // Acknowledgements, while the page is open (§3.9).
                loop {
                    if let Some(Received::Acknowledgement(ack)) =
                        pending.next(std::time::Duration::from_secs(3600)).await
                    {
                        browser::remember(history, |history| {
                            if let Some(entry) = history.get_mut(&request) {
                                entry.add_acknowledgement(&ack);
                            }
                        });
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

/// An invoice for the cheer being made: what has been received for it
/// (and for the request it replaced, if any), then what may still be paid.
#[component]
fn Invoiced(
    checked: Checked,
    arrived: f64,
    request: String,
    own_rates: Vec<Quote>,
    acknowledgements: Vec<Acknowledgement>,
    requested: Option<cheerflow_proto::amount::Amount>,
    ark_advice: Option<String>,
    endpoint: Endpoint,
    clock: Clock,
    on_new_invoice: EventHandler<()>,
    on_abandon: EventHandler<()>,
) -> Element {
    // Acknowledgements by request, this invoice's first.
    let mut requests: Vec<String> = vec![request.clone()];
    for ack in &acknowledgements {
        let id = ack.request.to_hex();
        if !requests.contains(&id) {
            requests.push(id);
        }
    }
    let outcomes: Vec<(String, Option<Outcome>)> = requests
        .into_iter()
        .map(|id| {
            let acks: Vec<Acknowledgement> = acknowledgements
                .iter()
                .filter(|ack| ack.request.to_hex() == id)
                .cloned()
                .collect();
            (id, Outcome::of(&acks))
        })
        .collect();
    let outcome = outcomes[0].1.clone();
    let earlier_accepted = outcomes[1..]
        .iter()
        .any(|(_, outcome)| outcome.as_ref().is_some_and(Outcome::accepted));
    let payable = outcome::payable(&checked, outcome.as_ref(), &endpoint);
    let amount = checked.invoice.amount;
    let can_abandon = outcome
        .as_ref()
        .is_some_and(|outcome| !outcome.accepted() && !outcome.payments.is_empty());
    rsx! {
        for (id, earlier) in outcomes[1..].iter().cloned() {
            if let Some(earlier) = earlier {
                ReceivedView {
                    key: "{id}",
                    outcome: earlier,
                    // The earlier invoice was for the same cheer, so the
                    // same amount.
                    amount,
                    label: Some("For your earlier invoice:".to_owned()),
                }
            }
        }
        if let Some(outcome) = outcome.clone() {
            ReceivedView { outcome, amount, label: None }
        }
        if earlier_accepted && !outcome.as_ref().is_some_and(Outcome::accepted) {
            p { class: "notice",
                "Your earlier invoice was paid and the cheer accepted, so this one is hidden. Send a new cheer to cheer again."
            }
        } else if !outcome.as_ref().is_some_and(Outcome::accepted) {
            Pay {
                payable,
                arrived: Some(arrived),
                requested,
                own_rates,
                ark_advice,
                clock,
                on_new_invoice: Some(on_new_invoice),
            }
        }
        if can_abandon {
            div { class: "actions",
                button { onclick: move |_| on_abandon.call(()), "Abandon this cheer" }
                span { class: "small", "To start again, without topping this one up." }
            }
        }
    }
}

const ABANDON: &str = "Abandon your part-paid cheer? What you've paid stays with the streamer, \
                       but your name and message won't be shown unless the rest arrives.";

/// The requests in `acknowledgements` with something received but not
/// accepted.
fn part_paid(acknowledgements: &[Acknowledgement]) -> Vec<String> {
    let mut requests: Vec<String> = Vec::new();
    for ack in acknowledgements {
        let id = ack.request.to_hex();
        if !requests.contains(&id) {
            requests.push(id);
        }
    }
    requests.retain(|id| {
        let acks: Vec<Acknowledgement> = acknowledgements
            .iter()
            .filter(|ack| ack.request.to_hex() == *id)
            .cloned()
            .collect();
        Outcome::of(&acks)
            .is_some_and(|outcome| !outcome.accepted() && !outcome.payments.is_empty())
    });
    requests
}

/// Marks the part-paid requests in `acknowledgements` abandoned in the
/// history.
fn mark_abandoned(history: Signal<History>, acknowledgements: &[Acknowledgement]) {
    let requests = part_paid(acknowledgements);
    browser::remember(history, |history| {
        for request in &requests {
            if let Some(entry) = history.get_mut(request) {
                entry.abandoned = true;
            }
        }
    });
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
