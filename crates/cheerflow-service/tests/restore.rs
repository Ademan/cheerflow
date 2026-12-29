//! What Bark 0.8.0 does with a database restored from a backup, on the
//! regtest stack (`contrib/regtest/regtest up`). The planning repo's
//! `backups-proposal.md` §3a reads the same from Bark's source; these pin it
//! down, so a Bark upgrade that changes it is noticed.
//!
//! Backups are taken as the proposal says, with `VACUUM INTO` while the
//! wallet is open. Run with `cargo test -p cheerflow-service --test restore
//! -- --ignored --nocapture` to see what each step finds.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bark::onchain::OnchainWallet;
use bark::persist::BarkPersister;
use bark::persist::sqlite::SqliteClient;
use bark::secret::Secret;
use bark::{Config, OpenWalletArgs, Wallet, WalletSeed};
use bitcoin::{Amount, Network};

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

fn config() -> Config {
    let stack = stack();
    Config {
        server_address: stack["REGTEST_ARK_URL"].clone(),
        bitcoind_address: Some(stack["REGTEST_BITCOIND_URL"].clone()),
        bitcoind_user: Some(stack["REGTEST_BITCOIND_USER"].clone()),
        bitcoind_pass: Some(Secret::new(stack["REGTEST_BITCOIND_PASS"].clone())),
        ..Config::network_default(Network::Regtest)
    }
}

/// Bark 0.9 runs one recovery from seed per process, not per wallet: its
/// action locks are keyed by name only, in a process-wide table. It starts a
/// recovery whenever it creates a wallet, and every sync takes the same lock
/// to resume one. Two tests doing either at once refuse the other's recovery
/// ("a recovery from seed is already running", or a wallet created with
/// nothing recovered). So creating or restoring a wallet and starting the
/// service, which syncs, take turns. Plain syncs don't: they hold Bark's lock
/// for moments, and waiting behind a refresh's turn made Lightning payments
/// time out. Refreshes take turns too (see where they do).
static BARK_TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

