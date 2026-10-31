//! Tests against the local regtest stack (`contrib/regtest/regtest up`),
//! which writes `target/regtest/env`. Ignored by default; run with
//! `cargo test -p cheerflow-service --test regtest -- --ignored`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use bark::secret::Secret;
use bark::{Config, Wallet};
use bitcoin::{Amount, Network};
use cheerflow_proto::amount::{Amount as RequestAmount, Sats};
use cheerflow_proto::reply::{ArkDestination, Bolt11, Invoice, Reply};
use cheerflow_proto::request::{ReceivedRequest, Request};
use cheerflow_service::ledger::{DestinationState, Identity, Ledger, NewRequest};
use cheerflow_service::pool::{self, PoolSize};
use cheerflow_service::reconcile;
use cheerflow_service::startup::{self, LEDGER_FILE};
use cheerflow_service::wallet::{self, Setup};
use nostr::event::Kind;
use nostr::key::{Keys, PublicKey};
use nostr::nips::nip01::Coordinate;
use nostr::types::{RelayUrl, Timestamp};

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

/// A fresh regtest wallet and its ledger, and the ledger's path.
async fn wallet_and_ledger(dir: &TempDir) -> (Wallet, Ledger, PathBuf) {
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
    (wallet, ledger, ledger_path)
}

/// The stack's script, e.g. with `pay-ark <address> "21000 sat"`.
fn script(args: &[&str]) -> Command {
    let mut command = Command::new(&stack()["REGTEST_SCRIPT"]);
    command.args(args);
    command
}

/// Pays `sats` to an Ark address from the stack's payer. The payer is one
/// Bark wallet, so tests running in parallel take turns.
fn pay_ark(address: &str, sats: u64) {
    static PAYER: Mutex<()> = Mutex::new(());
    let _turn = PAYER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let status = script(&["pay-ark", address, &format!("{sats} sat")])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "paying {address}");
}

/// Records a BTC request for `sats`, answered with `ark` and `bolt11`.
/// Returns the request id.
fn record_request(
    ledger: &mut Ledger,
    sats: u64,
    ark: Option<String>,
    bolt11: Option<Bolt11>,
) -> String {
    let request = Request {
        payer: Keys::generate().public_key(),
        created_at: Timestamp::now(),
        service: Keys::generate().public_key(),
        endpoint: Coordinate::new(Kind::from_u16(32842), Keys::generate().public_key())
            .identifier("main"),
        reply_key: Keys::generate().public_key(),
        amount: RequestAmount::Btc(Sats::new(sats).unwrap()),
        name: None,
        live_event: None,
        message: String::new(),
    };
    let rumor = request.to_rumor();
    let received = ReceivedRequest {
        id: rumor.compute_id(),
        request,
    };
    let invoice = Invoice {
        amount: Sats::new(sats).unwrap(),
        bolt11,
        ark: ark
            .into_iter()
            .map(|address| ArkDestination {
                address,
                label: None,
            })
            .collect(),
        quotes: Vec::new(),
        expiration: Timestamp::from_secs(Timestamp::now().as_secs() + 600),
    };
    let reply = Reply::invoice(&received.reply_target(), Timestamp::now(), invoice);
    ledger
        .record_request(&NewRequest {
            received: &received,
            rumor: &rumor.as_json(),
            received_at: Timestamp::now(),
            reply: &reply,
            relays: &[RelayUrl::parse(&stack()["REGTEST_RELAY_URL"]).unwrap()],
        })
        .unwrap();
    received.id.to_hex()
}

