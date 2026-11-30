//! What the page takes from the browser: its own address, the time from its
//! host, and Web Workers to mine proof of work in.

use std::collections::BTreeMap;
use std::rc::Rc;

use cheerflow_payer::clock::Clock;
use cheerflow_payer::history::History;
use cheerflow_payer::pow::Miner;
use cheerflow_proto::currency::Currency;
use cheerflow_proto::reply::Quote;
use cheerflow_rates::{Http, Oracle, Source, Timing};
use dioxus::prelude::*;
use nostr::types::Timestamp;
use nostr_pow_worker::{PowPool, Progress, UnsignedEvent, WorkerUrls, default_worker_count};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;

const BOOTSTRAP: Asset = asset!("/assets/nostr-pow-worker/bootstrap.js");
const GLUE: Asset = asset!("/assets/nostr-pow-worker/nostr_pow_worker.js");
const WASM: Asset = asset!("/assets/nostr-pow-worker/nostr_pow_worker_bg.wasm");

/// The network the page is built for: `CHEERFLOW_NETWORK` at build time
/// (`bitcoin`, `signet`, `testnet`, `testnet4` or `regtest`), required and
/// checked by build.rs. A build setting, not a link parameter, so a link
/// can't turn off the test-network warning.
pub fn network() -> bitcoin::Network {
    env!("CHEERFLOW_NETWORK")
        .parse()
        .expect("build.rs checked CHEERFLOW_NETWORK")
}

/// The commit the page was built from: `CHEERFLOW_SOURCE` at build time,
/// set by the release build (`contrib/spa`); none for a development build.
/// Shown so a viewer can rebuild that commit and compare.
pub fn source() -> Option<&'static str> {
    option_env!("CHEERFLOW_SOURCE")
}

/// The page's own exchange rates (`cheerflow-spa.md` §3.10): fetched on
/// demand from the sources that allow pages to ask, and kept for 60 s.
#[derive(Clone)]
pub struct Rates(Option<Rc<Oracle<Http>>>);

impl Rates {
    pub fn new() -> Rates {
        let oracle = Http::new()
            .ok()
            .map(|http| Oracle::new(http, Source::browser_defaults(), Timing::default()));
        Rates(oracle.map(Rc::new))
    }

    /// Rates for those of `wanted` that a source priced; none if every
    /// source failed. A fetch takes at most a few seconds.
    pub async fn get(&self, wanted: &[Currency], now: Timestamp) -> BTreeMap<Currency, Quote> {
        match &self.0 {
            Some(oracle) => oracle.quotes(wanted, now.as_secs()).await,
            None => BTreeMap::new(),
        }
    }
}

/// The sites of the sources the page's rates come from: each one's host,
/// as a link's text, and address.
pub fn rate_sources() -> Vec<(String, String)> {
    Source::browser_defaults()
        .iter()
        .map(|source| {
            let url = source.homepage().to_owned();
            let host = url
                .trim_start_matches("https://")
                .trim_start_matches("www.");
            (host.to_owned(), url)
        })
        .collect()
}

/// The page's query string, e.g. `?e=naddr1…`.
pub fn query() -> String {
    web_sys::window()
        .and_then(|window| window.location().search().ok())
        .unwrap_or_default()
}

/// The local clock, in seconds.
pub fn local_secs() -> u64 {
    (js_sys::Date::now() / 1000.0) as u64
}

/// The clock corrected by the page host's `Date` header (a same-origin
/// request, so the header is readable). No correction if it fails.
pub async fn clock() -> Clock {
    let Some(window) = web_sys::window() else {
        return Clock::default();
    };
    let init = web_sys::RequestInit::new();
    init.set_method("HEAD");
    init.set_cache(web_sys::RequestCache::NoStore);
    let href = window.location().href().unwrap_or_default();
    let response = JsFuture::from(window.fetch_with_str_and_init(&href, &init)).await;
    let date = response
        .ok()
        .and_then(|response| response.dyn_into::<web_sys::Response>().ok())
        .and_then(|response| response.headers().get("date").ok().flatten());
    match date {
        Some(date) => Clock::from_date_header(&date, local_secs()),
        None => Clock::default(),
    }
}

/// The page's monotonic clock, in seconds: unaffected by changes to the
/// local clock.
pub fn monotonic_secs() -> f64 {
    web_sys::window()
        .and_then(|window| window.performance())
        .map_or(0.0, |performance| performance.now() / 1000.0)
}

