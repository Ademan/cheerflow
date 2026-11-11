//! What the page takes from the browser: its own address, the time from its
//! host, and Web Workers to mine proof of work in.

use cheerflow_payer::clock::Clock;
use cheerflow_payer::pow::Miner;
use dioxus::prelude::*;
use nostr_pow_worker::{PowPool, Progress, UnsignedEvent, WorkerUrls, default_worker_count};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;

const BOOTSTRAP: Asset = asset!("/assets/nostr-pow-worker/bootstrap.js");
const GLUE: Asset = asset!("/assets/nostr-pow-worker/nostr_pow_worker.js");
const WASM: Asset = asset!("/assets/nostr-pow-worker/nostr_pow_worker_bg.wasm");

/// The network the page is built for: `CHEERFLOW_NETWORK` at build time
/// (`bitcoin`, `signet`, `testnet`, `testnet4` or `regtest`), mainnet if
/// unset. A build setting, not a link parameter, so a link can't turn off
/// the test-network warning.
pub fn network() -> bitcoin::Network {
    match option_env!("CHEERFLOW_NETWORK") {
        Some(name) => name.parse().expect("CHEERFLOW_NETWORK names a network"),
        None => bitcoin::Network::Bitcoin,
    }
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

/// Copies `text` to the clipboard. `false` if the browser refused.
pub async fn copy(text: &str) -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let promise = window.navigator().clipboard().write_text(text);
    JsFuture::from(promise).await.is_ok()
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
