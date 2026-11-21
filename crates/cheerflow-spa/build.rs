//! Checks the page's network, stages the shared theme in `assets/theme.css`,
//! and builds the nostr-pow-worker module with wasm-pack, staging it with
//! its bootstrap script in `assets/nostr-pow-worker/`, for `asset!()`.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let workspace = manifest_dir.join("../..");
    let worker = workspace.join("crates/nostr-pow-worker");
    let out = manifest_dir.join("assets/nostr-pow-worker");

    // The page runs only as wasm; a native build (tests, clippy) has no
    // network to check.
    if env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32") {
        check_network();
        check_source();
    }

    let theme = workspace.join("crates/cheerflow-theme/src/theme.css");
    println!("cargo:rerun-if-changed={}", theme.display());
    fs::copy(&theme, manifest_dir.join("assets/theme.css")).unwrap();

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

/// The names `bitcoin::Network` parses.
const NETWORKS: [&str; 5] = ["bitcoin", "signet", "testnet", "testnet4", "regtest"];

/// A page is built for one network (`browser::network`), and a build that
/// doesn't say which, or misspells it, fails here rather than defaulting or
/// failing in the viewer's browser.
fn check_network() {
    println!("cargo:rerun-if-env-changed=CHEERFLOW_NETWORK");
    let names = NETWORKS.join(", ");
    match env::var("CHEERFLOW_NETWORK") {
        Ok(name) if NETWORKS.contains(&name.as_str()) => {}
        Ok(name) => panic!("CHEERFLOW_NETWORK is {name:?}, not one of {names}"),
        Err(_) => panic!(
            "set CHEERFLOW_NETWORK to the network the page is for ({names}), e.g. `CHEERFLOW_NETWORK=regtest dx serve`"
        ),
    }
}

/// `CHEERFLOW_SOURCE`, if set, is a git commit id, shown on the page.
fn check_source() {
    println!("cargo:rerun-if-env-changed=CHEERFLOW_SOURCE");
    if let Ok(commit) = env::var("CHEERFLOW_SOURCE") {
        let hex = commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        assert!(
            hex && matches!(commit.len(), 40 | 64),
            "CHEERFLOW_SOURCE is {commit:?}, not a git commit id"
        );
    }
}
