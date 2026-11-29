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