/// A request's state and its payments' method, sats and status, from the
/// ledger file.
fn paid(path: &Path, request_id: &str) -> (String, Vec<(String, i64, String)>) {
    let conn = rusqlite::Connection::open(path).unwrap();
    let state = conn
        .query_row(
            "SELECT state FROM requests WHERE request_id = ?1",
            [request_id],
            |row| row.get(0),
        )
        .unwrap();
    let mut statement = conn
        .prepare(
            "SELECT p.method, p.sats, p.bark_status FROM payments p
             JOIN destinations d ON d.id = p.destination_id
             WHERE d.request_id = ?1 ORDER BY p.movement_id",
        )
        .unwrap();
    let payments = statement
        .query_map([request_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    (state, payments)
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
    let (wallet, ledger, ledger_path) = wallet_and_ledger(&dir).await;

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

/// Payments by Ark and by Lightning reach the ledger, attributed to the
/// requests they paid, and reconciling again changes nothing.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn reconcile_attributes_payments() {
    let dir = TempDir::new("reconcile");
    let (wallet, mut ledger, ledger_path) = wallet_and_ledger(&dir).await;
    let size = PoolSize::new(2, 2, 250).unwrap();
    pool::top_up(&wallet, &ledger, size, Timestamp::now())
        .await
        .unwrap();

    let address = ledger.free_address().unwrap().unwrap().address;
    let by_ark = record_request(&mut ledger, 21_000, Some(address.clone()), None);
    let invoice = wallet
        .bolt11_invoice(
            Amount::from_sat(30_000),
            Some("reconcile test".to_owned()),
            None,
        )
        .await
        .unwrap();
    let by_lightning = record_request(
        &mut ledger,
        30_000,
        None,
        Some(Bolt11::parse(&invoice.to_string()).unwrap()),
    );

    pay_ark(&address, 21_000);
    // Settles only once the wallet claims the payment.
    let mut payer = script(&["pay-invoice", &invoice.to_string()])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        wallet.sync().await;
        reconcile::payments(&wallet, &mut ledger, Timestamp::now())
            .await
            .unwrap();
        if paid(&ledger_path, &by_ark).0 == "paid" && paid(&ledger_path, &by_lightning).0 == "paid"
        {
            break;
        }
        assert!(Instant::now() < deadline, "not paid in time");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(payer.wait().unwrap().success());

    assert_eq!(
        paid(&ledger_path, &by_ark).1,
        [("ark".to_owned(), 21_000, "successful".to_owned())]
    );
    let lightning = paid(&ledger_path, &by_lightning).1;
    assert_eq!(lightning.len(), 1, "{lightning:?}");
    assert_eq!(
        (lightning[0].0.as_str(), lightning[0].2.as_str()),
        ("lightning", "successful")
    );
    assert!(lightning[0].1 >= 30_000, "{lightning:?}");

    let again = reconcile::payments(&wallet, &mut ledger, Timestamp::now())
        .await
        .unwrap();
    assert_eq!(again, 0);
}

/// The payment hashes of the wallet's pending Lightning receives.
async fn pending_receives(wallet: &Wallet) -> Vec<String> {
    wallet
        .pending_lightning_receives()
        .await
        .unwrap()
        .iter()
        .map(|receive| receive.payment_hash.to_string())
        .collect()
}

/// A Lightning invoice from the wallet, and its payment hash.
async fn lightning_invoice(wallet: &Wallet, sats: u64) -> (Bolt11, String) {
    let invoice = wallet
        .bolt11_invoice(
            Amount::from_sat(sats),
            Some("cheerflow test".to_owned()),
            None,
        )
        .await
        .unwrap();
    let bolt11 = Bolt11::parse(&invoice.to_string()).unwrap();
    let hash = bolt11.invoice().payment_hash().to_string();
    (bolt11, hash)
}

/// Receives the ledger doesn't know, and those of expired requests, are
/// cancelled in Bark; a live one is left alone.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn cancels_unknown_and_expired_receives() {
    let dir = TempDir::new("cancel");
    let (wallet, mut ledger, _) = wallet_and_ledger(&dir).await;

    let (_, unknown) = lightning_invoice(&wallet, 1_000).await;
    let (bolt11, expiring) = lightning_invoice(&wallet, 2_000).await;
    record_request(&mut ledger, 2_000, None, Some(bolt11));
    let (bolt11, live) = lightning_invoice(&wallet, 3_000).await;
    record_request(&mut ledger, 3_000, None, Some(bolt11));
    assert_eq!(pending_receives(&wallet).await.len(), 3);

    // Now: only the unknown receive goes.
    let cancels = reconcile::lightning_receives(&wallet, &mut ledger, Timestamp::now())
        .await
        .unwrap();
    assert_eq!((cancels.cancelled, cancels.refused), (1, 0));
    let pending = pending_receives(&wallet).await;
    assert!(!pending.contains(&unknown), "{pending:?}");
    assert!(pending.contains(&expiring) && pending.contains(&live));

    // Past both invoices' expiry and the grace, both requests expire and
    // their receives go.
    let later = Timestamp::from_secs(Timestamp::now().as_secs() + 700);
    reconcile::pass(&wallet, &mut ledger, later).await.unwrap();
    assert!(pending_receives(&wallet).await.is_empty());
    for hash in [&expiring, &live] {
        assert_eq!(
            ledger.lightning_state(hash).unwrap(),
            Some(DestinationState::Expired)
        );
    }
}

/// An Ark payment covering a request cancels its Lightning receive (C1).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn an_ark_payment_cancels_the_lightning_receive() {
    let dir = TempDir::new("both");
    let (wallet, mut ledger, ledger_path) = wallet_and_ledger(&dir).await;
    let size = PoolSize::new(1, 1, 250).unwrap();
    pool::top_up(&wallet, &ledger, size, Timestamp::now())
        .await
        .unwrap();
    let address = ledger.free_address().unwrap().unwrap().address;
    let (bolt11, hash) = lightning_invoice(&wallet, 21_000).await;
    let request = record_request(&mut ledger, 21_000, Some(address.clone()), Some(bolt11));

    pay_ark(&address, 21_000);

    let deadline = Instant::now() + Duration::from_secs(60);
    while paid(&ledger_path, &request).0 != "paid" {
        assert!(Instant::now() < deadline, "not paid in time");
        tokio::time::sleep(Duration::from_secs(1)).await;
        wallet.sync().await;
        reconcile::pass(&wallet, &mut ledger, Timestamp::now())
            .await
            .unwrap();
    }
    assert_eq!(
        ledger.lightning_state(&hash).unwrap(),
        Some(DestinationState::Cancelled)
    );
    assert!(!pending_receives(&wallet).await.contains(&hash));
}

