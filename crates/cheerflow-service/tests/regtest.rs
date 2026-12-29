//! Tests against the local regtest stack (`contrib/regtest/regtest up`),
//! which writes `target/regtest/env` (`REGTEST_ENV` names another stack's).
//! Ignored by default; run with
//! `cargo test -p cheerflow-service --test regtest -- --ignored`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bark::secret::Secret;
use bark::{Config, Wallet};
use bitcoin::bip32::Fingerprint;
use bitcoin::{Amount, Network};
use cheerflow_proto::amount::{Amount as RequestAmount, Rate, Sats};
use cheerflow_proto::currency::Currency;
use cheerflow_proto::endpoint::Endpoint;
use cheerflow_proto::kind;
use cheerflow_proto::method::Method;
use cheerflow_proto::receipt::{self, ReceiptStatus};
use cheerflow_proto::reply::{ArkDestination, Bolt11, ErrorCode, Invoice, Quote, Reply, ReplyBody};
use cheerflow_proto::request::{ReceivedRequest, Request};
use cheerflow_proto::status::Status;
use cheerflow_proto::wrap::{self, Randomness};
use cheerflow_service::backup::{self, BackupKey};
use cheerflow_service::backups::Backups;
use cheerflow_service::credit::VTXO_LIMITS;
use cheerflow_service::delivery::{ALERT_AGE, Settings, identifier};
use cheerflow_service::ledger::{DestinationState, Identity, Ledger, NewRequest};
use cheerflow_service::outbox::{Flushed, Outbox};
use cheerflow_service::pipeline::{self, Outcome, Pipeline, Rates};
use cheerflow_service::pool::{self, PoolSize};
use cheerflow_service::reconcile;
use cheerflow_service::relay::Relays;
use cheerflow_service::run::{self, Report};
use cheerflow_service::sink::{Delivery, MockSink, Post};
use cheerflow_service::startup::{self, LEDGER_FILE};
use cheerflow_service::wallet::{self, Setup};
use nostr::event::{Event, EventBuilder, FinalizeEvent, Kind, SignEvent, Tag};
use nostr::filter::Filter;
use nostr::key::{Keys, PublicKey};
use nostr::nips::nip01::Coordinate;
use nostr::types::{RelayUrl, Timestamp};
use nostr_sdk::authenticator::SignerAuthenticator;
use nostr_sdk::client::{Client, ClientNotification};
use nostr_sdk::prelude::StreamExt;

/// The stack's settings, from `target/regtest/env` (or `REGTEST_ENV`).
fn stack() -> HashMap<String, String> {
    let path = cheerflow_service::wallet::RegtestStack::test_env();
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

/// Bark 0.9 runs one recovery from seed per process, not per wallet: its
/// action locks are keyed by name only, in a process-wide table. It starts a
/// recovery whenever it creates a wallet, and every sync takes the same lock
/// to resume one. Two tests doing either at once refuse the other's recovery
/// ("a recovery from seed is already running", or a wallet created with
/// nothing recovered), so creating or restoring a wallet and starting the
/// service, which syncs, take turns.
static BARK_TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `work` in turn ([`BARK_TURN`]), boxed: `startup::start`'s future is
/// large, and held inline it overflows a test thread's stack.
async fn in_turn<F: std::future::Future>(work: std::pin::Pin<Box<F>>) -> F::Output {
    let _turn = BARK_TURN.lock().await;
    work.await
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
    let wallet = in_turn(Box::pin(wallet::create_with(&dir.0.join("bark"), &setup())))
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
    let service = Keys::generate().public_key();
    let reply_key = Keys::generate().public_key();
    record_request_to(ledger, service, reply_key, sats, ark, bolt11)
}

/// As [`record_request`], for a given service key and reply key.
fn record_request_to(
    ledger: &mut Ledger,
    service: PublicKey,
    reply_key: PublicKey,
    sats: u64,
    ark: Option<String>,
    bolt11: Option<Bolt11>,
) -> String {
    let relays = [RelayUrl::parse(&stack()["REGTEST_RELAY_URL"]).unwrap()];
    record_request_on(ledger, service, reply_key, sats, ark, bolt11, &relays)
}

/// As [`record_request_to`], replying on `relays`.
fn record_request_on(
    ledger: &mut Ledger,
    service: PublicKey,
    reply_key: PublicKey,
    sats: u64,
    ark: Option<String>,
    bolt11: Option<Bolt11>,
    relays: &[RelayUrl],
) -> String {
    let request = Request {
        payer: Keys::generate().public_key(),
        created_at: Timestamp::now(),
        service,
        endpoint: Coordinate::new(Kind::from_u16(32842), Keys::generate().public_key())
            .identifier("main"),
        reply_key,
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
            relays,
            min_sats: &[],
            vtxo_limits: VTXO_LIMITS,
            admission: Default::default(),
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
    let (wallet, mut ledger, ledger_path) = wallet_and_ledger(&dir).await;

    let first = PoolSize::new(3, 3, 250).unwrap();
    assert_eq!(
        pool::top_up(&wallet, &mut ledger, first, Timestamp::now())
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
        pool::top_up(&wallet, &mut ledger, second, Timestamp::now())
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
/// requests they paid, and reconciling again changes nothing. Each is then
/// credited: the Ark payment by the VTXOs it arrived as.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn reconcile_attributes_payments() {
    let dir = TempDir::new("reconcile");
    let (wallet, mut ledger, ledger_path) = wallet_and_ledger(&dir).await;
    let size = PoolSize::new(2, 2, 250).unwrap();
    pool::top_up(&wallet, &mut ledger, size, Timestamp::now())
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

    ledger.credit(Timestamp::now()).unwrap();
    let ark = ledger.credits(&by_ark).unwrap();
    assert_eq!(ark.iter().map(|credit| credit.sats).sum::<u64>(), 21_000);
    let held: Vec<String> = wallet
        .vtxos()
        .await
        .unwrap()
        .iter()
        .map(|vtxo| vtxo.vtxo.id().to_string())
        .collect();
    for credit in &ark {
        assert_eq!(credit.method, Method::Ark);
        // A payment can arrive as several VTXOs, depending on the payer's,
        // and one below the floor doesn't count.
        assert_eq!(
            credit.counted,
            credit.sats >= VTXO_LIMITS.min.get(),
            "{ark:?}"
        );
        assert!(
            held.contains(&credit.payment_id),
            "{credit:?} not in {held:?}"
        );
    }
    assert_eq!(ark.iter().filter(|credit| credit.alert).count(), 1);
    assert_eq!(ark.last().unwrap().status, ReceiptStatus::Accepted);

    let lightning = ledger.credits(&by_lightning).unwrap();
    assert_eq!(lightning.len(), 1, "{lightning:?}");
    assert_eq!(lightning[0].method, Method::Lightning);
    assert_eq!(lightning[0].payment_id, invoice.payment_hash().to_string());
    assert!(lightning[0].alert);
    assert!(ledger.credit(Timestamp::now()).unwrap().is_empty());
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
    pool::top_up(&wallet, &mut ledger, size, Timestamp::now())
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
    drop(in_turn(Box::pin(wallet::create_with(&datadir, &setup()))).await.unwrap());

    let (mut service, repairs) = in_turn(Box::pin(startup::start(&datadir, &setup(), service_key, size)))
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

    let (mut service, repairs) = in_turn(Box::pin(startup::start(&datadir, &setup(), service_key, size)))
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
        in_turn(Box::pin(startup::start(&datadir, &setup(), other_key, size)))
            .await
            .is_err()
    );
}

fn relay_url() -> RelayUrl {
    RelayUrl::parse(&stack()["REGTEST_RELAY_URL"]).unwrap()
}

/// A client for a viewer, authenticating as `keys` if the relay asks.
async fn viewer(keys: &Keys) -> Client {
    let client = Client::builder()
        .authenticator(SignerAuthenticator::new(keys.clone()))
        .build();
    client.add_relay(relay_url()).await.unwrap();
    client.connect().and_wait(Duration::from_secs(10)).await;
    client
}

/// A request wrapped to the service key reaches the service's relay runner.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn relays_deliver_wraps_to_the_service() {
    let service = Keys::generate();
    let mut relays = Relays::connect(&service, &[relay_url()], Timestamp::now())
        .await
        .unwrap();

    let payer = Keys::generate();
    let request = Request {
        payer: payer.public_key(),
        created_at: Timestamp::now(),
        service: service.public_key(),
        endpoint: Coordinate::new(Kind::from_u16(32842), Keys::generate().public_key())
            .identifier("main"),
        reply_key: Keys::generate().public_key(),
        amount: RequestAmount::Btc(Sats::new(21_000).unwrap()),
        name: None,
        live_event: None,
        message: "gm".to_owned(),
    };
    let rumor = request.to_rumor();
    let sent = wrap::seal_and_wrap(
        &payer,
        rumor.clone(),
        service.public_key(),
        Timestamp::now(),
        &Randomness::generate(),
    )
    .unwrap()
    .sign(&wrap::random_bytes());
    let client = viewer(&Keys::generate()).await;
    let output = client.send_event(&sent).to([relay_url()]).await.unwrap();
    assert!(output.failed.is_empty(), "{:?}", output.failed);

    let received = tokio::time::timeout(Duration::from_secs(10), relays.next_wrap())
        .await
        .expect("no wrap in time")
        .unwrap();
    assert_eq!(received.id, sent.id);
    let opened = wrap::open(&service, &received).unwrap();
    assert_eq!(opened.author, payer.public_key());
    assert_eq!(opened.rumor.compute_id(), rumor.compute_id());
    client.shutdown().await;
    relays.shutdown().await;
}

/// A reply in the outbox reaches the viewer once, sealed by the service key;
/// the heartbeat publishes an accepting status.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn outbox_sends_each_reply_once() {
    let dir = TempDir::new("outbox");
    let service = Keys::generate();
    let identity = Identity {
        network: Network::Regtest,
        bark_fingerprint: Fingerprint::from_hex("01020304").unwrap(),
        service_pubkey: service.public_key(),
    };
    let mut ledger = Ledger::open(&dir.0.join("cheerflow.sqlite3"), &identity).unwrap();
    ledger
        .add_to_pool(0, "tark1test", Timestamp::now())
        .unwrap();
    let reply_keys = Keys::generate();
    let request = record_request_to(
        &mut ledger,
        service.public_key(),
        reply_keys.public_key(),
        21_000,
        Some("tark1test".to_owned()),
        None,
    );

    let client = viewer(&reply_keys).await;
    let mut notifications = client.notifications();
    let filter = Filter::new()
        .kind(kind::WRAP)
        .pubkey(reply_keys.public_key());
    client.subscribe(filter).await.unwrap();
    let mut relays = Relays::connect(&service, &[relay_url()], Timestamp::now())
        .await
        .unwrap();
    let mut answers = relays.take_answers().unwrap();
    let mut outbox = Outbox::default();

    let flushed = outbox
        .flush(&mut ledger, &relays, &service, Timestamp::now())
        .unwrap();
    assert_eq!(flushed.sent, 1);
    let wrap = wait_for(&mut notifications, |event| event.kind == kind::WRAP).await;
    let opened = wrap::open(&reply_keys, &wrap).unwrap();
    assert_eq!(opened.author, service.public_key());
    let reply = Reply::from_rumor(&opened.rumor).unwrap();
    assert_eq!(reply.request.to_hex(), request);
    // Sending returned at once; the relay's answer comes after.
    let answer = tokio::time::timeout(Duration::from_secs(10), answers.recv())
        .await
        .expect("the relay answers")
        .unwrap();
    assert_eq!((answer.event, answer.result.clone()), (wrap.id, Ok(())));
    outbox
        .answered(&mut ledger, &answer, Timestamp::now())
        .unwrap();

    let again = outbox
        .flush(&mut ledger, &relays, &service, Timestamp::now())
        .unwrap();
    assert_eq!(again, Flushed::default());

    let published = relays.heartbeat(Timestamp::now()).await.unwrap();
    assert_eq!(
        published.accepted,
        [relay_url()],
        "{:?}",
        published.rejected
    );
    let filter = Filter::new()
        .kind(kind::STATUS)
        .author(service.public_key());
    let statuses = client
        .fetch_events(filter)
        .timeout(Duration::from_secs(10))
        .await
        .unwrap();
    let status = Status::from_event(statuses.iter().next().expect("no status")).unwrap();
    assert!(status.is_accepting(Timestamp::now()));
    client.shutdown().await;
    relays.shutdown().await;
}

