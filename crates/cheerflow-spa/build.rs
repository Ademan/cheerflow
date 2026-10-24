//! Builds the nostr-pow-worker module with wasm-pack and stages it, with its
//! bootstrap script, in `assets/nostr-pow-worker/` for `asset!()`.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let workspace = manifest_dir.join("../..");
    let worker = workspace.join("crates/nostr-pow-worker");
    let out = manifest_dir.join("assets/nostr-pow-worker");

    for path in ["crates/nostr-pow", "crates/nostr-pow-worker", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={}", workspace.join(path).display());
    }

    let status = Command::new("wasm-pack")
        .args(["build", "--target", "web", "--release", "--no-pack", "--no-typescript"])
        .arg("--out-dir")
        .arg(&out)
        .arg(&worker)
        .args(["--", "--features", "worker"])
        // The outer build holds the lock on the main target directory.
        .env("CARGO_TARGET_DIR", workspace.join("target/nostr-pow-worker"))
        // Flags for the outer build (e.g. from dx) aren't meant for the worker.
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .status()
        .unwrap_or_else(|error| {
            panic!("couldn't run wasm-pack ({error}); install it with `cargo install wasm-pack`")
        });
    assert!(status.success(), "wasm-pack failed to build nostr-pow-worker");

    fs::copy(worker.join("js/bootstrap.js"), out.join("bootstrap.js")).unwrap();
}
