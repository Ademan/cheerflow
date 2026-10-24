//! Mines NIP-13 proof of work with [`nostr_pow`] in Web Workers.
//!
//! The crate has two halves:
//!
//! - the worker module, built with the `worker` feature by wasm-pack
//!   (`--target web`) and started by `js/bootstrap.js`;
//! - [`PowPool`], used on the page's main thread to start workers and split
//!   mining jobs between them.
//!
//! The page serves three files: `js/bootstrap.js`, and the glue script and wasm
//! binary from the worker build. Their URLs go in [`WorkerUrls`], so the page
//! can serve them under hashed names.

mod pool;
#[cfg(feature = "worker")]
mod worker;

use serde::{Deserialize, Serialize};

pub use nostr_pow::{UnsignedEvent, leading_zero_bits};
pub use pool::{PowError, PowPool, Progress, WorkerUrls, default_worker_count};

/// A message from the page to a worker. Messages travel as JSON strings, so
/// 64-bit nonces stay exact.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Request {
    /// Mine `event`, trying the nonces in `start..end`, with `created_at` kept
    /// at the worker's clock plus `clock_offset` seconds.
    Mine {
        job: u32,
        event: UnsignedEvent,
        difficulty: u8,
        clock_offset: i64,
        start: u64,
        end: u64,
    },
    Cancel {
        job: u32,
    },
}

/// A message from a worker to the page.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Response {
    Ready,
    /// The worker couldn't start.
    Failed { message: String },
    /// Total tries so far for `job`.
    Progress { job: u32, tries: u64 },
    Found { job: u32, event: UnsignedEvent },
}