/// The relay runner answers NIP-42 AUTH with the service key. strfry asks
/// for AUTH only when a NIP-70 protected event is published, so the test
/// publishes one; a client without an authenticator is refused.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn relays_authenticate_with_the_service_key() {
    let service = Keys::generate();
    let protected = EventBuilder::new(Kind::TextNote, "cheerflow auth test")
        .tag(Tag::parse(["-"]).unwrap())
        .finalize(&service)
        .unwrap();

    let anonymous = Client::default();
    anonymous.add_relay(relay_url()).await.unwrap();
    anonymous.connect().and_wait(Duration::from_secs(10)).await;
    let output = anonymous
        .send_event(&protected)
        .to([relay_url()])
        .await
        .unwrap();
    assert!(output.success.is_empty(), "accepted without AUTH");
    anonymous.shutdown().await;

    let relays = Relays::connect(&service, &[relay_url()], Timestamp::now())
        .await
        .unwrap();
    let published = relays.publish(&protected, &[relay_url()]).await.unwrap();
    assert_eq!(
        published.accepted,
        [relay_url()],
        "{:?}",
        published.rejected
    );
    relays.shutdown().await;
}

/// A relay that never answers doesn't hold up a publish another relay takes:
/// `publish_first` returns at the first `OK`, and the silent relay's answer,
/// a timeout, comes later through the relays' answers.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn a_silent_relay_doesnt_hold_up_a_publish() {
    // Accepts connections and never says anything.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_url = RelayUrl::parse(&format!("ws://{}", silent.local_addr().unwrap())).unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = silent.accept().await {
            held.push(socket);
        }
    });
    let service = Keys::generate();
    let mut relays = Relays::connect(&service, &[relay_url()], Timestamp::now())
        .await
        .unwrap();
    let mut answers = relays.take_answers().unwrap();
    let event = service
        .sign_event(Status::paused(service.public_key(), Timestamp::now()).to_unsigned())
        .unwrap();

    let started = Instant::now();
    let published = relays
        .publish_first(&event, &[silent_url.clone(), relay_url()])
        .await
        .unwrap();
    let took = started.elapsed();
    eprintln!("published in {took:?}: {published:?}");
    assert_eq!(published.accepted, vec![relay_url()]);
    assert!(took < Duration::from_secs(5), "{took:?}");

    let mut heard = Vec::new();
    while heard.len() < 2 {
        let answer = tokio::time::timeout(Duration::from_secs(30), answers.recv())
            .await
            .expect("every relay answers within 30 s")
            .unwrap();
        eprintln!("answer: {answer:?}");
        assert_eq!(answer.event, event.id);
        heard.push(answer);
    }
    let late = heard.iter().find(|answer| answer.relay == silent_url).unwrap();
    assert!(late.result.is_err(), "{late:?}");
    assert!(late.after >= took, "{late:?}");
    relays.shutdown().await;
}

/// The endpoint at startup: `host::publish` returns once a listed relay
/// takes it, and a silent relay's answer comes later, for the loop to
/// record.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn an_endpoint_doesnt_wait_for_a_silent_relay() {
    use cheerflow_service::endpoints::PublishTo;
    use cheerflow_service::host;

    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_url = RelayUrl::parse(&format!("ws://{}", silent.local_addr().unwrap())).unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = silent.accept().await {
            held.push(socket);
        }
    });
    let service = Keys::generate();
    // Any event will do: what's tested is when publishing returns.
    let event = service
        .sign_event(Status::paused(service.public_key(), Timestamp::now()).to_unsigned())
        .unwrap();
    let to = PublishTo {
        listed: vec![silent_url.clone(), relay_url()],
        removed: Vec::new(),
    };

    let started = Instant::now();
    let (accepted, rejected, mut late) = host::publish(&service, &event, "default", &to)
        .await
        .unwrap();
    let took = started.elapsed();
    eprintln!("published in {took:?}: {accepted:?}, {rejected:?}");
    assert_eq!(accepted, vec![relay_url()]);
    assert!(rejected.is_empty(), "{rejected:?}");
    // Connecting waits up to 10 s for the silent relay; publishing doesn't.
    assert!(took < Duration::from_secs(15), "{took:?}");

    let answer = tokio::time::timeout(Duration::from_secs(30), late.recv())
        .await
        .expect("the silent relay answers within 30 s")
        .unwrap();
    eprintln!("late: {answer:?}");
    assert_eq!(answer.relay, silent_url);
    assert_eq!(answer.identifier, "default");
    assert!(answer.listed);
    assert!(answer.result.is_err(), "{answer:?}");
    assert_eq!(late.recv().await, None, "one late answer, then closed");
}

/// What a [`scripted_relay`] does with each event it's sent.
#[derive(Clone, Copy)]
enum Script {
    /// Takes it, but says so only after this long.
    LateOk(Duration),
    /// Refuses it with this message.
    Refuse(&'static str),
}

/// A relay that answers each event as `script` says, and each REQ with
/// EOSE, keeping nothing. Returns its URL and the ids of the events it got,
/// in order.
async fn scripted_relay(script: Script) -> (RelayUrl, Arc<Mutex<Vec<String>>>) {
    use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};

    async fn serve(mut socket: WebSocket, script: Script, got: Arc<Mutex<Vec<String>>>) {
        let (later, mut answers) = tokio::sync::mpsc::unbounded_channel::<String>();
        loop {
            tokio::select! {
                message = socket.recv() => {
                    let text = match message {
                        Some(Ok(Message::Text(text))) => text,
                        // Pings are answered by axum.
                        Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_))) => continue,
                        _ => break,
                    };
                    let message: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
                    match message[0].as_str() {
                        Some("EVENT") => {
                            let id = message[1]["id"].as_str().unwrap().to_owned();
                            got.lock().unwrap().push(id.clone());
                            match script {
                                Script::LateOk(delay) => {
                                    let later = later.clone();
                                    tokio::spawn(async move {
                                        tokio::time::sleep(delay).await;
                                        let _ = later.send(serde_json::json!(["OK", id, true, ""]).to_string());
                                    });
                                }
                                Script::Refuse(why) => {
                                    let _ = later.send(serde_json::json!(["OK", id, false, why]).to_string());
                                }
                            }
                        }
                        Some("REQ") => {
                            let _ = later.send(serde_json::json!(["EOSE", message[1]]).to_string());
                        }
                        _ => {}
                    }
                }
                Some(answer) = answers.recv() => {
                    if socket.send(Message::Text(answer.into())).await.is_err() {
                        break;
                    }
                }
            }
        }
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = RelayUrl::parse(&format!("ws://{}", listener.local_addr().unwrap())).unwrap();
    let got = Arc::new(Mutex::new(Vec::new()));
    let events = got.clone();
    let app = axum::Router::new().route(
        "/",
        axum::routing::any(move |ws: WebSocketUpgrade| {
            let got = events.clone();
            async move { ws.on_upgrade(move |socket| serve(socket, script, got)) }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, got)
}

/// The relays' answers to what the outbox sent, each passed to it, until
/// `done` says so of what it's heard; fails after 40 s.
async fn hear_until(
    answers: &mut tokio::sync::mpsc::UnboundedReceiver<cheerflow_service::relay::Answer>,
    outbox: &mut Outbox,
    ledger: &mut Ledger,
    heard: &mut Vec<cheerflow_service::relay::Answer>,
    settled: &mut Vec<cheerflow_service::ledger::Settled>,
    done: impl Fn(&[cheerflow_service::relay::Answer]) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(40);
    while !done(heard) {
        let left = deadline.saturating_duration_since(Instant::now());
        let answer = tokio::time::timeout(left, answers.recv())
            .await
            .expect("answers in time")
            .unwrap();
        eprintln!("answer: {answer:?}");
        if let Some(done) = outbox.answered(ledger, &answer, Timestamp::now()).unwrap() {
            settled.push(done);
        }
        heard.push(answer);
    }
}

/// An invoice reply goes to every relay at once and returns at once. It's
/// sent once the first relay takes it; a relay that refuses isn't tried
/// again; a relay that answers after nostr-sdk stopped waiting counts, and
/// isn't sent it again.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn outbox_hears_each_relay_in_its_own_time() {
    let dir = TempDir::new("outbox-relays");
    let service = Keys::generate();
    let identity = Identity {
        network: Network::Regtest,
        bark_fingerprint: Fingerprint::from_hex("01020304").unwrap(),
        service_pubkey: service.public_key(),
    };
    let mut ledger = Ledger::open(&dir.0.join("cheerflow.sqlite3"), &identity).unwrap();
    let (late, late_got) = scripted_relay(Script::LateOk(Duration::from_secs(13))).await;
    let (refusing, refusing_got) =
        scripted_relay(Script::Refuse("blocked: not in our web of trust")).await;
    let relay_list = [relay_url(), late.clone(), refusing.clone()];
    record_request_on(
        &mut ledger,
        service.public_key(),
        Keys::generate().public_key(),
        21_000,
        None,
        None,
        &relay_list,
    );
    let mut relays = Relays::connect(&service, &relay_list, Timestamp::now())
        .await
        .unwrap();
    let mut answers = relays.take_answers().unwrap();
    let mut outbox = Outbox::default();

    let started = Instant::now();
    let flushed = outbox
        .flush(&mut ledger, &relays, &service, Timestamp::now())
        .unwrap();
    assert_eq!(flushed.sent, 3);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "returns at once"
    );

    let (mut heard, mut settled) = (Vec::new(), Vec::new());
    hear_until(
        &mut answers,
        &mut outbox,
        &mut ledger,
        &mut heard,
        &mut settled,
        |heard| {
            heard
                .iter()
                .any(|answer| answer.relay == late && answer.result.is_ok())
        },
    )
    .await;
    let from = |relay: &RelayUrl| -> Vec<_> {
        heard
            .iter()
            .filter(|answer| &answer.relay == relay)
            .map(|answer| (answer.result.is_ok(), answer.refused))
            .collect()
    };
    assert_eq!(from(&relay_url()), [(true, false)]);
    assert_eq!(from(&refusing).last(), Some(&(false, true)), "{heard:?}");
    assert!(from(&refusing).iter().all(|(ok, _)| !ok));
    // nostr-sdk gave up at 10 s; the `OK` at 13 s still counted.
    assert_eq!(from(&late), [(false, false), (true, false)]);
    let late_ok = heard.iter().rfind(|answer| answer.relay == late).unwrap();
    assert!(late_ok.after >= Duration::from_secs(12), "{late_ok:?}");
    assert!(settled.is_empty(), "only acknowledgements settle");
    assert!(
        ledger
            .pending_replies(Timestamp::now(), 120, 3600)
            .unwrap()
            .is_empty(),
        "sent"
    );

    // Every relay has answered: nothing is sent again.
    let again = outbox
        .flush(&mut ledger, &relays, &service, Timestamp::now())
        .unwrap();
    assert_eq!(again, Flushed::default());
    assert_eq!(late_got.lock().unwrap().len(), 1);
    assert_eq!(refusing_got.lock().unwrap().len(), 1);
    relays.shutdown().await;
}

