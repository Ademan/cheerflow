//! Spike A4: times proof-of-work mining on an event the size of a request
//! wrap. Temporary.

use dioxus::prelude::*;
use nostr_pow_worker::{
    PowError, PowPool, UnsignedEvent, WorkerUrls, default_worker_count, leading_zero_bits,
};

const BOOTSTRAP: Asset = asset!("/assets/nostr-pow-worker/bootstrap.js");
const GLUE: Asset = asset!("/assets/nostr-pow-worker/nostr_pow_worker.js");
const WASM: Asset = asset!("/assets/nostr-pow-worker/nostr_pow_worker_bg.wasm");

/// Roughly the length of a request wrap's content (a NIP-44 encrypted seal).
const CONTENT_LEN: usize = 1_800;

const PUBKEY: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

#[component]
pub fn PowBench() -> Element {
    let mut difficulty = use_signal(|| 16u8);
    let mut workers = use_signal(default_worker_count);
    let mut running = use_signal(|| false);
    let mut status = use_signal(String::new);

    let run = move |_| {
        running.set(true);
        spawn(async move {
            let result = bench(difficulty(), workers(), status).await;
            status.set(result.unwrap_or_else(|error| format!("Failed: {error}")));
            running.set(false);
        });
    };

    rsx! {
        h2 { "Proof-of-work benchmark" }
        p { "Mines a kind 21059 event with {CONTENT_LEN} characters of content." }
        label {
            "Difficulty (bits) "
            input {
                r#type: "number",
                min: "1",
                max: "40",
                value: "{difficulty}",
                oninput: move |e| {
                    if let Ok(bits) = e.value().parse() {
                        difficulty.set(bits);
                    }
                },
            }
        }
        label {
            " Workers "
            input {
                r#type: "number",
                min: "1",
                max: "64",
                value: "{workers}",
                oninput: move |e| {
                    if let Ok(count) = e.value().parse() {
                        workers.set(count);
                    }
                },
            }
        }
        button { disabled: running(), onclick: run, "Mine" }
        p { "{status}" }
    }
}

async fn bench(
    difficulty: u8,
    workers: usize,
    mut status: Signal<String>,
) -> Result<String, PowError> {
    let urls = WorkerUrls {
        bootstrap: BOOTSTRAP.to_string(),
        glue: GLUE.to_string(),
        wasm: WASM.to_string(),
    };
    let event = UnsignedEvent {
        pubkey: PUBKEY.to_owned(),
        created_at: 0,
        kind: 21059,
        tags: vec![vec!["p".to_owned(), PUBKEY.to_owned()]],
        content: "A".repeat(CONTENT_LEN),
    };

    status.set("Starting workers…".to_owned());
    let mut pool = PowPool::new(&urls, workers)?;
    let mut last = None;
    let started = js_sys::Date::now();
    let mined = pool
        .mine(event, difficulty, 0, |progress| {
            last = Some(progress);
            status.set(format!(
                "{} tries, {:.0} kH/s",
                progress.tries,
                progress.hashes_per_sec() / 1000.0
            ));
        })
        .await?;
    let seconds = (js_sys::Date::now() - started) / 1000.0;

    let rate = last.map_or(0.0, |progress| progress.hashes_per_sec() / 1000.0);
    Ok(format!(
        "Found {} bits in {seconds:.1} s with {} workers, including start-up (about {rate:.0} kH/s). created_at {}.",
        leading_zero_bits(&mined.id()),
        pool.worker_count(),
        mined.created_at,
    ))
}