/// Waits `ms` milliseconds.
pub async fn sleep(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        if let Some(window) = web_sys::window() {
            let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
        }
    });
    let _ = JsFuture::from(promise).await;
}

/// Copies `text` to the clipboard. `false` if the browser has no clipboard
/// for the page or refused.
///
/// The clipboard is undefined outside a secure context (a page over plain
/// http, other than from localhost), and calling into it then throws. A
/// throw passes through the page's wasm without finishing the task it's
/// in, after which Dioxus runs no more tasks (the countdown stopped), so it
/// is looked for first.
pub async fn copy(text: &str) -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let present = |object: &wasm_bindgen::JsValue, name: &str| {
        js_sys::Reflect::get(object, &name.into())
            .ok()
            .filter(|value| !value.is_undefined() && !value.is_null())
    };
    let Some(clipboard) = present(window.navigator().as_ref(), "clipboard") else {
        return false;
    };
    if present(&clipboard, "writeText").is_none() {
        return false;
    }
    let clipboard: web_sys::Clipboard = clipboard.unchecked_into();
    JsFuture::from(clipboard.write_text(text)).await.is_ok()
}

/// Where the payment history is kept in local storage.
const HISTORY_KEY: &str = "cheerflow.history";

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

/// The stored payment history; empty if there is none or storage is
/// unavailable (the page works without it).
pub fn load_history() -> History {
    local_storage()
        .and_then(|storage| storage.get_item(HISTORY_KEY).ok().flatten())
        .map(|json| History::from_json(&json))
        .unwrap_or_default()
}

/// Stores the history; silently does nothing if storage is unavailable or
/// full.
pub fn save_history(history: &History) {
    if let Some(storage) = local_storage() {
        let _ = storage.set_item(HISTORY_KEY, &history.to_json());
    }
}

/// Changes the history and stores it.
pub fn remember(mut history: Signal<History>, change: impl FnOnce(&mut History)) {
    change(&mut history.write());
    save_history(&history.read());
}

/// Asks the viewer to confirm. `false` if the browser won't ask.
pub fn confirm(message: &str) -> bool {
    web_sys::window()
        .and_then(|window| window.confirm_with_message(message).ok())
        .unwrap_or(false)
}

/// `json` as a `data:` URL, for a download link.
pub fn json_data_url(json: &str) -> String {
    let encoded: String = js_sys::encode_uri_component(json).into();
    format!("data:application/json;charset=utf-8,{encoded}")
}

/// Unix seconds as a local date and time.
pub fn local_time(secs: u64) -> String {
    date(secs)
        .to_locale_string("default", &wasm_bindgen::JsValue::UNDEFINED)
        .into()
}

/// Unix seconds as an ISO 8601 date and time in UTC, for a `time`
/// element's `datetime`.
pub fn iso_time(secs: u64) -> String {
    date(secs).to_iso_string().into()
}

fn date(secs: u64) -> js_sys::Date {
    js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(secs as f64 * 1000.0))
}

/// Mines in Web Workers, started on first use and kept for retries.
pub struct WorkerMiner {
    pool: Option<PowPool>,
    progress: Signal<Option<Progress>>,
}

impl WorkerMiner {
    /// Reports progress to `progress`.
    pub fn new(progress: Signal<Option<Progress>>) -> WorkerMiner {
        WorkerMiner {
            pool: None,
            progress,
        }
    }
}

impl Miner for WorkerMiner {
    async fn mine(
        &mut self,
        event: UnsignedEvent,
        bits: u8,
        clock: Clock,
    ) -> Result<UnsignedEvent, String> {
        if self.pool.is_none() {
            let urls = WorkerUrls {
                bootstrap: BOOTSTRAP.to_string(),
                glue: GLUE.to_string(),
                wasm: WASM.to_string(),
            };
            let pool = PowPool::new(&urls, default_worker_count()).map_err(|e| e.to_string())?;
            self.pool = Some(pool);
        }
        let pool = self.pool.as_mut().expect("just started");
        let mut progress = self.progress;
        let mined = pool
            .mine(event, bits, clock.offset, |p| progress.set(Some(p)))
            .await
            .map_err(|error| error.to_string());
        progress.set(None);
        mined
    }
}