/// An acknowledgement's wrap is stored before it's first sent, so after a
/// restart it's the same event, sent only to the relays that hadn't
/// answered. Once the last one does, it's settled, with which relays took
/// it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn an_acknowledgement_is_the_same_event_after_a_restart() {
    use cheerflow_service::ledger::{BarkStatus, IncomingMovement, ReceivedOn, ReceivedVtxo};

    let dir = TempDir::new("outbox-restart");
    let service = Keys::generate();
    let identity = Identity {
        network: Network::Regtest,
        bark_fingerprint: Fingerprint::from_hex("01020304").unwrap(),
        service_pubkey: service.public_key(),
    };
    let mut ledger = Ledger::open(&dir.0.join("cheerflow.sqlite3"), &identity).unwrap();
    ledger
        .add_to_pool(0, "tark1test", Timestamp::now())
        .unwrap();
    let (late, late_got) = scripted_relay(Script::LateOk(Duration::from_secs(13))).await;
    let (refusing, _) = scripted_relay(Script::Refuse("blocked: not in our web of trust")).await;
    let relay_list = [relay_url(), late.clone(), refusing.clone()];
    let reply_keys = Keys::generate();
    let request = record_request_on(
        &mut ledger,
        service.public_key(),
        reply_keys.public_key(),
        21_000,
        Some("tark1test".to_owned()),
        None,
        &relay_list,
    );
    let invoice = ledger.pending_replies(Timestamp::now(), 120, 3600).unwrap();
    ledger
        .reply_sent(invoice[0].id, &[relay_url().to_string()], Timestamp::now())
        .unwrap();
    let paid = IncomingMovement {
        id: 1,
        status: BarkStatus::Successful,
        received_on: vec![ReceivedOn {
            method: Method::Ark,
            on: Some("tark1test".to_owned()),
            sats: 21_000,
            vtxos: vec![ReceivedVtxo {
                id: format!("{:064x}:0", 1),
                sats: 21_000,
            }],
        }],
        created_at: None,
        json: "{\"id\":1}".to_owned(),
    };
    ledger.record_movement(&paid, Timestamp::now()).unwrap();
    assert_eq!(ledger.credit(Timestamp::now()).unwrap().len(), 1);

    let client = viewer(&reply_keys).await;
    let mut notifications = client.notifications();
    client
        .subscribe(
            Filter::new()
                .kind(kind::STORED_WRAP)
                .pubkey(reply_keys.public_key()),
        )
        .await
        .unwrap();
    let mut relays = Relays::connect(&service, &relay_list, Timestamp::now())
        .await
        .unwrap();
    let mut answers = relays.take_answers().unwrap();
    let mut outbox = Outbox::default();
    assert_eq!(
        outbox
            .flush(&mut ledger, &relays, &service, Timestamp::now())
            .unwrap()
            .sent,
        3
    );
    let wrap = wait_for(&mut notifications, |event| event.kind == kind::STORED_WRAP).await;
    let opened = wrap::open(&reply_keys, &wrap).unwrap();
    assert_eq!(opened.rumor.kind, kind::ACKNOWLEDGEMENT);
    assert_eq!(opened.author, service.public_key());

    // strfry takes it, one relay refuses, and the late one hasn't answered
    // when nostr-sdk stops waiting.
    let (mut heard, mut settled) = (Vec::new(), Vec::new());
    let (strfry, refuser, slow) = (relay_url(), refusing.clone(), late.clone());
    hear_until(
        &mut answers,
        &mut outbox,
        &mut ledger,
        &mut heard,
        &mut settled,
        |heard| {
            heard
                .iter()
                .any(|answer| answer.relay == strfry && answer.result.is_ok())
                && heard
                    .iter()
                    .any(|answer| answer.relay == refuser && answer.refused)
                && heard.iter().any(|answer| answer.relay == slow)
        },
    )
    .await;
    assert!(settled.is_empty());

    // A restart forgets what's in memory: only the late relay is sent it
    // again, and it's the same event.
    let mut outbox = Outbox::default();
    assert_eq!(
        outbox
            .flush(&mut ledger, &relays, &service, Timestamp::now())
            .unwrap()
            .sent,
        1
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        *late_got.lock().unwrap(),
        [wrap.id.to_hex(), wrap.id.to_hex()]
    );

    // Its first answer, late, settles it.
    hear_until(
        &mut answers,
        &mut outbox,
        &mut ledger,
        &mut heard,
        &mut settled,
        |heard| {
            heard
                .iter()
                .any(|answer| answer.relay == late && answer.result.is_ok())
        },
    )
    .await;
    assert_eq!(settled.len(), 1, "{heard:?}");
    let settled = &settled[0];
    assert_eq!(settled.request_id, request);
    assert_eq!(
        settled.accepted,
        [relay_url().to_string(), late.to_string()]
    );
    assert_eq!(
        settled.refused,
        [(
            refusing.to_string(),
            "blocked: not in our web of trust".to_owned()
        )]
    );
    assert!(settled.unanswered.is_empty());
    assert!(
        ledger
            .pending_replies(Timestamp::now(), 120, 3600)
            .unwrap()
            .is_empty()
    );
    client.shutdown().await;
    relays.shutdown().await;
}

/// Quitting doesn't wait for the outbox: a reply to a relay that never
/// answers is sent in the background, and stays in the outbox for next
/// time.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn quitting_doesnt_wait_for_the_outbox() {
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_url = RelayUrl::parse(&format!("ws://{}", silent.local_addr().unwrap())).unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = silent.accept().await {
            held.push(socket);
        }
    });
    let dir = TempDir::new("quit");
    let datadir = dir.0.join("bark");
    let service_keys = Keys::generate();
    let size = PoolSize::new(2, 2, 250).unwrap();
    drop(
        in_turn(Box::pin(wallet::create_with(&datadir, &setup())))
            .await
            .unwrap(),
    );
    let (mut service, _) = in_turn(Box::pin(startup::start(
        &datadir,
        &setup(),
        service_keys.public_key(),
        size,
    )))
    .await
    .unwrap();
    record_request_on(
        &mut service.ledger,
        service_keys.public_key(),
        Keys::generate().public_key(),
        21_000,
        None,
        None,
        std::slice::from_ref(&silent_url),
    );

    let identity = Keys::generate();
    let endpoint = Endpoint {
        identity: identity.public_key(),
        created_at: Timestamp::now(),
        identifier: String::new(),
        service: service_keys.public_key(),
        relays: vec![relay_url()],
        methods: vec![Method::Ark],
        limits: Vec::new(),
        min_vtxo: Some(VTXO_LIMITS.min),
        max_vtxos: VTXO_LIMITS.max,
        currency: None,
        max_len_message: None,
        max_len_name: None,
        pow: None,
        expiration: None,
        description: String::new(),
    };
    let started = Timestamp::from_secs(Timestamp::now().as_secs() - 1);
    let mut pipeline = Pipeline::new(service_keys.clone(), pipeline::Settings::default(), started);
    pipeline
        .add_endpoint(&identity.sign_event(endpoint.to_unsigned()).unwrap())
        .unwrap();
    let (commands, command_receiver) = tokio::sync::mpsc::channel(8);
    let (report_sender, mut reports) = tokio::sync::mpsc::channel(256);
    let delivery = Delivery {
        sink: Arc::new(MockSink::new()),
        settings: Settings {
            currency: None,
            alert_age: ALERT_AGE,
            salt: [5; 32],
            blocked: cheerflow_service::filter::Blocked::default(),
        },
    };
    let running = tokio::spawn(run::run(
        service,
        service_keys.clone(),
        pipeline,
        NoRates,
        delivery,
        None,
        size,
        None,
        command_receiver,
        report_sender,
    ));
    // The startup flush comes right after the first status.
    let status = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(Report::Status { .. }) = reports.recv().await {
                break;
            }
        }
    });
    status.await.expect("a status in time");

    let quitting = Instant::now();
    commands.send(run::Command::Shutdown).await.unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(3), running)
        .await
        .expect("stops without waiting for the silent relay")
        .unwrap()
        .unwrap();
    eprintln!("stopped in {:?}", quitting.elapsed());
    let pending = stopped
        .service
        .ledger
        .pending_replies(Timestamp::now(), 120, 3600)
        .unwrap();
    assert_eq!(pending.len(), 1, "still to send");
    stopped.service.wallet.stop_daemon_wait().await.unwrap();
}

/// $100,000 per BTC, for converting donations.
struct UsdRates;

impl Rates for UsdRates {
    async fn quotes(&self, currencies: &[Currency], now: Timestamp) -> HashMap<Currency, Quote> {
        currencies
            .iter()
            .filter(|currency| currency.code() == "USD")
            .map(|&currency| {
                let quote = Quote {
                    rate: Rate::parse("100000").unwrap(),
                    currency,
                    timestamp: now,
                    sources: "fixed".to_owned(),
                };
                (currency, quote)
            })
            .collect()
    }

    async fn currencies(&self, _: Timestamp) -> Vec<Currency> {
        vec![Currency::from_code("USD").unwrap()]
    }
}

/// No rates: the pipeline test's endpoint is priced in BTC.
struct NoRates;

impl Rates for NoRates {
    async fn quotes(&self, _: &[Currency], _: Timestamp) -> HashMap<Currency, Quote> {
        HashMap::new()
    }

    async fn currencies(&self, _: Timestamp) -> Vec<Currency> {
        Vec::new()
    }
}

/// A viewer's request travels through the relay to the pipeline, is
/// invoiced from Bark, and the invoice comes back; paying it to the Ark
/// address pays the request. A request for an unknown endpoint gets
/// `invalid` back.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn pipeline_answers_a_viewer() {
    let dir = TempDir::new("pipeline");
    let (wallet, mut ledger, ledger_path) = wallet_and_ledger(&dir).await;
    pool::top_up(
        &wallet,
        &mut ledger,
        PoolSize::new(2, 2, 250).unwrap(),
        Timestamp::now(),
    )
    .await
    .unwrap();

    let service = Keys::generate();
    let identity = Keys::generate();
    let endpoint = Endpoint {
        identity: identity.public_key(),
        created_at: Timestamp::now(),
        identifier: String::new(),
        service: service.public_key(),
        relays: vec![relay_url()],
        methods: vec![Method::Lightning, Method::Ark],
        limits: Vec::new(),
        min_vtxo: Some(VTXO_LIMITS.min),
        max_vtxos: VTXO_LIMITS.max,
        currency: None,
        max_len_message: Some(255),
        max_len_name: Some(25),
        pow: None,
        expiration: None,
        description: String::new(),
    };
    let settings = pipeline::Settings {
        streamer: "Ada".to_owned(),
        ..pipeline::Settings::default()
    };
    let started = Timestamp::from_secs(Timestamp::now().as_secs() - 1);
    let mut pipeline = Pipeline::new(service.clone(), settings, started);
    pipeline
        .add_endpoint(&identity.sign_event(endpoint.to_unsigned()).unwrap())
        .unwrap();
    pipeline.set_paused(false);
    let mut relays = Relays::connect(&service, &pipeline.relays(), Timestamp::now())
        .await
        .unwrap();

    let payer = Keys::generate();
    let reply_keys = Keys::generate();
    let client = viewer(&reply_keys).await;
    let mut notifications = client.notifications();
    let filter = Filter::new()
        .kind(kind::WRAP)
        .pubkey(reply_keys.public_key());
    client.subscribe(filter).await.unwrap();

    let request = Request {
        payer: payer.public_key(),
        created_at: Timestamp::now(),
        service: service.public_key(),
        endpoint: endpoint.coordinate(),
        reply_key: reply_keys.public_key(),
        amount: RequestAmount::Btc(Sats::new(21_000).unwrap()),
        name: Some("viewer".to_owned()),
        live_event: None,
        message: "gm".to_owned(),
    };
    // Sends `request` from the payer, and runs the wrap the service receives
    // through the pipeline.
    let mut ask = async |request: &Request| {
        let wrap = wrap::seal_and_wrap(
            &payer,
            request.to_rumor(),
            service.public_key(),
            Timestamp::now(),
            &Randomness::generate(),
        )
        .unwrap()
        .sign(&wrap::random_bytes());
        client.send_event(&wrap).to([relay_url()]).await.unwrap();
        let received = tokio::time::timeout(Duration::from_secs(10), relays.next_wrap())
            .await
            .expect("no wrap in time")
            .unwrap();
        pipeline
            .handle(&received, Timestamp::now(), &mut ledger, &NoRates, &wallet)
            .await
            .unwrap()
    };

    let id = request.to_rumor().compute_id();
    assert_eq!(ask(&request).await, Outcome::Invoiced(id));
    let unknown = Request {
        endpoint: Coordinate::new(kind::ENDPOINT, Keys::generate().public_key()).identifier(""),
        ..request.clone()
    };
    let Outcome::Refused(refused) = ask(&unknown).await else {
        panic!("not refused");
    };

    let flushed = Outbox::default()
        .flush(&mut ledger, &relays, &service, Timestamp::now())
        .unwrap();
    assert_eq!(flushed.sent, 1);
    let opened = wrap::open(
        &reply_keys,
        &wait_for(&mut notifications, |event| event.kind == kind::WRAP).await,
    )
    .unwrap();
    let reply = opened.reply_for(service.public_key(), id).unwrap();
    let ReplyBody::Invoice(invoice) = reply.body else {
        panic!("not an invoice");
    };
    assert!(
        invoice
            .problems(reply.created_at, &request.amount, Network::Regtest)
            .is_empty()
    );
    let memo = invoice
        .bolt11
        .as_ref()
        .unwrap()
        .invoice()
        .description()
        .to_string();
    assert!(memo.starts_with("Cheer for Ada #"), "{memo}");
    // Payable for as long as the request (10 minutes), not the server's
    // default, which would outlive the request's receive.
    let bolt11 = invoice.bolt11.as_ref().unwrap().invoice();
    assert_eq!(bolt11.expiry_time().as_secs(), 600);
    let ends = bolt11.duration_since_epoch().as_secs() + 600;
    assert!(ends.abs_diff(invoice.expiration.as_secs()) <= 5, "{ends} vs {}", invoice.expiration.as_secs());

    refused.send(&relays, &service, Timestamp::now()).unwrap();
    let opened = wrap::open(
        &reply_keys,
        &wait_for(&mut notifications, |event| event.kind == kind::WRAP).await,
    )
    .unwrap();
    let error = opened
        .reply_for(service.public_key(), unknown.to_rumor().compute_id())
        .unwrap();
    let ReplyBody::Error(error) = error.body else {
        panic!("not an error");
    };
    assert_eq!(error.code, ErrorCode::Invalid);

    pay_ark(&invoice.ark[0].address, 21_000);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        wallet.sync().await;
        reconcile::pass(&wallet, &mut ledger, Timestamp::now())
            .await
            .unwrap();
        if paid(&ledger_path, &id.to_hex()).0 == "paid" {
            break;
        }
        assert!(Instant::now() < deadline, "not paid in time");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    client.shutdown().await;
    relays.shutdown().await;
}

