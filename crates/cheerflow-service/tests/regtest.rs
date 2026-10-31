//! Tests against the local regtest stack (`contrib/regtest/regtest up`),
//! which writes `target/regtest/env`. Ignored by default; run with
//! `cargo test -p cheerflow-service --test regtest -- --ignored`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use bark::Config;
use bark::secret::Secret;
use bitcoin::{Amount, Network};
use cheerflow_service::ledger::{Identity, Ledger};
use cheerflow_service::pool::{self, PoolSize};
use cheerflow_service::wallet::{self, Setup};
use nostr::key::PublicKey;
use nostr::types::Timestamp;

/// The stack's settings, from `target/regtest/env`.
fn stack() -> HashMap<String, String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/regtest/env");
    let env = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{}: {error}; start the stack with `contrib/regtest/regtest up`",
            path.display()
        )
    });
    env.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

fn setup() -> Setup {
    let stack = stack();
    Setup {
        network: Network::Regtest,
        config: Config {
            server_address: stack["REGTEST_ARK_URL"].clone(),
            bitcoind_address: Some(stack["REGTEST_BITCOIND_URL"].clone()),
            bitcoind_user: Some(stack["REGTEST_BITCOIND_USER"].clone()),
            bitcoind_pass: Some(Secret::new(stack["REGTEST_BITCOIND_PASS"].clone())),
            ..Config::network_default(Network::Regtest)
        },
    }
}

/// A fresh directory under `target/regtest`, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/regtest/tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The pool's key indices and addresses, in index order.
fn pool_rows(path: &Path) -> Vec<(u32, String)> {
    let conn = rusqlite::Connection::open(path).unwrap();
    let mut statement = conn
        .prepare("SELECT key_index, address FROM address_pool ORDER BY key_index")
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// The pool records the index Bark used for each address, and skips the
/// index a Lightning receive took in between.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn pool_matches_bark() {
    let dir = TempDir::new("pool");
    let wallet = wallet::create_with(&dir.0.join("bark"), &setup())
        .await
        .unwrap();
    let ledger_path = dir.0.join("cheerflow.sqlite3");
    let identity = Identity {
        network: Network::Regtest,
        bark_fingerprint: wallet.fingerprint(),
        // A placeholder: the service key's path is still tentative.
        service_pubkey: PublicKey::from_hex(
            "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        )
        .unwrap(),
    };
    let ledger = Ledger::open(&ledger_path, &identity).unwrap();

    let first = PoolSize::new(3, 3, 250).unwrap();
    assert_eq!(
        pool::top_up(&wallet, &ledger, first, Timestamp::now())
            .await
            .unwrap(),
        3
    );

    let invoice = wallet
        .bolt11_invoice(Amount::from_sat(1000), Some("pool test".to_owned()), None)
        .await
        .unwrap();
    let receive = wallet
        .pending_lightning_receives()
        .await
        .unwrap()
        .into_iter()
        .find(|receive| receive.invoice == invoice)
        .unwrap();

    let second = PoolSize::new(6, 6, 250).unwrap();
    assert_eq!(
        pool::top_up(&wallet, &ledger, second, Timestamp::now())
            .await
            .unwrap(),
        3
    );

    let rows = pool_rows(&ledger_path);
    assert_eq!(rows.len(), 6);
    for (key_index, address) in &rows {
        assert_ne!(
            *key_index, receive.key_index,
            "the receive's key is not an address"
        );
        let expected = wallet.peek_address(*key_index).await.unwrap();
        assert_eq!(*address, expected.to_string(), "index {key_index}");
    }
    assert!(
        rows[2].0 < receive.key_index && receive.key_index < rows[3].0,
        "{rows:?}"
    );

    wallet
        .cancel_lightning_receive(receive.payment_hash)
        .await
        .unwrap();
}