/// Startup repairs what happened while the service was down: an address and
/// a Lightning receive created in Bark but never recorded (crash point B),
/// and an Ark payment that arrived meanwhile (E). A different service key is
/// refused.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn startup_repairs_what_happened_while_down() {
    let dir = TempDir::new("startup");
    let datadir = dir.0.join("bark");
    let ledger_path = datadir.join(LEDGER_FILE);
    let service_key = Keys::generate().public_key();
    let size = PoolSize::new(2, 2, 250).unwrap();
    drop(wallet::create_with(&datadir, &setup()).await.unwrap());

    let (mut service, repairs) = startup::start(&datadir, &setup(), service_key, size)
        .await
        .unwrap();
    assert_eq!(repairs.pooled, 2);
    let address = service.ledger.free_address().unwrap().unwrap().address;
    let request = record_request(&mut service.ledger, 21_000, Some(address.clone()), None);
    // Crash point B: Bark created these, the ledger never heard of them.
    let stray_address = service.wallet.new_address().await.unwrap().to_string();
    let (_, stray_receive) = lightning_invoice(&service.wallet, 5_000).await;
    service.wallet.stop_daemon_wait().await.unwrap();
    drop(service);

    // Paid while the service is down.
    pay_ark(&address, 21_000);

    let (mut service, repairs) = startup::start(&datadir, &setup(), service_key, size)
        .await
        .unwrap();
    assert_eq!(repairs.cancels.cancelled, 1);
    assert!(
        !pending_receives(&service.wallet)
            .await
            .contains(&stray_receive)
    );
    assert_eq!(repairs.pooled, 1, "the assigned address is replaced");
    let pooled: Vec<String> = pool_rows(&ledger_path)
        .into_iter()
        .map(|row| row.1)
        .collect();
    assert!(!pooled.contains(&stray_address), "{pooled:?}");

    // The mailbox may take a moment to deliver.
    let deadline = Instant::now() + Duration::from_secs(30);
    while paid(&ledger_path, &request).0 != "paid" {
        assert!(Instant::now() < deadline, "not paid in time");
        tokio::time::sleep(Duration::from_secs(1)).await;
        service.wallet.sync().await;
        reconcile::pass(&service.wallet, &mut service.ledger, Timestamp::now())
            .await
            .unwrap();
    }
    service.wallet.stop_daemon_wait().await.unwrap();
    drop(service);

    let other_key = Keys::generate().public_key();
    assert!(
        startup::start(&datadir, &setup(), other_key, size)
            .await
            .is_err()
    );
}