/// The next event from `notifications` that `wanted` accepts, within 30 s.
async fn wait_for(
    notifications: &mut (impl StreamExt<Item = ClientNotification> + Unpin),
    wanted: impl Fn(&Event) -> bool,
) -> Event {
    let next = async {
        loop {
            if let Some(ClientNotification::Event { event, .. }) = notifications.next().await
                && wanted(&event)
            {
                return *event;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), next)
        .await
        .expect("no event in time")
}

/// The whole service: started, run, paused and accepting on command,
/// answering a viewer, seeing the payment through Bark's notifications, and
/// pausing on shutdown.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn the_service_runs() {
    let dir = TempDir::new("run");
    let datadir = dir.0.join("bark");
    let ledger_path = datadir.join(LEDGER_FILE);
    let service_keys = Keys::generate();
    let size = PoolSize::new(2, 2, 250).unwrap();
    drop(in_turn(Box::pin(wallet::create_with(&datadir, &setup()))).await.unwrap());
    let (service, _) = in_turn(Box::pin(startup::start(&datadir, &setup(), service_keys.public_key(), size)))
        .await
        .unwrap();

    let identity = Keys::generate();
    let endpoint = Endpoint {
        identity: identity.public_key(),
        created_at: Timestamp::now(),
        identifier: String::new(),
        service: service_keys.public_key(),
        relays: vec![relay_url()],
        methods: vec![Method::Lightning, Method::Ark],
        limits: Vec::new(),
        min_vtxo: Some(VTXO_LIMITS.min),
        max_vtxos: VTXO_LIMITS.max,
        currency: None,
        max_len_message: None,
        max_len_name: None,
        pow: None,
        expiration: None,
        description: String::new(),
    };
    let started = Timestamp::from_secs(Timestamp::now().as_secs() - 1);
    let mut pipeline = Pipeline::new(service_keys.clone(), pipeline::Settings::default(), started);
    pipeline
        .add_endpoint(&identity.sign_event(endpoint.to_unsigned()).unwrap())
        .unwrap();

    let reply_keys = Keys::generate();
    let client = viewer(&reply_keys).await;
    let mut notifications = client.notifications();
    client
        .subscribe(
            Filter::new()
                .kinds([kind::WRAP, kind::STORED_WRAP])
                .pubkey(reply_keys.public_key()),
        )
        .await
        .unwrap();
    client
        .subscribe(
            Filter::new()
                .kind(kind::STATUS)
                .author(service_keys.public_key()),
        )
        .await
        .unwrap();
    let status = |accepting: bool| {
        move |event: &Event| {
            event.kind == kind::STATUS
                && Status::from_event(event)
                    .unwrap()
                    .is_accepting(Timestamp::now())
                    == accepting
        }
    };

    let (commands, command_receiver) = tokio::sync::mpsc::channel(8);
    let (report_sender, mut reports) = tokio::sync::mpsc::channel(256);
    // The word filter hides "two", on the overlay and at the sink.
    let blocked = cheerflow_service::filter::Blocked::new(vec!["two".to_owned()]);
    let sink = Arc::new(MockSink::new());
    let delivery = Delivery {
        sink: sink.clone(),
        settings: Settings {
            currency: None,
            alert_age: ALERT_AGE,
            salt: [5; 32],
            blocked: blocked.clone(),
        },
    };
    let (feeder, receivers) = cheerflow_service::overlay::Feeder::new(
        Settings {
            currency: Some(cheerflow_proto::currency::Currency::from_code("USD").unwrap()),
            alert_age: ALERT_AGE,
            salt: [5; 32],
            blocked: blocked.clone(),
        },
        0,
    );
    let mut feed = receivers.feed;
    let backup_key = BackupKey::new([3; 32]);
    let backups =
        Backups::new(&datadir, backup_key.clone(), setup().network, &service.ledger).unwrap();
    let running = tokio::spawn(run::run(
        service,
        service_keys.clone(),
        pipeline,
        UsdRates,
        delivery,
        Some(feeder),
        size,
        Some(backups),
        command_receiver,
        report_sender,
    ));
    wait_for(&mut notifications, status(false)).await;
    commands.send(run::Command::Accept).await.unwrap();
    wait_for(&mut notifications, status(true)).await;

    let payer = Keys::generate();
    let request = Request {
        payer: payer.public_key(),
        created_at: Timestamp::now(),
        service: service_keys.public_key(),
        endpoint: endpoint.coordinate(),
        reply_key: reply_keys.public_key(),
        amount: RequestAmount::Btc(Sats::new(21_000).unwrap()),
        name: None,
        live_event: None,
        message: "line one\nline two".to_owned(),
    };
    let wrap = wrap::seal_and_wrap(
        &payer,
        request.to_rumor(),
        service_keys.public_key(),
        Timestamp::now(),
        &Randomness::generate(),
    )
    .unwrap()
    .sign(&wrap::random_bytes());
    client.send_event(&wrap).to([relay_url()]).await.unwrap();
    let id = request.to_rumor().compute_id();
    let reply = wait_for(&mut notifications, |event| event.kind == kind::WRAP).await;
    let reply = wrap::open(&reply_keys, &reply)
        .unwrap()
        .reply_for(service_keys.public_key(), id)
        .unwrap();
    let ReplyBody::Invoice(invoice) = reply.body else {
        panic!("not an invoice");
    };

    // The loop sees the payment through Bark's notifications.
    pay_ark(&invoice.ark[0].address, 21_000);
    let deadline = Instant::now() + Duration::from_secs(25);
    while paid(&ledger_path, &id.to_hex()).0 != "paid" {
        assert!(Instant::now() < deadline, "not paid in time");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // The viewer is acknowledged, with a receipt, once every part of the
    // payment is credited.
    // They come in stored wraps, with an expiration.
    let mut acks = Vec::new();
    let receipt = loop {
        let wrap = wait_for(&mut notifications, |event| event.kind == kind::STORED_WRAP).await;
        let expiration = wrap
            .tags
            .iter()
            .find(|tag| tag.as_slice()[0] == "expiration")
            .map(|tag| tag.as_slice()[1].parse::<u64>().unwrap())
            .expect("an expiration");
        assert!(expiration > Timestamp::now().as_secs() + 6 * 86_400);
        let opened = wrap::open(&reply_keys, &wrap).unwrap();
        if opened.rumor.kind != kind::ACKNOWLEDGEMENT {
            continue;
        }
        acks.push(
            opened
                .acknowledgement_for(service_keys.public_key(), id)
                .unwrap(),
        );
        let found = receipt::latest(&acks).unwrap();
        assert!(found.problems.is_empty(), "{:?}", found.problems);
        let listed: u64 = found
            .acknowledgement
            .payments
            .iter()
            .map(|payment| payment.amount.get())
            .sum();
        if found.status == Some(ReceiptStatus::Accepted) && listed == 21_000 {
            break found.receipt.unwrap();
        }
    };
    assert_eq!(
        (receipt.service, receipt.payer, receipt.request),
        (service_keys.public_key(), payer.public_key(), id)
    );
    assert_eq!(
        receipt.total,
        receipt::latest(&acks).unwrap().acknowledgement.total()
    );

    // The cheer enters the overlay's feed, with its message: one cheer,
    // however its payment was split.
    tokio::time::timeout(Duration::from_secs(25), feed.changed())
        .await
        .expect("no feed entry in time")
        .unwrap();
    let store = cheerflow_service::overlay::store::Store::open(&ledger_path).unwrap();
    let page = store.feed(None, None, 10).unwrap();
    assert_eq!(page.cheers.len(), 1);
    let cheer = &page.cheers[0];
    assert_eq!(cheer["message"], "line one\nline ***");
    let fed = cheer["sats"].as_u64().unwrap();
    assert!(fed > 0 && fed <= 21_000);
    let paid: u64 = cheer["payments"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["counted"] == true)
        .map(|p| p["sats"].as_u64().unwrap())
        .sum();
    assert_eq!(paid, fed);

    // The cheer reaches the sink, the alert first, with the message, under a
    // salted payer key. The amount is checked against the credits below.
    let deadline = Instant::now() + Duration::from_secs(25);
    let cents = |posts: &[(String, Post)]| -> u64 {
        posts
            .iter()
            .map(|(_, post)| post.amount.replace('.', "").parse::<u64>().unwrap())
            .sum()
    };
    while sink.posted().is_empty() {
        assert!(
            Instant::now() < deadline,
            "not delivered in time: {:?}",
            sink.posted()
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let posts = sink.posted();
    let first = &posts[0].1;
    assert!(first.alert);
    assert_eq!(first.currency.code(), "USD");
    assert_eq!(
        (first.name.as_str(), first.message.as_str()),
        ("Anonymous", "line one\nline ***")
    );
    assert_eq!(first.identifier, identifier(&[5; 32], &payer.public_key()));

    // A stream (stream-sessions-proposal.md §3): OBS starts one while
    // accepting, and the overlay hears of it; a pause doesn't end it; OBS
    // stopping ends it, and cheers stay paused.
    let mut overlay_status = receivers.status;
    commands
        .send(run::Command::Stream(run::StreamCommand::ObsStarted))
        .await
        .unwrap();
    let live = *overlay_status
        .wait_for(|status| status.session.is_some())
        .await
        .unwrap();
    commands.send(run::Command::Pause).await.unwrap();
    wait_for(&mut notifications, status(false)).await;
    assert_eq!(overlay_status.borrow().session, live.session, "a pause doesn't end it");
    commands
        .send(run::Command::Stream(run::StreamCommand::ObsStopped))
        .await
        .unwrap();
    overlay_status
        .wait_for(|status| status.session.is_none())
        .await
        .unwrap();
    assert!(!overlay_status.borrow().accepting, "still paused");

    commands.send(run::Command::Shutdown).await.unwrap();
    wait_for(&mut notifications, status(false)).await;
    let service = running.await.unwrap().unwrap().service;
    service.wallet.stop_daemon_wait().await.unwrap();
    client.shutdown().await;

    let mut handled = Vec::new();
    let mut credited = Vec::new();
    let mut backed_up = Vec::new();
    let mut streams = Vec::new();
    while let Ok(report) = reports.try_recv() {
        match report {
            Report::Stream(stream) => streams.push(stream.happened),
            Report::Handled(outcome) => handled.push(outcome),
            Report::Credited(credits) => credited.extend(credits),
            Report::BackedUp(taken) => backed_up.push(taken),
            Report::Failed { task, error } => panic!("{task}: {error}"),
            _ => {}
        }
    }
    assert_eq!(handled, [Outcome::Invoiced(id)]);
    use cheerflow_service::ledger::SessionBy;
    use run::StreamChange;
    assert_eq!(
        streams,
        [
            None,
            Some(StreamChange::Started {
                by: SessionBy::Obs,
                accepted: false
            }),
            Some(StreamChange::Ended { by: SessionBy::Obs }),
        ],
        "at start, then started (already accepting) and ended"
    );
    // A cheer came in, and the run was shorter than the quiet period: one
    // backup, on quit, holding the cheer.
    assert_eq!(backed_up.len(), 1, "{backed_up:?}");
    assert_eq!(backed_up[0].why, cheerflow_service::ledger::BackupWhy::Quit);
    let opened = backup::open(&backed_up[0].files[0], &backup_key, setup().network).unwrap();
    let unpacked = dir.0.join("unpacked");
    std::fs::create_dir_all(&unpacked).unwrap();
    opened.unpack(&unpacked).unwrap();
    let copy = rusqlite::Connection::open(unpacked.join(LEDGER_FILE)).unwrap();
    let state: String = copy
        .query_row("SELECT state FROM requests WHERE request_id = ?1", [id.to_hex()], |row| row.get(0))
        .unwrap();
    assert_eq!(state, "paid");
    // Credited in the same pass that found it paid.
    assert!(!credited.is_empty());
    assert!(
        credited
            .iter()
            .all(|credit| credit.request_id == id.to_hex())
    );
    assert_eq!(
        credited.iter().map(|credit| credit.sats).sum::<u64>(),
        21_000
    );
    assert_eq!(credited.iter().filter(|credit| credit.alert).count(), 1);
    // Every counted sat is posted once, at $100,000 per BTC: a cent per 10
    // sats, each donation rounded half up on its own. (Bark may split the
    // payment; for the pilot every piece counts.)
    let counted: u64 = credited
        .iter()
        .filter(|credit| credit.counted)
        .map(|credit| credit.sats)
        .sum();
    assert_eq!(counted, 21_000, "{credited:?}");
    let posts = sink.posted();
    let rounding = posts.len() as u64 - 1;
    assert!(
        cents(&posts).abs_diff((counted + 5) / 10) <= rounding,
        "{counted} sats counted, {posts:?}"
    );

    // The pilot's log (`cheerflow-wallet.md` §3.15).
    let events = cheerflow_service::instrument::read_events(&ledger_path, 0, 0, &[]).unwrap();
    let of = |kind: &str| -> Vec<&serde_json::Value> {
        events
            .iter()
            .filter(|event| event.kind == kind)
            .map(|event| &event.detail)
            .collect()
    };
    assert_eq!(events[0].kind, "started");
    assert_eq!(events.last().unwrap().kind, "stopped");
    let levels = of("levels");
    assert!(!levels.is_empty());
    let keys = &levels[0]["keys"];
    // The pool's two addresses at least, none used yet.
    assert!(keys["revealed"].as_u64().unwrap() >= 2, "{keys}");
    assert_eq!(keys["trailing_run"], keys["revealed"], "{keys}");
    assert_eq!(levels[0]["pool"]["free"], 2);
    assert_eq!(levels[0]["unpaid"], 0);
    assert_eq!(
        of("accepting"),
        [
            &serde_json::json!({ "accepting": true }),
            &serde_json::json!({ "accepting": false })
        ]
    );
    let stream = of("stream");
    assert_eq!(stream.len(), 2, "{stream:?}");
    assert_eq!((&stream[0]["by"], &stream[1]["by"]), (&serde_json::json!("obs"), &serde_json::json!("obs")));
    assert!(stream[0]["started"].is_i64() && stream[1]["ended"].is_i64(), "{stream:?}");
    assert_eq!(of("invoiced")[0]["admission"]["required"], 0);
    let paid = of("payment");
    assert!(!paid.is_empty());
    assert!(paid.iter().all(|payment| payment["late"] == false
        && (0..60).contains(&payment["after_invoice"].as_i64().unwrap())));
    let admission = of("admission");
    assert_eq!(admission.len(), 1);
    assert_eq!(admission[0]["counts"], serde_json::json!({ "invoiced": 1 }));
    assert!(of("failure").is_empty(), "{:?}", of("failure"));
}

/// The word filter changed while the service runs (mid-stream): the next
/// cheer is masked by the new list, on the overlay's feed and at the sink;
/// one already in the feed keeps what it had.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn a_filter_change_applies_to_the_next_cheer() {
    let dir = TempDir::new("filter");
    let datadir = dir.0.join("bark");
    let ledger_path = datadir.join(LEDGER_FILE);
    let service_keys = Keys::generate();
    let size = PoolSize::new(2, 2, 250).unwrap();
    drop(in_turn(Box::pin(wallet::create_with(&datadir, &setup()))).await.unwrap());
    let (service, _) = in_turn(Box::pin(startup::start(&datadir, &setup(), service_keys.public_key(), size)))
        .await
        .unwrap();

    let identity = Keys::generate();
    let endpoint = Endpoint {
        identity: identity.public_key(),
        created_at: Timestamp::now(),
        identifier: String::new(),
        service: service_keys.public_key(),
        relays: vec![relay_url()],
        methods: vec![Method::Lightning, Method::Ark],
        limits: Vec::new(),
        min_vtxo: Some(VTXO_LIMITS.min),
        max_vtxos: VTXO_LIMITS.max,
        currency: None,
        max_len_message: None,
        max_len_name: None,
        pow: None,
        expiration: None,
        description: String::new(),
    };
    let started = Timestamp::from_secs(Timestamp::now().as_secs() - 1);
    let mut pipeline = Pipeline::new(service_keys.clone(), pipeline::Settings::default(), started);
    pipeline
        .add_endpoint(&identity.sign_event(endpoint.to_unsigned()).unwrap())
        .unwrap();

    let reply_keys = Keys::generate();
    let client = viewer(&reply_keys).await;
    let mut notifications = client.notifications();
    client
        .subscribe(
            Filter::new()
                .kinds([kind::WRAP, kind::STORED_WRAP])
                .pubkey(reply_keys.public_key()),
        )
        .await
        .unwrap();
    client
        .subscribe(Filter::new().kind(kind::STATUS).author(service_keys.public_key()))
        .await
        .unwrap();
    let status = |accepting: bool| {
        move |event: &Event| {
            event.kind == kind::STATUS
                && Status::from_event(event).unwrap().is_accepting(Timestamp::now()) == accepting
        }
    };

    let (commands, command_receiver) = tokio::sync::mpsc::channel(8);
    let (report_sender, _reports) = tokio::sync::mpsc::channel(256);
    // One list, as the app shares it between the sink and the overlay.
    let blocked = cheerflow_service::filter::Blocked::new(vec!["two".to_owned()]);
    let settings = Settings {
        currency: None,
        alert_age: ALERT_AGE,
        salt: [5; 32],
        blocked: blocked.clone(),
    };
    let sink = Arc::new(MockSink::new());
    let delivery = Delivery {
        sink: sink.clone(),
        settings: settings.clone(),
    };
    let (feeder, _receivers) = cheerflow_service::overlay::Feeder::new(settings, 0);
    let running = tokio::spawn(run::run(
        service,
        service_keys.clone(),
        pipeline,
        UsdRates,
        delivery,
        Some(feeder),
        size,
        None,
        command_receiver,
        report_sender,
    ));
    wait_for(&mut notifications, status(false)).await;
    commands.send(run::Command::Accept).await.unwrap();
    wait_for(&mut notifications, status(true)).await;

    let payer = Keys::generate();
    let store = cheerflow_service::overlay::store::Store::open(&ledger_path).unwrap();
    // Cheers "one two three", paid; then its message on the feed and at the
    // sink.
    let mut cheer = async || {
        let request = Request {
            payer: payer.public_key(),
            created_at: Timestamp::now(),
            service: service_keys.public_key(),
            endpoint: endpoint.coordinate(),
            reply_key: reply_keys.public_key(),
            amount: RequestAmount::Btc(Sats::new(21_000).unwrap()),
            name: Some("two three".to_owned()),
            live_event: None,
            message: "one two three".to_owned(),
        };
        let id = request.to_rumor().compute_id();
        let wrap = wrap::seal_and_wrap(
            &payer,
            request.to_rumor(),
            service_keys.public_key(),
            Timestamp::now(),
            &Randomness::generate(),
        )
        .unwrap()
        .sign(&wrap::random_bytes());
        client.send_event(&wrap).to([relay_url()]).await.unwrap();
        let reply = wait_for(&mut notifications, |event| event.kind == kind::WRAP).await;
        let reply = wrap::open(&reply_keys, &reply)
            .unwrap()
            .reply_for(service_keys.public_key(), id)
            .unwrap();
        let ReplyBody::Invoice(invoice) = reply.body else {
            panic!("not an invoice");
        };
        let posted = sink.posted().len();
        pay_ark(&invoice.ark[0].address, 21_000);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let fed = store
                .feed(None, None, 100)
                .unwrap()
                .cheers
                .into_iter()
                .filter(|cheer| cheer["message"] != "")
                .count();
            let at_sink: Vec<(String, String)> = sink.posted()[posted..]
                .iter()
                .map(|(_, post)| (post.name.clone(), post.message.clone()))
                .filter(|(_, message)| !message.is_empty())
                .collect();
            if paid(&ledger_path, &id.to_hex()).0 == "paid" && fed > 0 && !at_sink.is_empty() {
                break at_sink[0].clone();
            }
            assert!(Instant::now() < deadline, "not fed and posted in time");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    let messages = |store: &cheerflow_service::overlay::store::Store| -> Vec<(String, String)> {
        let mut latest: Vec<(String, u64, String, String)> = Vec::new();
        for cheer in store.feed(None, None, 100).unwrap().cheers {
            let id = cheer["id"].as_str().unwrap().to_owned();
            let version = cheer["version"].as_u64().unwrap();
            let entry = (id, version, cheer["name"].as_str().unwrap_or("").to_owned(), cheer["message"].as_str().unwrap().to_owned());
            match latest.iter_mut().find(|known| known.0 == entry.0) {
                Some(known) if known.1 < version => *known = entry,
                Some(_) => {}
                None => latest.push(entry),
            }
        }
        latest.sort_by_key(|entry| entry.0.clone());
        latest.into_iter().map(|(_, _, name, message)| (name, message)).collect()
    };

    let first = cheer().await;
    assert_eq!(first, ("*** three".to_owned(), "one *** three".to_owned()));
    assert_eq!(messages(&store), [("*** three".to_owned(), "one *** three".to_owned())]);

    // Mid-stream, the streamer hides "three" and stops hiding "two".
    blocked.set(vec!["three".to_owned()]);
    let second = cheer().await;
    assert_eq!(second, ("two *****".to_owned(), "one two *****".to_owned()));
    let mut fed = messages(&store);
    fed.sort();
    assert_eq!(
        fed,
        [
            ("*** three".to_owned(), "one *** three".to_owned()),
            ("two *****".to_owned(), "one two *****".to_owned()),
        ],
        "the first cheer keeps the masking it was fed with"
    );

    commands.send(run::Command::Shutdown).await.unwrap();
    wait_for(&mut notifications, status(false)).await;
    let service = running.await.unwrap().unwrap().service;
    service.wallet.stop_daemon_wait().await.unwrap();
    client.shutdown().await;
}

/// A cheer paid by Lightning is credited within seconds without Bark's
/// daemon: with the computer's clock behind, the server refuses Bark's
/// subscription to its notices, and the daemon checks only every other
/// minute, by when a held payment may have been handed back
/// (`run::LIGHTNING_CHECK_INTERVAL`).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn a_lightning_cheer_is_claimed_within_seconds() {
    let dir = TempDir::new("ln-claim");
    let datadir = dir.0.join("bark");
    let ledger_path = datadir.join(LEDGER_FILE);
    let service_keys = Keys::generate();
    let size = PoolSize::new(2, 2, 250).unwrap();
    drop(in_turn(Box::pin(wallet::create_with(&datadir, &setup()))).await.unwrap());
    let (service, _) = in_turn(Box::pin(startup::start(&datadir, &setup(), service_keys.public_key(), size)))
        .await
        .unwrap();
    // Neither the server's notice nor the daemon's check, then.
    service.wallet.stop_daemon_wait().await.unwrap();

    let identity = Keys::generate();
    let endpoint = Endpoint {
        identity: identity.public_key(),
        created_at: Timestamp::now(),
        identifier: String::new(),
        service: service_keys.public_key(),
        relays: vec![relay_url()],
        methods: vec![Method::Lightning, Method::Ark],
        limits: Vec::new(),
        min_vtxo: Some(VTXO_LIMITS.min),
        max_vtxos: VTXO_LIMITS.max,
        currency: None,
        max_len_message: None,
        max_len_name: None,
        pow: None,
        expiration: None,
        description: String::new(),
    };
    let started = Timestamp::from_secs(Timestamp::now().as_secs() - 1);
    let mut pipeline = Pipeline::new(service_keys.clone(), pipeline::Settings::default(), started);
    pipeline
        .add_endpoint(&identity.sign_event(endpoint.to_unsigned()).unwrap())
        .unwrap();

    let reply_keys = Keys::generate();
    let client = viewer(&reply_keys).await;
    let mut notifications = client.notifications();
    client
        .subscribe(
            Filter::new()
                .kinds([kind::WRAP, kind::STORED_WRAP])
                .pubkey(reply_keys.public_key()),
        )
        .await
        .unwrap();
    client
        .subscribe(Filter::new().kind(kind::STATUS).author(service_keys.public_key()))
        .await
        .unwrap();
    let status = |accepting: bool| {
        move |event: &Event| {
            event.kind == kind::STATUS
                && Status::from_event(event).unwrap().is_accepting(Timestamp::now()) == accepting
        }
    };

    let (commands, command_receiver) = tokio::sync::mpsc::channel(8);
    let (report_sender, _reports) = tokio::sync::mpsc::channel(256);
    let settings = Settings {
        currency: None,
        alert_age: ALERT_AGE,
        salt: [5; 32],
        blocked: cheerflow_service::filter::Blocked::default(),
    };
    let delivery = Delivery {
        sink: Arc::new(MockSink::new()),
        settings,
    };
    let running = tokio::spawn(run::run(
        service,
        service_keys.clone(),
        pipeline,
        UsdRates,
        delivery,
        None,
        size,
        None,
        command_receiver,
        report_sender,
    ));
    wait_for(&mut notifications, status(false)).await;
    commands.send(run::Command::Accept).await.unwrap();
    wait_for(&mut notifications, status(true)).await;

    let payer = Keys::generate();
    let request = Request {
        payer: payer.public_key(),
        created_at: Timestamp::now(),
        service: service_keys.public_key(),
        endpoint: endpoint.coordinate(),
        reply_key: reply_keys.public_key(),
        amount: RequestAmount::Btc(Sats::new(21_000).unwrap()),
        name: Some("Ada".to_owned()),
        live_event: None,
        message: "by Lightning".to_owned(),
    };
    let id = request.to_rumor().compute_id();
    let wrap = wrap::seal_and_wrap(
        &payer,
        request.to_rumor(),
        service_keys.public_key(),
        Timestamp::now(),
        &Randomness::generate(),
    )
    .unwrap()
    .sign(&wrap::random_bytes());
    client.send_event(&wrap).to([relay_url()]).await.unwrap();
    let reply = wait_for(&mut notifications, |event| event.kind == kind::WRAP).await;
    let reply = wrap::open(&reply_keys, &reply)
        .unwrap()
        .reply_for(service_keys.public_key(), id)
        .unwrap();
    let ReplyBody::Invoice(invoice) = reply.body else {
        panic!("not an invoice");
    };
    let bolt11 = invoice.bolt11.unwrap();

    // The payment settles once the wallet claims it.
    let paying = Instant::now();
    let mut paid_by = script(&["pay-invoice", bolt11.as_str()])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = paying + Duration::from_secs(20);
    while paid(&ledger_path, &id.to_hex()).0 != "paid" {
        assert!(Instant::now() < deadline, "not credited within 20 s of paying");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    eprintln!("credited {:?} after paying", paying.elapsed());
    assert!(paid_by.wait().unwrap().success());

    commands.send(run::Command::Shutdown).await.unwrap();
    wait_for(&mut notifications, status(false)).await;
    running.await.unwrap().unwrap();
    client.shutdown().await;
}

/// The payer side, as the cheer page runs it (`cheerflow-payer`): the link
/// resolved from the relay and watched (the service starting to accept, a
/// newer endpoint, pausing), a USD request with the endpoint's proof of
/// work, its invoice, then the payment's acknowledgement and receipt.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn a_payer_cheers_from_a_link() {
    use cheerflow_payer::clock::Clock;
    use cheerflow_payer::form::{self, Precheck};
    use cheerflow_payer::link::Link;
    use cheerflow_payer::pow::BlockingMiner;
    use cheerflow_payer::resolve;
    use cheerflow_payer::send::{self, Draft, GIVE_UP, Received};
    use cheerflow_payer::watch::Watch;
    use nostr::nips::nip19::{Nip19Coordinate, ToBech32};

    let dir = TempDir::new("payer");
    let datadir = dir.0.join("bark");
    let service_keys = Keys::generate();
    let size = PoolSize::new(2, 2, 250).unwrap();
    drop(in_turn(Box::pin(wallet::create_with(&datadir, &setup()))).await.unwrap());
    let (service, _) = in_turn(Box::pin(startup::start(&datadir, &setup(), service_keys.public_key(), size)))
        .await
        .unwrap();

    let usd = cheerflow_proto::amount::Denomination::parse("USD").unwrap();
    let identity = Keys::generate();
    let endpoint = Endpoint {
        identity: identity.public_key(),
        created_at: Timestamp::now(),
        identifier: "main".to_owned(),
        service: service_keys.public_key(),
        relays: vec![relay_url()],
        methods: vec![Method::Lightning, Method::Ark],
        limits: Vec::new(),
        min_vtxo: Some(VTXO_LIMITS.min),
        max_vtxos: VTXO_LIMITS.max,
        currency: Some(usd),
        max_len_message: Some(500),
        max_len_name: Some(50),
        pow: Some(8),
        expiration: None,
        description: String::new(),
    };
    let event = identity.sign_event(endpoint.to_unsigned()).unwrap();
    let publisher = viewer(&Keys::generate()).await;
    publisher
        .send_event(&event)
        .to([relay_url()])
        .await
        .unwrap();
    publisher.shutdown().await;
    let started = Timestamp::from_secs(Timestamp::now().as_secs() - 1);
    let mut pipeline = Pipeline::new(service_keys.clone(), pipeline::Settings::default(), started);
    pipeline.add_endpoint(&event).unwrap();

    let (commands, command_receiver) = tokio::sync::mpsc::channel(8);
    let (report_sender, _reports) = tokio::sync::mpsc::channel(256);
    let delivery = Delivery {
        sink: MockSink::new(),
        settings: Settings {
            currency: None,
            alert_age: ALERT_AGE,
            salt: [5; 32],
            blocked: cheerflow_service::filter::Blocked::default(),
        },
    };
    let running = tokio::spawn(run::run(
        service,
        service_keys.clone(),
        pipeline,
        UsdRates,
        delivery,
        None,
        size,
        None,
        command_receiver,
        report_sender,
    ));

    // The link, as `serve` prints it, resolved from the relay before the
    // service accepts; the page, watching, sees it start.
    let naddr = Nip19Coordinate::new(endpoint.coordinate(), [relay_url()])
        .to_bech32()
        .unwrap();
    let link = Link::parse(&format!("?e={naddr}")).unwrap();
    let resolved = resolve::resolve(&link, Timestamp::now()).await.unwrap();
    assert!(!resolved.accepting(Timestamp::now()));
    let mut watch = Watch::start(&link, resolved).await;
    commands.send(run::Command::Accept).await.unwrap();
    let resolved = watch_until(&mut watch, "accepting", |resolved| {
        resolved.accepting(Timestamp::now())
    })
    .await;
    assert_eq!(resolved.endpoint, endpoint);
    assert_eq!(resolved.live, None);
    // No profile yet: the page says just "Cheer". The streamer's profile
    // then arrives while it watches.
    assert_eq!(resolved.streamer_name(), None);
    cheerflow_service::profile::publish(&identity, "Ada", &[relay_url()])
        .await
        .unwrap();
    watch_until(&mut watch, "the streamer's name", |resolved| {
        resolved.streamer_name().as_deref() == Some("Ada")
    })
    .await;

    // The form, then the request.
    let amount = form::read_amount("2.1", usd).unwrap();
    assert_eq!(
        form::precheck(&resolved.endpoint, &amount, |_| None),
        Precheck::Send
    );
    let (name, message) = form::check_text(&resolved.endpoint, " Ada ", "gm").unwrap();
    let draft = Draft {
        amount,
        name,
        message,
        live_event: None,
    };
    let mut pending = send::send(
        &resolved.endpoint,
        &draft,
        Clock::default(),
        None,
        &mut BlockingMiner,
    )
    .await
    .unwrap();
    assert_eq!(pending.accepted, vec![relay_url()]);
    let Some(Received::Reply(reply)) = pending.next(GIVE_UP).await else {
        panic!("no reply");
    };
    let ReplyBody::Invoice(invoice) = reply.body.clone() else {
        panic!("not an invoice: {reply:?}");
    };
    // 2.10 USD at 100,000 USD per BTC.
    assert_eq!(invoice.amount.get(), 2_100);
    // The page's checks pass on regtest; as mainnet, they warn.
    let check = |network| {
        cheerflow_payer::verify::check(
            invoice.clone(),
            reply.created_at,
            &draft.amount,
            &resolved.endpoint,
            network,
            |_| None,
        )
        .unwrap()
    };
    let checked = check(Network::Regtest);
    assert_eq!(checked.warnings, []);
    assert!(checked.lightning.is_some() && checked.ark.len() == 1);
    assert_eq!(
        check(Network::Bitcoin).warnings,
        [cheerflow_payer::verify::Warning::Network]
    );
    // The pay screen: the combined QR first, carrying both destinations,
    // and the memo the viewer's wallet shows.
    {
        use cheerflow_payer::pay::{self, Tab};
        assert_eq!(
            pay::tabs(&checked),
            [Tab::Combined, Tab::Lightning, Tab::Ark(0)]
        );
        let bolt11 = checked.lightning.as_ref().unwrap();
        let combined = pay::destination(&checked, Tab::Combined, invoice.amount)
            .unwrap()
            .qr;
        assert_eq!(
            combined,
            format!(
                "bitcoin:?amount=0.000021&lightning={}&ark={}",
                bolt11.as_str(),
                checked.ark[0].address
            )
        );
        assert!(
            pay::bolt11_description(bolt11).is_some_and(|memo| memo.starts_with("Cheer for ")),
            "{bolt11:?}"
        );
        assert_eq!(
            pay::ark_advice(&resolved.endpoint).as_deref(),
            Some("Pay from Ark in one payment.")
        );
    }

    // Paid by Ark: acknowledged, with a receipt, once credited. The payer's
    // wallet may send several VTXOs, credited one pass at a time; for the
    // pilot all of them count.
    pay_ark(&invoice.ark[0].address, 2_100);
    let mut acks = Vec::new();
    let (receipt, counted) = loop {
        match pending.next(Duration::from_secs(30)).await {
            Some(Received::Acknowledgement(ack)) => {
                acks.push(ack.clone());
                let received: u64 = ack.payments.iter().map(|p| p.amount.get()).sum();
                if let Some(Ok(receipt)) = ack.receipt()
                    && receipt.status == ReceiptStatus::Accepted
                    && received == 2_100
                {
                    break (receipt, ack.total());
                }
            }
            Some(Received::Reply(reply)) => panic!("a second reply: {reply:?}"),
            None => panic!("no acknowledgement in time"),
        }
    };
    assert_eq!(receipt.request, pending.request);
    assert_eq!((receipt.total.get(), counted.get()), (2_100, 2_100));

    // What the page makes of them: accepted, with the receipt to save, and
    // nothing left to pay.
    use cheerflow_payer::history::{self, Entry};
    use cheerflow_payer::outcome::{self, Outcome};
    let outcome = Outcome::of(&acks).unwrap();
    assert!(outcome.accepted(), "{outcome:?}");
    assert_eq!(outcome.problems, Vec::<String>::new());
    assert_eq!(outcome.receipt.as_ref().unwrap().0, receipt);
    let payable = outcome::payable(&checked, Some(&outcome), &resolved.endpoint);
    assert!(payable.checked.lightning.is_none() && payable.checked.ark.is_empty());

    // Later, from the history: "check for receipts" finds them again with
    // the reply key alone, the page having closed.
    let mut entry = Entry::new(pending.request, &resolved.event, &draft, Timestamp::now());
    entry.set_invoice(&reply, pending.reply_keys());
    let lookup = entry.lookup().unwrap();
    pending.close().await;
    let found = history::check_for_receipts(&lookup).await;
    assert!(!found.is_empty());
    for ack in &found {
        entry.add_acknowledgement(ack);
    }
    assert!(entry.outcome().unwrap().accepted());
    assert_eq!(entry.state(Timestamp::now()), "accepted");

    // Still watching: a newer endpoint, then the streamer pausing.
    let newer = Endpoint {
        created_at: Timestamp::from_secs(endpoint.created_at.as_secs() + 1).max(Timestamp::now()),
        description: "Updated".to_owned(),
        ..endpoint.clone()
    };
    // Through the service, as renewal and changed settings send it.
    let (reply, answer) = tokio::sync::oneshot::channel();
    let event = identity.sign_event(newer.to_unsigned()).unwrap();
    commands
        .send(run::Command::Publish(Box::new(event), reply))
        .await
        .unwrap();
    let rejected = answer.await.unwrap().unwrap();
    assert!(rejected.is_empty(), "{rejected:?}");
    let updated = watch_until(&mut watch, "updated", |resolved| {
        resolved.endpoint.description == "Updated"
    })
    .await;
    assert_eq!(updated.endpoint, newer);
    assert!(updated.accepting(Timestamp::now()));
    commands.send(run::Command::Pause).await.unwrap();
    watch_until(&mut watch, "paused", |resolved| {
        !resolved.accepting(Timestamp::now())
    })
    .await;
    watch.close().await;

    commands.send(run::Command::Shutdown).await.unwrap();
    let service = running.await.unwrap().unwrap().service;
    service.wallet.stop_daemon_wait().await.unwrap();
}

/// What `watch` shows once `done` holds, waiting at most 25 s for it.
async fn watch_until(
    watch: &mut cheerflow_payer::watch::Watch,
    what: &str,
    done: impl Fn(&cheerflow_payer::resolve::Resolved) -> bool,
) -> cheerflow_payer::resolve::Resolved {
    let wait = async {
        while !done(watch.current()) {
            watch.changed(cheerflow_payer::clock::Clock::default()).await;
        }
        watch.current().clone()
    };
    tokio::time::timeout(Duration::from_secs(25), wait)
        .await
        .unwrap_or_else(|_| panic!("never {what}"))
}

/// Out-of-round funds (`cheerflow-wallet.md` §3.12): an Ark payment waits
/// while accepting (below the higher threshold), is refreshed on pause
/// (above the lower one), and the refresh completes in the next round.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn refreshes_out_of_round_funds_on_pause() {
    let dir = TempDir::new("refresh");
    let datadir = dir.0.join("bark");
    let service_keys = Keys::generate();
    let size = PoolSize::new(2, 2, 250).unwrap();
    drop(in_turn(Box::pin(wallet::create_with(&datadir, &setup()))).await.unwrap());
    let (service, _) = in_turn(Box::pin(startup::start(&datadir, &setup(), service_keys.public_key(), size)))
        .await
        .unwrap();
    let address = service.wallet.new_address().await.unwrap().to_string();

    let identity = Keys::generate();
    let endpoint = Endpoint {
        identity: identity.public_key(),
        created_at: Timestamp::now(),
        identifier: "main".to_owned(),
        service: service_keys.public_key(),
        relays: vec![relay_url()],
        methods: vec![Method::Ark],
        limits: Vec::new(),
        min_vtxo: Some(VTXO_LIMITS.min),
        max_vtxos: VTXO_LIMITS.max,
        currency: None,
        max_len_message: Some(500),
        max_len_name: Some(50),
        pow: None,
        expiration: None,
        description: String::new(),
    };
    let event = identity.sign_event(endpoint.to_unsigned()).unwrap();
    let started = Timestamp::from_secs(Timestamp::now().as_secs() - 1);
    let mut pipeline = Pipeline::new(service_keys.clone(), pipeline::Settings::default(), started);
    pipeline.add_endpoint(&event).unwrap();

    let (commands, command_receiver) = tokio::sync::mpsc::channel(8);
    let (report_sender, mut reports) = tokio::sync::mpsc::channel(256);
    let delivery = Delivery {
        sink: MockSink::new(),
        settings: Settings {
            currency: None,
            alert_age: ALERT_AGE,
            salt: [5; 32],
            blocked: cheerflow_service::filter::Blocked::default(),
        },
    };
    let running = tokio::spawn(run::run(
        service,
        service_keys.clone(),
        pipeline,
        UsdRates,
        delivery,
        None,
        size,
        None,
        command_receiver,
        report_sender,
    ));
    commands.send(run::Command::Accept).await.unwrap();

    // The loop checks every maintenance interval (30 s).
    let out_of_round = |wanted: fn(u64, u64) -> bool| {
        move |report: &Report| {
            matches!(report, Report::OutOfRound { waiting, refreshing } if wanted(*waiting, *refreshing))
        }
    };
    pay_ark(&address, 21_000);
    wait_report(&mut reports, "waiting while accepting", out_of_round(|waiting, refreshing| {
        waiting >= 21_000 && refreshing == 0
    }))
    .await;

    commands.send(run::Command::Pause).await.unwrap();
    wait_report(&mut reports, "refreshing on pause", out_of_round(|_, refreshing| {
        refreshing >= 21_000
    }))
    .await;

    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        assert!(Instant::now() < deadline, "the refresh didn't complete");
        assert!(script(&["round"]).stdout(Stdio::null()).status().unwrap().success());
        let mined = script(&["mine", "1"]).stdout(Stdio::null()).status().unwrap();
        assert!(mined.success());
        let settled = tokio::time::timeout(
            Duration::from_secs(40),
            wait_report(&mut reports, "nothing waiting", out_of_round(|waiting, refreshing| {
                waiting == 0 && refreshing == 0
            })),
        )
        .await;
        if settled.is_ok() {
            break;
        }
    }

    commands.send(run::Command::Shutdown).await.unwrap();
    let service = running.await.unwrap().unwrap().service;
    service.wallet.stop_daemon_wait().await.unwrap();
}