/// Opens the wallet in `datadir` with `mnemonic`, without Bark's daemon, so
/// nothing syncs until the test says so. With `create`, Bark creates the
/// database and runs its recovery from the seed, as for a new wallet.
async fn open(datadir: &Path, mnemonic: &bip39::Mnemonic, create: bool) -> Wallet {
    std::fs::create_dir_all(datadir).unwrap();
    let db: Arc<dyn BarkPersister> =
        Arc::new(SqliteClient::open(datadir.join("db.sqlite")).unwrap());
    let onchain = OnchainWallet::load_or_create(Network::Regtest, mnemonic.to_seed(""), db.clone())
        .await
        .unwrap();
    let _turn = BARK_TURN.lock().await;
    Wallet::open(
        Network::Regtest,
        WalletSeed::new_from_mnemonic(Network::Regtest, mnemonic),
        config(),
        OpenWalletArgs {
            run_daemon: false,
            datadir: Some(datadir.to_owned()),
            persister: Some(db),
            onchain: Some(Arc::new(tokio::sync::RwLock::new(onchain))),
            create_if_not_exists: create,
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

/// A backup of the wallet's database, as the proposal takes it: `VACUUM
/// INTO` from a connection of its own, while the wallet is open.
fn backup(datadir: &Path, to: &Path) {
    let conn = rusqlite::Connection::open(datadir.join("db.sqlite")).unwrap();
    conn.execute("VACUUM INTO ?1", [to.to_str().unwrap()])
        .unwrap();
}

/// A wallet directory holding `backup` as its database.
fn restore(backup: &Path, datadir: &Path) {
    std::fs::create_dir_all(datadir).unwrap();
    std::fs::copy(backup, datadir.join("db.sqlite")).unwrap();
}

fn script(args: &[&str]) -> Command {
    let mut command = Command::new(&stack()["REGTEST_SCRIPT"]);
    command.args(args);
    command
}

/// The stack's payer is one Bark wallet, so tests take turns with it.
static PAYER: Mutex<()> = Mutex::new(());

fn pay_ark(address: &str, sats: u64) {
    let _turn = PAYER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let status = script(&["pay-ark", address, &format!("{sats} sat")])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "paying {address}");
}

fn payer_address() -> ark::Address {
    let _turn = PAYER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let output = script(&["bark", "address"]).output().unwrap();
    assert!(output.status.success());
    ark::Address::from_str(String::from_utf8(output.stdout).unwrap().trim()).unwrap()
}

/// `work` in turn ([`BARK_TURN`]): for creating or restoring a wallet, so
/// Bark runs a recovery, and for starting the service, which syncs. Boxed:
/// `startup::start`'s future is large, and held inline it overflows a test
/// thread's stack.
async fn in_turn<F: std::future::Future>(work: std::pin::Pin<Box<F>>) -> F::Output {
    let _turn = BARK_TURN.lock().await;
    work.await
}

/// [`restore::prepare`] in turn, tried again while Bark refuses its
/// recovery because another wallet in this process holds the lock: a running
/// service's daemon syncs once as it starts, outside any turn. The app tells
/// the streamer to try again in this case; nothing was kept.
///
/// [`restore::prepare`]: cheerflow_service::restore::prepare
async fn prepare_retrying(
    dir: &Path,
    setup: &cheerflow_service::wallet::Setup,
    mnemonic: &bip39::Mnemonic,
    file: &Path,
) -> Result<cheerflow_service::restore::Prepared, cheerflow_service::restore::Failed> {
    use cheerflow_service::restore::{self, Failed};
    let mut tries = 0;
    loop {
        let prepared = in_turn(Box::pin(restore::prepare(dir, setup, mnemonic, file))).await;
        tries += 1;
        match prepared {
            Err(Failed::Recovery(why)) if why.contains("already running") && tries < 5 => {
                eprintln!("restore refused ({why}); trying again");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            prepared => return prepared,
        }
    }
}

async fn spendable(wallet: &Wallet) -> u64 {
    wallet.balance().await.unwrap().spendable.to_sat()
}

/// Syncs until the spendable balance is `sats`, or `secs` pass; the balance
/// it ended at.
async fn sync_until(wallet: &Wallet, sats: u64, secs: u64) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        wallet.sync().await;
        let now = spendable(wallet).await;
        if now == sats || Instant::now() > deadline {
            return now;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Question 1, receiving: an Ark payment to a key the backup knows comes
/// back through the mailbox replay; a Lightning payment claimed after the
/// backup doesn't. A wallet recovered from the seed finds both.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn restore_replays_ark_but_not_lightning() {
    let dir = TempDir::new("restore-receive");
    let mnemonic = bip39::Mnemonic::generate(12).unwrap();
    let live = dir.0.join("live");
    let wallet = open(&live, &mnemonic, true).await;
    let address = wallet.new_address().await.unwrap().to_string();
    let snapshot = dir.0.join("backup.sqlite");
    backup(&live, &snapshot);

    pay_ark(&address, 21_000);
    assert_eq!(
        sync_until(&wallet, 21_000, 30).await,
        21_000,
        "the live wallet's Ark payment"
    );
    let invoice = wallet
        .bolt11_invoice(
            Amount::from_sat(30_000),
            Some("restore test".to_owned()),
            None,
        )
        .await
        .unwrap()
        .to_string();
    let paying = std::thread::spawn(move || {
        let _turn = PAYER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        script(&["pay-invoice", &invoice])
            .stdout(Stdio::null())
            .status()
            .unwrap()
    });
    assert_eq!(
        sync_until(&wallet, 51_000, 60).await,
        51_000,
        "the live wallet's Lightning payment"
    );
    assert!(paying.join().unwrap().success());
    drop(wallet);

    let restored_dir = dir.0.join("restored");
    restore(&snapshot, &restored_dir);
    let restored = open(&restored_dir, &mnemonic, false).await;
    let before = spendable(&restored).await;
    let after = sync_until(&restored, 51_000, 30).await;
    eprintln!("restored: {before} sat before syncing, {after} sat after");
    assert_eq!(before, 0);
    assert_eq!(after, 21_000, "the Ark payment, and only it, comes back");
    drop(restored);

    let recovered = open(&dir.0.join("recovered"), &mnemonic, true).await;
    let found = sync_until(&recovered, 51_000, 30).await;
    eprintln!("recovered from the seed: {found} sat");
    assert_eq!(found, 51_000);
}

/// Question 1, spending: VTXOs spent after the backup stay spendable in the
/// restored database until the server is asked about each one; their
/// replacements (change, a refresh's outputs) aren't there.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn restore_keeps_spent_vtxos_until_asked() {
    let dir = TempDir::new("restore-spend");
    let mnemonic = bip39::Mnemonic::generate(12).unwrap();
    let live = dir.0.join("live");
    let wallet = open(&live, &mnemonic, true).await;
    let address = wallet.new_address().await.unwrap().to_string();
    pay_ark(&address, 21_000);
    assert_eq!(sync_until(&wallet, 21_000, 30).await, 21_000);
    let snapshot = dir.0.join("backup.sqlite");
    backup(&live, &snapshot);

    wallet
        .send_arkoor_payment(&payer_address(), Amount::from_sat(5_000))
        .await
        .unwrap();
    let after_send = spendable(&wallet).await;
    eprintln!("live: {after_send} sat after sending 5000");

    let vtxos = wallet.spendable_vtxos().await.unwrap();
    // Each refresh has a round to itself: two of this process's wallets in
    // one round both failed it, Bark finding the round's funding tx neither
    // confirmed nor acceptable to the mempool.
    let turn = BARK_TURN.lock().await;
    let refreshing = {
        let wallet = wallet.clone();
        tokio::spawn(async move { wallet.refresh_vtxos(vtxos).await })
    };
    let deadline = Instant::now() + Duration::from_secs(120);
    while !refreshing.is_finished() {
        assert!(Instant::now() < deadline, "the refresh didn't join a round");
        script(&["round"]).stdout(Stdio::null()).status().unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    refreshing.await.unwrap().unwrap();
    drop(turn);
    script(&["mine", "6"])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    let refreshed = sync_until(&wallet, after_send, 60).await;
    eprintln!("live: {refreshed} sat after the refresh");
    drop(wallet);

    let restored_dir = dir.0.join("restored");
    restore(&snapshot, &restored_dir);
    let restored = open(&restored_dir, &mnemonic, false).await;
    restored.sync().await;
    let stale = spendable(&restored).await;
    eprintln!("restored: {stale} sat spendable after syncing");
    assert_eq!(stale, 21_000, "the spent VTXO still looks spendable");
    for vtxo in restored.spendable_vtxos().await.unwrap() {
        let adoption = restored
            .trust_and_adopt_server_vtxo_status(vtxo.vtxo.id())
            .await
            .unwrap();
        eprintln!(
            "restored: the server says {} is {adoption:?}",
            vtxo.vtxo.id()
        );
    }
    let adopted = spendable(&restored).await;
    eprintln!("restored: {adopted} sat spendable after asking the server");
    assert_eq!(adopted, 0, "the replacements aren't in the backup");
    drop(restored);

    let recovered = open(&dir.0.join("recovered"), &mnemonic, true).await;
    let found = sync_until(&recovered, refreshed, 30).await;
    eprintln!("recovered from the seed: {found} sat");
    assert_eq!(found, refreshed);
}

/// Question 2: an Ark payment to a key derived after the backup is refused
/// by the restored wallet, and the mailbox moves past it; storing the next
/// keys before the first sync gets it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn restore_needs_keys_derived_after_the_backup() {
    let dir = TempDir::new("restore-keys");
    let mnemonic = bip39::Mnemonic::generate(12).unwrap();
    let live = dir.0.join("live");
    let wallet = open(&live, &mnemonic, true).await;
    wallet.new_address().await.unwrap();
    let snapshot = dir.0.join("backup.sqlite");
    backup(&live, &snapshot);
    let (later, index) = wallet.new_address_with_index().await.unwrap();
    eprintln!("live: paying key {index}, derived after the backup");
    pay_ark(&later.to_string(), 21_000);
    assert_eq!(sync_until(&wallet, 21_000, 30).await, 21_000);
    drop(wallet);

    let plain_dir = dir.0.join("plain");
    restore(&snapshot, &plain_dir);
    let plain = open(&plain_dir, &mnemonic, false).await;
    let missed = sync_until(&plain, 21_000, 20).await;
    for _ in 0..5 {
        plain.derive_store_next_keypair().await.unwrap();
    }
    let still = sync_until(&plain, 21_000, 20).await;
    eprintln!("restored, keys stored after the first sync: {missed} sat, then {still} sat");
    assert_eq!(missed, 0, "the payment's key isn't in the backup");
    assert_eq!(still, 0, "the mailbox has moved past it");
    drop(plain);

    let keyed_dir = dir.0.join("keyed");
    restore(&snapshot, &keyed_dir);
    let keyed = open(&keyed_dir, &mnemonic, false).await;
    for _ in 0..5 {
        keyed.derive_store_next_keypair().await.unwrap();
    }
    let received = sync_until(&keyed, 21_000, 30).await;
    eprintln!("restored, keys stored before the first sync: {received} sat");
    assert_eq!(received, 21_000);
}

/// The journal the proposal adds (§3b): the full encoding of every VTXO the
/// wallet holds as spendable, appended as it appears. Kept in memory here; a
/// file in the backup folder in the service.
#[derive(Default)]
struct Journal {
    seen: std::collections::HashSet<ark::VtxoId>,
    entries: Vec<Vec<u8>>,
}

impl Journal {
    /// Appends the wallet's spendable VTXOs it hasn't seen, read from the
    /// wallet's database with a connection of its own, as the service would.
    async fn record(&mut self, wallet: &Wallet, db: &SqliteClient) {
        use ark::encode::ProtocolEncoding;
        for vtxo in wallet.spendable_vtxos().await.unwrap() {
            let id = vtxo.vtxo.id();
            if self.seen.insert(id) {
                let full = db.get_full_vtxo(id).await.unwrap().unwrap();
                self.entries.push(full.serialize());
            }
        }
    }

    fn vtxos(&self) -> Vec<ark::Vtxo<ark::vtxo::Full>> {
        use ark::encode::ProtocolEncoding;
        self.entries
            .iter()
            .map(|bytes| ark::Vtxo::deserialize(bytes).unwrap())
            .collect()
    }
}

/// The proposal's restore (§3b): a snapshot, then every journalled VTXO
/// imported in the state the server reports, then the snapshot's spendable
/// VTXOs asked about, then a sync. Everything the live wallet held after the
/// snapshot comes back: an Ark payment to a key derived after it, a Lightning
/// claim, an arkoor send's change and a refresh's outputs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn restore_with_journal_gets_everything_back() {
    let dir = TempDir::new("restore-journal");
    let mnemonic = bip39::Mnemonic::generate(12).unwrap();
    let live = dir.0.join("live");
    let wallet = open(&live, &mnemonic, true).await;
    let reader = SqliteClient::open(live.join("db.sqlite")).unwrap();
    let mut journal = Journal::default();

    let early = wallet.new_address().await.unwrap().to_string();
    pay_ark(&early, 10_000);
    assert_eq!(sync_until(&wallet, 10_000, 30).await, 10_000);
    let snapshot = dir.0.join("backup.sqlite");
    backup(&live, &snapshot);
    journal.record(&wallet, &reader).await;

    let (later, index) = wallet.new_address_with_index().await.unwrap();
    eprintln!("live: paying key {index}, derived after the backup");
    pay_ark(&later.to_string(), 21_000);
    assert_eq!(sync_until(&wallet, 31_000, 30).await, 31_000);
    journal.record(&wallet, &reader).await;

    let invoice = wallet
        .bolt11_invoice(
            Amount::from_sat(30_000),
            Some("journal test".to_owned()),
            None,
        )
        .await
        .unwrap()
        .to_string();
    let paying = std::thread::spawn(move || {
        let _turn = PAYER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        script(&["pay-invoice", &invoice])
            .stdout(Stdio::null())
            .status()
            .unwrap()
    });
    assert_eq!(sync_until(&wallet, 61_000, 60).await, 61_000);
    assert!(paying.join().unwrap().success());
    journal.record(&wallet, &reader).await;

    wallet
        .send_arkoor_payment(&payer_address(), Amount::from_sat(5_000))
        .await
        .unwrap();
    let after_send = spendable(&wallet).await;
    eprintln!("live: {after_send} sat after sending 5000");
    journal.record(&wallet, &reader).await;

    let vtxos = wallet.spendable_vtxos().await.unwrap();
    // Each refresh has a round to itself: two of this process's wallets in
    // one round both failed it, Bark finding the round's funding tx neither
    // confirmed nor acceptable to the mempool.
    let turn = BARK_TURN.lock().await;
    let refreshing = {
        let wallet = wallet.clone();
        tokio::spawn(async move { wallet.refresh_vtxos(vtxos).await })
    };
    let deadline = Instant::now() + Duration::from_secs(120);
    while !refreshing.is_finished() {
        assert!(Instant::now() < deadline, "the refresh didn't join a round");
        script(&["round"]).stdout(Stdio::null()).status().unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    refreshing.await.unwrap().unwrap();
    drop(turn);
    script(&["mine", "6"])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    let live_end = sync_until(&wallet, after_send, 60).await;
    journal.record(&wallet, &reader).await;
    let live_ids: std::collections::HashSet<_> = wallet
        .spendable_vtxos()
        .await
        .unwrap()
        .iter()
        .map(|vtxo| vtxo.vtxo.id())
        .collect();
    eprintln!(
        "live: {live_end} sat in {} VTXOs; the journal has {} entries, {} bytes ({:?})",
        live_ids.len(),
        journal.entries.len(),
        journal.entries.iter().map(Vec::len).sum::<usize>(),
        journal.entries.iter().map(Vec::len).collect::<Vec<_>>()
    );
    let (_, live_next) = wallet.peek_next_keypair().await.unwrap();
    drop(wallet);

    let restored_dir = dir.0.join("restored");
    restore(&snapshot, &restored_dir);
    let restored = open(&restored_dir, &mnemonic, false).await;
    let imported = restored
        .import_vtxos(&journal.vtxos(), bark::ImportVtxoArgs::default())
        .await
        .unwrap();
    eprintln!(
        "restored: imported or already held {} VTXOs",
        imported.len()
    );
    for vtxo in restored.spendable_vtxos().await.unwrap() {
        restored
            .trust_and_adopt_server_vtxo_status(vtxo.vtxo.id())
            .await
            .unwrap();
    }
    let found = sync_until(&restored, live_end, 30).await;
    let restored_ids: std::collections::HashSet<_> = restored
        .spendable_vtxos()
        .await
        .unwrap()
        .iter()
        .map(|vtxo| vtxo.vtxo.id())
        .collect();
    eprintln!("restored with the journal: {found} sat");
    assert_eq!(found, live_end);
    assert_eq!(restored_ids, live_ids, "the same VTXOs as the live wallet");

    // The import stored the keys of the VTXOs it found, and those below
    // them, so the next key is past every key that holds funds. Keys the live
    // wallet derived and nothing was paid to may be issued again.
    let (_, next) = restored.peek_next_keypair().await.unwrap();
    eprintln!("restored: the next key is {next}; the live wallet's was {live_next}");
}

// Restoring the service: the ledger from a backup, Bark from the words.

/// A BTC request for `sats` in `ledger`, answered with `ark` or `bolt11`, as
/// the service records one. Returns the request id.
fn record_request(
    ledger: &mut cheerflow_service::ledger::Ledger,
    sats: u64,
    ark: Option<String>,
    bolt11: Option<cheerflow_proto::reply::Bolt11>,
) -> String {
    use cheerflow_proto::amount::{Amount as RequestAmount, Sats};
    use cheerflow_proto::reply::{ArkDestination, Invoice, Reply};
    use cheerflow_proto::request::{ReceivedRequest, Request};
    use nostr::event::Kind;
    use nostr::key::Keys;
    use nostr::nips::nip01::Coordinate;
    use nostr::types::{RelayUrl, Timestamp};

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
        .record_request(&cheerflow_service::ledger::NewRequest {
            received: &received,
            rumor: &rumor.as_json(),
            received_at: Timestamp::now(),
            reply: &reply,
            relays: &[RelayUrl::parse(&stack()["REGTEST_RELAY_URL"]).unwrap()],
            min_sats: &[],
            vtxo_limits: cheerflow_service::credit::VTXO_LIMITS,
            admission: Default::default(),
        })
        .unwrap();
    received.id.to_hex()
}

/// A request's state and its credited sats, from the ledger file.
fn request_state(ledger: &Path, request_id: &str) -> (String, i64) {
    let conn = rusqlite::Connection::open(ledger).unwrap();
    conn.query_row(
        "SELECT r.state, coalesce((SELECT sum(sats) FROM credits c
                                   WHERE c.request_id = r.request_id), 0)
         FROM requests r WHERE r.request_id = ?1",
        [request_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

/// What the service does each pass, as far as payments go: sync, record
/// payments, credit. Until `request_id` is credited `sats`, or `secs` pass;
/// what it ended at.
async fn serve_until(
    service: &mut cheerflow_service::startup::Service,
    ledger: &Path,
    request_id: &str,
    sats: i64,
    secs: u64,
) -> (String, i64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        service.wallet.sync().await;
        cheerflow_service::reconcile::pass(
            &service.wallet,
            &mut service.ledger,
            nostr::types::Timestamp::now(),
        )
        .await
        .unwrap();
        service
            .ledger
            .credit(nostr::types::Timestamp::now())
            .unwrap();
        let now = request_state(ledger, request_id);
        if now.1 == sats || Instant::now() > deadline {
            return now;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// A Lightning invoice from `wallet` for a request, and a thread paying it
/// from the stack's payer.
async fn lightning_cheer(
    wallet: &Wallet,
    sats: u64,
) -> (
    cheerflow_proto::reply::Bolt11,
    std::thread::JoinHandle<std::process::ExitStatus>,
) {
    let invoice = wallet
        .bolt11_invoice(
            Amount::from_sat(sats),
            Some("restore test".to_owned()),
            None,
        )
        .await
        .unwrap()
        .to_string();
    let bolt11 = cheerflow_proto::reply::Bolt11::parse(&invoice).unwrap();
    let paying = std::thread::spawn(move || {
        let _turn = PAYER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        script(&["pay-invoice", &invoice])
            .stdout(Stdio::null())
            .status()
            .unwrap()
    });
    (bolt11, paying)
}

/// The restore proposed in place of a Bark snapshot: the ledger from its
/// backup, the words, and a new Bark database recovered from the words.
/// Funds all come back, the backed-up cheers stay credited, and cheers made
/// after the restore, by Ark and by Lightning, are credited, though the new
/// Bark database gives them movement ids the ledger has seen (E28). Bark's
/// keys must first be stored up to the pool's highest, or the pool's top-up
/// fails on a key it holds already.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn restore_ledger_and_recover_bark_from_words() {
    use cheerflow_service::pool::PoolSize;
    use cheerflow_service::startup::{self, LEDGER_FILE};
    use cheerflow_service::wallet::{self, Setup};

    let dir = TempDir::new("restore-service");
    let setup = Setup {
        network: Network::Regtest,
        config: config(),
    };
    let service_key = nostr::key::Keys::generate().public_key();
    let size = PoolSize::new(2, 2, 250).unwrap();

    let live = dir.0.join("live");
    let live_ledger = live.join(LEDGER_FILE);
    drop(in_turn(Box::pin(wallet::create_with(&live, &setup))).await.unwrap());
    let (mut service, _) = in_turn(Box::pin(startup::start(&live, &setup, service_key, size)))
        .await
        .unwrap();

    let address = service.ledger.free_address().unwrap().unwrap().address;
    let by_ark = record_request(&mut service.ledger, 21_000, Some(address.clone()), None);
    pay_ark(&address, 21_000);
    assert_eq!(
        serve_until(&mut service, &live_ledger, &by_ark, 21_000, 30).await,
        ("paid".to_owned(), 21_000)
    );
    let (bolt11, paying) = lightning_cheer(&service.wallet, 30_000).await;
    let by_lightning = record_request(&mut service.ledger, 30_000, None, Some(bolt11));
    assert_eq!(
        serve_until(&mut service, &live_ledger, &by_lightning, 30_000, 60).await,
        ("paid".to_owned(), 30_000)
    );
    assert!(paying.join().unwrap().success());
    cheerflow_service::pool::top_up(
        &service.wallet,
        &mut service.ledger,
        size,
        nostr::types::Timestamp::now(),
    )
    .await
    .unwrap();

    // A cheer asked for before the backup and paid after it.
    let address = service.ledger.free_address().unwrap().unwrap().address;
    let after_backup = record_request(&mut service.ledger, 15_000, Some(address.clone()), None);
    let ledger_backup = dir.0.join("ledger-backup.sqlite3");
    backup_file(&live_ledger, &ledger_backup);
    pay_ark(&address, 15_000);
    assert_eq!(
        serve_until(&mut service, &live_ledger, &after_backup, 15_000, 30).await,
        ("paid".to_owned(), 15_000)
    );
    let live_sats = spendable(&service.wallet).await;
    let (_, live_next) = service.wallet.peek_next_keypair().await.unwrap();
    eprintln!("live: {live_sats} sat; next key {live_next}");
    service.wallet.stop_daemon_wait().await.unwrap();
    drop(service);

    // The restore: the words and the ledger backup, then Bark from the words.
    let restored = dir.0.join("restored");
    let restored_ledger = restored.join(LEDGER_FILE);
    std::fs::create_dir_all(&restored).unwrap();
    std::fs::copy(&ledger_backup, &restored_ledger).unwrap();
    let mnemonic = wallet::mnemonic(&live).unwrap();
    {
        let recovered = open(&restored, &mnemonic, true).await;
        let found = sync_until(&recovered, live_sats, 30).await;
        let (_, next) = recovered.peek_next_keypair().await.unwrap();
        let movements = recovered.history().await.unwrap().len();
        eprintln!("recovered from the words: {found} sat; next key {next}; {movements} movements");
        assert_eq!(found, live_sats, "every sat comes back");

        // The ledger's pool records every key it handed out; Bark has
        // stored only those up to its highest VTXO. Store the rest, so the
        // pool's addresses are Bark's and Bark's next key is past them.
        let pooled: u32 = rusqlite::Connection::open(&restored_ledger)
            .unwrap()
            .query_row("SELECT max(key_index) FROM address_pool", [], |row| {
                row.get(0)
            })
            .unwrap();
        while recovered.peek_next_keypair().await.unwrap().1 <= pooled {
            recovered.derive_store_next_keypair().await.unwrap();
        }
        let (_, next) = recovered.peek_next_keypair().await.unwrap();
        eprintln!("restored: keys stored up to the pool's {pooled}; next key {next}");
    }
    std::fs::write(restored.join("mnemonic"), mnemonic.to_string()).unwrap();
    let (mut service, repairs) = in_turn(Box::pin(startup::start(&restored, &setup, service_key, size)))
        .await
        .unwrap();
    eprintln!(
        "restored service: {} receives cancelled, {} addresses pooled",
        repairs.cancels.cancelled, repairs.pooled
    );

    for (name, id, sats) in [
        ("ark", &by_ark, 21_000),
        ("lightning", &by_lightning, 30_000),
    ] {
        assert_eq!(
            request_state(&restored_ledger, id),
            ("paid".to_owned(), sats),
            "the backed-up {name} cheer"
        );
    }
    let lost = serve_until(&mut service, &restored_ledger, &after_backup, 15_000, 15).await;
    eprintln!("restored: the cheer paid after the backup is {lost:?}");
    // Its funds are back, but Bark's recovery makes no movement for it: to be
    // flagged, not credited (phase-e-findings.md E28, problem 3).
    assert_eq!(lost, ("open".to_owned(), 0));

    let address = service.ledger.free_address().unwrap().unwrap();
    eprintln!(
        "restored: a new Ark cheer to pooled key {}",
        address.key_index
    );
    let new_ark = record_request(
        &mut service.ledger,
        12_000,
        Some(address.address.clone()),
        None,
    );
    pay_ark(&address.address, 12_000);
    let new_ark_state = serve_until(&mut service, &restored_ledger, &new_ark, 12_000, 30).await;
    eprintln!("restored: the new Ark cheer is {new_ark_state:?}");

    let (bolt11, paying) = lightning_cheer(&service.wallet, 8_000).await;
    let new_lightning = record_request(&mut service.ledger, 8_000, None, Some(bolt11));
    let new_lightning_state =
        serve_until(&mut service, &restored_ledger, &new_lightning, 8_000, 60).await;
    assert!(paying.join().unwrap().success());
    eprintln!("restored: the new Lightning cheer is {new_lightning_state:?}");
    let restored_sats = spendable(&service.wallet).await;
    eprintln!("restored: {restored_sats} sat");
    service.wallet.stop_daemon_wait().await.unwrap();

    assert_eq!(
        restored_sats,
        live_sats + 12_000 + 8_000,
        "the new cheers' funds"
    );
    assert_eq!(
        new_ark_state,
        ("paid".to_owned(), 12_000),
        "the new Ark cheer"
    );
    assert_eq!(
        new_lightning_state,
        ("paid".to_owned(), 8_000),
        "the new Lightning cheer"
    );
}

/// A backup of any SQLite file, as [`backup`] takes one of Bark's.
fn backup_file(from: &Path, to: &Path) {
    let conn = rusqlite::Connection::open(from).unwrap();
    conn.execute("VACUUM INTO ?1", [to.to_str().unwrap()])
        .unwrap();
}

/// The restore as the app runs it (`restore-proposal.md` §2, §2a), from a
/// backup the service's own backups took. Other words are refused before
/// anything is written, and a recovery that can't reach the server leaves
/// nothing behind. Prepared and installed at first launch, then started:
/// the backed-up cheer stays paid, and a cheer paid between the recovery
/// and the start, to a key the backup's pool handed out, is credited. A
/// wallet that has received is never replaced; one that hasn't is, and is
/// kept.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest stack"]
async fn restores_from_a_backup_file() {
    use cheerflow_service::backup::BackupKey;
    use cheerflow_service::backups::Backups;
    use cheerflow_service::host::{ACCOUNT, ROTATION};
    use cheerflow_service::keys;
    use cheerflow_service::ledger::BackupWhy;
    use cheerflow_service::pool::PoolSize;
    use cheerflow_service::restore::{self, Failed};
    use cheerflow_service::startup::{self, LEDGER_FILE};
    use cheerflow_service::wallet::{self, Setup};

    let dir = TempDir::new("restore-file");
    let setup = Setup {
        network: Network::Regtest,
        config: config(),
    };
    let size = PoolSize::new(2, 2, 250).unwrap();

    // The live wallet: an Ark cheer, credited; another asked for and not yet
    // paid; then a backup.
    let live = dir.0.join("live");
    let live_ledger = live.join(LEDGER_FILE);
    drop(in_turn(Box::pin(wallet::create_with(&live, &setup))).await.unwrap());
    let mnemonic = wallet::mnemonic(&live).unwrap();
    let derived = keys::derive(&mnemonic, Network::Regtest, ACCOUNT, ROTATION).unwrap();
    let service_key = derived.service.public_key();
    let (mut service, _) = in_turn(Box::pin(startup::start(&live, &setup, service_key, size)))
        .await
        .unwrap();
    let address = service.ledger.free_address().unwrap().unwrap().address;
    let cheer = record_request(&mut service.ledger, 21_000, Some(address.clone()), None);
    pay_ark(&address, 21_000);
    assert_eq!(
        serve_until(&mut service, &live_ledger, &cheer, 21_000, 30).await,
        ("paid".to_owned(), 21_000)
    );
    let late = service.ledger.free_address().unwrap().unwrap().address;
    let late_cheer = record_request(&mut service.ledger, 12_000, Some(late.clone()), None);
    let mut backups = Backups::new(
        &live,
        BackupKey::new(derived.backup),
        Network::Regtest,
        &service.ledger,
    )
    .unwrap();
    let now = nostr::types::Timestamp::now().as_secs();
    let file = backups
        .take(&service.ledger, BackupWhy::Quit, now)
        .unwrap()
        .files
        .remove(0);
    let live_sats = spendable(&service.wallet).await;
    service.wallet.stop_daemon_wait().await.unwrap();
    // It has received, so it may never be replaced.
    let refused = restore::check_replaceable(&service).await.unwrap();
    assert!(refused.is_err(), "{refused:?}");
    drop(service);

    let fresh = dir.0.join("fresh");
    // Where a restore would be made: nothing is left there on failure.
    let restoring = PathBuf::from(format!("{}-1", fresh.display()));
    let other = bip39::Mnemonic::generate(12).unwrap();
    let wrong = in_turn(Box::pin(restore::prepare(&fresh, &setup, &other, &file))).await;
    assert!(matches!(wrong, Err(Failed::Backup(_))), "{wrong:?}");
    assert!(!restoring.exists());
    let unreachable = Setup {
        network: Network::Regtest,
        config: Config {
            server_address: "http://127.0.0.1:9".to_owned(),
            ..config()
        },
    };
    let offline = in_turn(Box::pin(restore::prepare(&fresh, &unreachable, &mnemonic, &file))).await;
    assert!(matches!(offline, Err(Failed::Recovery(_))), "{offline:?}");
    assert!(!restoring.exists());

    let prepared = prepare_retrying(&fresh, &setup, &mnemonic, &file)
        .await
        .unwrap();
    eprintln!("prepared: {prepared:?}");
    assert!(prepared.recovery.complete(), "{:?}", prepared.recovery);
    assert_eq!(prepared.recovery.recovered_sats, live_sats);
    assert!(prepared.keys_stored_to.is_some());
    // Paid after the recovery, before the service starts.
    pay_ark(&late, 12_000);
    let installed = restore::install(&fresh, &prepared.dir, None).unwrap();
    assert_eq!(installed.replaced, None);
    assert_eq!(restore::live(&fresh).unwrap(), installed.live);
    let fresh = installed.live;
    let fresh_ledger = fresh.join(LEDGER_FILE);
    let (mut restored, _) = in_turn(Box::pin(startup::start(&fresh, &setup, service_key, size)))
        .await
        .unwrap();
    assert_eq!(
        request_state(&fresh_ledger, &cheer),
        ("paid".to_owned(), 21_000)
    );
    // Marked, so the app says what to do next.
    assert!(
        restored
            .ledger
            .user_value(cheerflow_service::user_value::RestoredAt)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        serve_until(&mut restored, &fresh_ledger, &late_cheer, 12_000, 30).await,
        ("paid".to_owned(), 12_000)
    );
    restored.wallet.stop_daemon_wait().await.unwrap();
    drop(restored);

    // A wallet that has never received anything is replaced, and kept.
    let empty = dir.0.join("empty");
    drop(in_turn(Box::pin(wallet::create_with(&empty, &setup))).await.unwrap());
    let empty_words = wallet::mnemonic(&empty).unwrap();
    let empty_key = keys::derive(&empty_words, Network::Regtest, ACCOUNT, ROTATION)
        .unwrap()
        .service
        .public_key();
    let (service, _) = in_turn(Box::pin(startup::start(&empty, &setup, empty_key, size)))
        .await
        .unwrap();
    let prepared = prepare_retrying(&empty, &setup, &mnemonic, &file)
        .await
        .unwrap();
    assert!(prepared.recovery.complete(), "{:?}", prepared.recovery);
    service.wallet.stop_daemon_wait().await.unwrap();
    let replaceable = restore::check_replaceable(&service)
        .await
        .unwrap()
        .unwrap();
    drop(service);
    let installed = restore::install(&empty, &prepared.dir, Some(replaceable)).unwrap();
    // The replaced wallet stays where it was; the restore is live beside it.
    assert_eq!(installed.replaced.as_deref(), Some(empty.as_path()));
    assert_eq!(restore::live(&empty).unwrap(), installed.live);
    assert_eq!(wallet::mnemonic(&installed.live).unwrap(), mnemonic);
    assert_eq!(wallet::mnemonic(&empty).unwrap(), empty_words);
}