/// Waits up to 90 s for a report matching `wanted`.
async fn wait_report(
    reports: &mut tokio::sync::mpsc::Receiver<Report>,
    what: &str,
    wanted: impl Fn(&Report) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, reports.recv()).await {
            Ok(Some(report)) if wanted(&report) => return,
            Ok(Some(_)) => {}
            Ok(None) => panic!("the loop stopped while waiting for {what}"),
            Err(_) => panic!("no {what} within 90 s"),
        }
    }
}

/// A proxy in front of the stack's bitcoind that, while `blocked`, answers
/// `getrawtransaction` with a JSON-RPC error and passes everything else on.
/// Bark validates a recovered VTXO against its anchor transaction, so a
/// recovery through it parks until it's unblocked.
struct ChainGate {
    url: String,
    blocked: Arc<std::sync::atomic::AtomicBool>,
    /// The requests it has refused.
    refused: Arc<std::sync::atomic::AtomicUsize>,
}

impl ChainGate {
    async fn start(upstream: &str) -> ChainGate {
        let upstream = upstream
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_owned();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let blocked = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let refused = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (gate, count) = (blocked.clone(), refused.clone());
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let upstream = upstream.clone();
                let (blocked, refused) = (gate.clone(), count.clone());
                tokio::spawn(async move {
                    let _ = ChainGate::serve(client, &upstream, &blocked, &refused).await;
                });
            }
        });
        ChainGate {
            url,
            blocked,
            refused,
        }
    }

    fn refused(&self) -> usize {
        self.refused.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn unblock(&self) {
        self.blocked
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// One client connection: each request is read whole, then answered
    /// here or passed to bitcoind over a connection of its own.
    async fn serve(
        mut client: tokio::net::TcpStream,
        upstream: &str,
        blocked: &std::sync::atomic::AtomicBool,
        refused: &std::sync::atomic::AtomicUsize,
    ) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;
        let mut client_buf = Vec::new();
        let mut bitcoind: Option<tokio::net::TcpStream> = None;
        let mut bitcoind_buf = Vec::new();
        loop {
            let Some(request) = read_http(&mut client, &mut client_buf).await? else {
                return Ok(());
            };
            let body = &request[http_head_len(&request)..];
            if blocked.load(std::sync::atomic::Ordering::SeqCst)
                && body
                    .windows(b"getrawtransaction".len())
                    .any(|window| window == b"getrawtransaction")
            {
                let id = serde_json::from_slice::<serde_json::Value>(body)
                    .ok()
                    .and_then(|request| request.get("id").cloned())
                    .unwrap_or(serde_json::Value::Null);
                let answer = serde_json::json!({
                    "result": null,
                    "error": { "code": -1, "message": "blocked by the test" },
                    "id": id,
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{answer}",
                    answer.len()
                );
                client.write_all(response.as_bytes()).await?;
                refused.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                continue;
            }
            if bitcoind.is_none() {
                bitcoind = Some(tokio::net::TcpStream::connect(upstream).await?);
                bitcoind_buf.clear();
            }
            let stream = bitcoind.as_mut().unwrap();
            stream.write_all(&request).await?;
            match read_http(stream, &mut bitcoind_buf).await? {
                Some(response) => client.write_all(&response).await?,
                None => return Ok(()),
            }
        }
    }
}

/// The length of an HTTP message's head, through its blank line.
fn http_head_len(message: &[u8]) -> usize {
    message
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|at| at + 4)
        .unwrap_or(message.len())
}

/// Reads one HTTP/1.1 message (head and `Content-Length` body) from
/// `stream`, keeping what follows it in `buf`; `None` at a clean close.
async fn read_http(
    stream: &mut tokio::net::TcpStream,
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<Vec<u8>>> {
    use tokio::io::AsyncReadExt;
    loop {
        if let Some(at) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..at]).to_ascii_lowercase();
            assert!(
                !head.contains("transfer-encoding: chunked"),
                "the chain gate reads Content-Length bodies only"
            );
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map(|value| value.trim().parse::<usize>().unwrap())
                .unwrap_or(0);
            let total = at + 4 + length;
            if buf.len() >= total {
                let rest = buf.split_off(total);
                return Ok(Some(std::mem::replace(buf, rest)));
            }
        }
        let mut chunk = [0u8; 16 * 1024];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..read]);
    }
}

/// A recovery from the words that parks (Bark 0.9): restored while the
/// restored wallet's bitcoind can't give the VTXO's anchor transaction, it
/// is prepared in progress with the payment still missing, the loop reports
/// it so at start, and once the chain answers, the loop's maintenance
/// drives it to the end (Bark's daemon tries only at its start), reports
/// it finished, and the funds are spendable.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn a_stalled_recovery_is_reported_until_it_finishes() {
    use cheerflow_service::host::{ACCOUNT, ROTATION};
    use cheerflow_service::keys;
    use cheerflow_service::ledger::BackupWhy;
    use cheerflow_service::restore::{self, Recovering};

    let dir = TempDir::new("stalled-recovery");
    let size = PoolSize::new(2, 2, 250).unwrap();

    // The live wallet: one Ark payment, then a backup.
    let live = dir.0.join("live");
    drop(in_turn(Box::pin(wallet::create_with(&live, &setup()))).await.unwrap());
    let mnemonic = wallet::mnemonic(&live).unwrap();
    let derived = keys::derive(&mnemonic, Network::Regtest, ACCOUNT, ROTATION).unwrap();
    let service_keys = derived.service.clone();
    let (service, _) = in_turn(Box::pin(startup::start(&live, &setup(), service_keys.public_key(), size)))
        .await
        .unwrap();
    let address = service.wallet.new_address().await.unwrap().to_string();
    pay_ark(&address, 21_000);
    let deadline = Instant::now() + Duration::from_secs(30);
    while service.wallet.balance().await.unwrap().spendable.to_sat() != 21_000 {
        assert!(Instant::now() < deadline, "the payment never arrived");
        service.wallet.sync().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let mut backups = Backups::new(
        &live,
        BackupKey::new(derived.backup),
        Network::Regtest,
        &service.ledger,
    )
    .unwrap();
    let file = backups
        .take(&service.ledger, BackupWhy::Quit, Timestamp::now().as_secs())
        .unwrap()
        .files
        .remove(0);
    service.wallet.stop_daemon_wait().await.unwrap();
    drop(service);

    // The restore, with the anchor transaction out of reach.
    let gate = ChainGate::start(&stack()["REGTEST_BITCOIND_URL"]).await;
    let gated = {
        let mut gated = setup();
        gated.config.bitcoind_address = Some(gate.url.clone());
        gated
    };
    let fresh = dir.0.join("fresh");
    let prepared = in_turn(Box::pin(restore::prepare(&fresh, &gated, &mnemonic, &file)))
        .await
        .unwrap();
    eprintln!("prepared: {:?}", prepared.recovery);
    assert!(prepared.recovery.in_progress, "{:?}", prepared.recovery);
    // One payment may be more than one VTXO: a 0.9 payer isolates dust.
    assert!(prepared.recovery.failed >= 1);
    assert_eq!(prepared.recovery.failed_sats, 21_000);
    assert!(prepared.recovery.complete(), "left to the wallet's syncs");
    let fresh = restore::install(&fresh, &prepared.dir, None).unwrap().live;

    let (service, _) = in_turn(Box::pin(startup::start(&fresh, &gated, service_keys.public_key(), size)))
        .await
        .unwrap();
    let missing = Recovering {
        missing: prepared.recovery.failed,
        missing_sats: 21_000,
        abandoned: 0,
        abandoned_sats: 0,
    };
    assert_eq!(
        Recovering::read(&service.wallet).await.unwrap(),
        Some(missing)
    );
    assert_eq!(service.wallet.balance().await.unwrap().spendable.to_sat(), 0);

    let (commands, command_receiver) = tokio::sync::mpsc::channel(8);
    let (report_sender, mut reports) = tokio::sync::mpsc::channel(256);
    // The loop needs an endpoint, for its relay.
    let identity = Keys::generate();
    let endpoint = Endpoint {
        identity: identity.public_key(),
        created_at: Timestamp::now(),
        identifier: "main".to_owned(),
        service: service_keys.public_key(),
        relays: vec![relay_url()],
        methods: vec![Method::Ark],
        limits: Vec::new(),
        min_vtxo: Some(VTXO_LIMITS.min),
        max_vtxos: VTXO_LIMITS.max,
        currency: None,
        max_len_message: Some(500),
        max_len_name: Some(50),
        pow: None,
        expiration: None,
        description: String::new(),
    };
    let event = identity.sign_event(endpoint.to_unsigned()).unwrap();
    let mut pipeline = Pipeline::new(
        service_keys.clone(),
        pipeline::Settings::default(),
        Timestamp::now(),
    );
    pipeline.add_endpoint(&event).unwrap();
    let delivery = Delivery {
        sink: MockSink::new(),
        settings: Settings {
            currency: None,
            alert_age: ALERT_AGE,
            salt: [5; 32],
            blocked: cheerflow_service::filter::Blocked::default(),
        },
    };
    let running = tokio::spawn(run::run(
        service,
        service_keys.clone(),
        pipeline,
        UsdRates,
        delivery,
        None,
        size,
        None,
        command_receiver,
        report_sender,
    ));
    wait_report(&mut reports, "the recovery in progress", |report| {
        matches!(report, Report::Recovery(progress)
            if progress.pending == Some(missing) && progress.finished.is_none())
    })
    .await;

    // The chain answers only once Bark has been refused again after the
    // daemon's start, so only a later attempt can finish it. The loop
    // drives it every maintenance interval (30 s).
    let refused = gate.refused();
    let deadline = Instant::now() + Duration::from_secs(90);
    while gate.refused() == refused {
        assert!(Instant::now() < deadline, "no attempt after the start");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    gate.unblock();
    wait_report(&mut reports, "the recovery finished", |report| {
        matches!(report, Report::Recovery(progress)
            if progress.pending.is_none() && progress.finished == Some(missing))
    })
    .await;

    commands.send(run::Command::Shutdown).await.unwrap();
    let service = running.await.unwrap().unwrap().service;
    assert_eq!(
        service.wallet.balance().await.unwrap().spendable.to_sat(),
        21_000
    );
    service.wallet.stop_daemon_wait().await.unwrap();
}

/// Runs one of the stack's commands and returns what it printed.
fn script_output(args: &[&str]) -> String {
    let output = script(args).output().unwrap();
    assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// The streamer's sends: over Ark to another wallet, by Lightning to the
/// payer's node and on-chain to the miner, each worked out first, then
/// made; and what's refused before anything is sent.
#[test]
#[ignore = "needs the regtest stack"]
fn sends_funds_out() {
    // Polling Bark's payments takes more than the 2 MiB a thread gets by
    // default, in a debug build; the app gives its service threads
    // SERVICE_STACK too.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async { tokio::spawn(sends_funds_out_inner()).await.unwrap() });
}

async fn sends_funds_out_inner() {
    use cheerflow_service::send::{self, Kind};

    let dir = TempDir::new("send");
    let wallet = in_turn(Box::pin(wallet::create_with(&dir.0.join("from"), &setup())))
        .await
        .unwrap();
    let other = in_turn(Box::pin(wallet::create_with(&dir.0.join("to"), &setup())))
        .await
        .unwrap();

    // Funds: by Ark, and by Lightning, which also gives the Ark server's
    // node the liquidity to pay out by Lightning: its channel to the payer
    // has a 500,000 sat reserve, which it must hold more than to pay.
    let address = wallet.new_address().await.unwrap().to_string();
    pay_ark(&address, 100_000);
    let invoice = wallet
        .bolt11_invoice(Amount::from_sat(600_000), Some("funds".to_owned()), None)
        .await
        .unwrap();
    let mut payer = script(&["pay-invoice", &invoice.to_string()])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(90);
    while wallet.balance().await.unwrap().spendable.to_sat() < 700_000 {
        assert!(Instant::now() < deadline, "not funded in time");
        wallet.sync().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(payer.wait().unwrap().success());

    // Refused, sending nothing.
    let refused = |error: &anyhow::Error| format!("{error:#}");
    let too_much = send::quote(&wallet, &other.new_address().await.unwrap().to_string(), Some(10_000_000))
        .await
        .unwrap_err();
    assert!(refused(&too_much).contains("can be spent now"));
    let no_amount = send::quote(&wallet, &other.new_address().await.unwrap().to_string(), None)
        .await
        .unwrap_err();
    assert!(refused(&no_amount).contains("Type the amount"));
    // A mainnet address (BIP 173's example).
    let mainnet = send::quote(&wallet, "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4", Some(1_000))
        .await
        .unwrap_err();
    assert!(refused(&mainnet).contains("another network"), "{mainnet:?}");
    let lightning_address = send::quote(&wallet, "someone@example.com", Some(1_000)).await;
    assert!(lightning_address.is_err(), "{lightning_address:?}");
    let invoice = script_output(&["ln-payer", "invoice", "20000sat", &format!("send-{}", std::process::id()), "cheerflow send test"]);
    let bolt11 = serde_json::from_str::<serde_json::Value>(&invoice).unwrap()["bolt11"]
        .as_str()
        .unwrap()
        .to_owned();
    let mismatch = send::quote(&wallet, &bolt11, Some(1_000)).await.unwrap_err();
    assert!(refused(&mismatch).contains("asks for 20000 sats"), "{mismatch:?}");
    assert_eq!(wallet.balance().await.unwrap().spendable.to_sat(), 700_000);

    // Ark.
    let to = other.new_address().await.unwrap().to_string();
    let quote = send::quote(&wallet, &to, Some(30_000)).await.unwrap();
    assert_eq!((quote.kind, quote.amount, quote.destination.as_str()), (Kind::Ark, 30_000, to.as_str()));
    send::send(&wallet, &quote).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while other.balance().await.unwrap().spendable.to_sat() < 30_000 {
        assert!(Instant::now() < deadline, "the Ark payment didn't arrive");
        other.sync().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    // Lightning, the amount from the invoice; the same amount typed is fine.
    let quote = send::quote(&wallet, &bolt11, None).await.unwrap();
    assert_eq!((quote.kind, quote.amount), (Kind::Lightning, 20_000));
    assert_eq!(send::quote(&wallet, &bolt11, Some(20_000)).await.unwrap(), quote);
    let sent = send::send(&wallet, &quote).await.unwrap();
    assert_eq!(sent.reference.len(), 64, "a payment hash: {sent:?}");
    let paid = script_output(&["ln-payer", "listinvoices", &format!("send-{}", std::process::id())]);
    assert!(paid.contains("\"status\": \"paid\""), "{paid}");

    // On-chain, as a BIP 321 URI with its own amount, the address where
    // wallets put it (which Bark 0.9 doesn't read itself).
    let onchain = script_output(&["bitcoin-cli", "-rpcwallet=miner", "getnewaddress"]);
    let uri = format!("bitcoin:{onchain}?amount=0.0004&label=savings");
    let quote = send::quote(&wallet, &uri, None).await.unwrap();
    assert_eq!((quote.kind, quote.amount, quote.note.as_deref()), (Kind::Onchain, 40_000, Some("savings")));
    assert!(quote.fee > 0, "an on-chain fee: {quote:?}");
    let sent = send::send(&wallet, &quote).await.unwrap();
    assert_eq!(sent.reference.len(), 64, "a txid: {sent:?}");
    let left = wallet.balance().await.unwrap();
    eprintln!("left after sending: {left:?}");
    assert!(left.spendable.to_sat() <= 700_000 - 30_000 - 20_000 - 40_000);
}
