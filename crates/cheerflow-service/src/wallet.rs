//! The streamer's Bark wallet: where it lives and how to open it. Signet, on
//! Second's Ark server, unless a [`Setup`] says otherwise (as regtest tests
//! do).

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use anyhow::{Context, bail};
use bark::movement::Movement;
use bark::onchain::OnchainWallet;
use bark::persist::BarkPersister;
use bark::persist::sqlite::SqliteClient;
use bark::{Config, OpenWalletArgs, Wallet, WalletSeed};
use bitcoin::Network;

pub const NETWORK: Network = Network::Signet;
pub const SERVER: &str = "https://ark.signet.2nd.dev";
pub const ESPLORA: &str = "https://esplora.signet.2nd.dev";
const USER_AGENT: &str = "cheerflow/0.1.0";
const MNEMONIC_FILE: &str = "mnemonic";
const DB_FILE: &str = "db.sqlite";

/// The run of unused VTXO keys the wallet's own key scans (the mailbox
/// scans of a seed restore, imports) cross before giving up. Bark's default
/// is 250; the pool alone may keep 1,000 addresses free
/// (`cheerflow-wallet.md` §3.16), and unpaid requests leave more unused
/// keys. The server isn't told it: its xpub scan has its own stop run, a
/// whole empty block of 10,000 keys (`phase-c-findings.md` C5), which this
/// matches. So a run of 10,000 or more unused keys can stop either scan. A
/// scan that matches nothing derives this many keys, about half a second
/// and 1 MB on a 2023 laptop CPU.
pub const GAP_LIMIT: u32 = 10_000;

/// The platform's per-user data directory (e.g. `$XDG_DATA_HOME` on Linux),
/// then `cheerflow/<network>`.
pub fn default_datadir() -> anyhow::Result<PathBuf> {
    let data = dirs::data_dir().context("no data directory for this platform; pass --datadir")?;
    Ok(data.join("cheerflow").join(NETWORK.to_string()))
}

/// The network a wallet is on, and Bark's settings for it (servers, chain
/// source).
#[derive(Debug, Clone)]
pub struct Setup {
    pub network: Network,
    pub config: Config,
}

impl Setup {
    /// Signet, on Second's Ark server.
    pub fn signet() -> Setup {
        Setup {
            network: NETWORK,
            config: Config {
                server_address: SERVER.to_owned(),
                esplora_address: Some(ESPLORA.to_owned()),
                user_agent: Some(USER_AGENT.to_owned()),
                vtxo_key_gap_limit: GAP_LIMIT,
                ..Config::network_default(NETWORK)
            },
        }
    }
}

/// The local regtest stack (`contrib/regtest`), as `regtest up` describes
/// it in its `env` file.
#[derive(Debug, Clone)]
pub struct RegtestStack {
    pub ark: String,
    pub bitcoind: String,
    pub bitcoind_user: String,
    pub bitcoind_pass: String,
    /// Its Nostr relay.
    pub relay: String,
}

impl RegtestStack {
    /// Reads the stack's `env` file (`KEY=value` lines).
    pub fn read(env: &Path) -> anyhow::Result<RegtestStack> {
        let text = std::fs::read_to_string(env).with_context(|| {
            format!(
                "{}: start the stack with `contrib/regtest/regtest up`",
                env.display()
            )
        })?;
        let values: std::collections::HashMap<&str, &str> = text
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect();
        let get = |key: &str| {
            values
                .get(key)
                .map(|value| (*value).to_owned())
                .with_context(|| format!("{}: no {key}", env.display()))
        };
        Ok(RegtestStack {
            ark: get("REGTEST_ARK_URL")?,
            bitcoind: get("REGTEST_BITCOIND_URL")?,
            bitcoind_user: get("REGTEST_BITCOIND_USER")?,
            bitcoind_pass: get("REGTEST_BITCOIND_PASS")?,
            relay: get("REGTEST_RELAY_URL")?,
        })
    }

    /// A wallet on the stack's Ark server, with its bitcoind as the chain
    /// source.
    pub fn setup(&self) -> Setup {
        Setup {
            network: Network::Regtest,
            config: Config {
                server_address: self.ark.clone(),
                bitcoind_address: Some(self.bitcoind.clone()),
                bitcoind_user: Some(self.bitcoind_user.clone()),
                bitcoind_pass: Some(bark::secret::Secret::new(self.bitcoind_pass.clone())),
                user_agent: Some(USER_AGENT.to_owned()),
                ..Config::network_default(Network::Regtest)
            },
        }
    }
}

/// Creates a signet wallet in `datadir`; see [`create_with`].
pub async fn create(datadir: &Path) -> anyhow::Result<Wallet> {
    create_with(datadir, &Setup::signet()).await
}

/// Creates a wallet in `datadir`, writing a new mnemonic to `datadir/mnemonic`.
pub async fn create_with(datadir: &Path, setup: &Setup) -> anyhow::Result<Wallet> {
    let mnemonic_path = datadir.join(MNEMONIC_FILE);
    if mnemonic_path.exists() {
        bail!("a wallet already exists in {}", datadir.display());
    }
    std::fs::create_dir_all(datadir)?;
    let mnemonic = bip39::Mnemonic::generate(12)?;
    write_private(&mnemonic_path, &mnemonic.to_string())?;
    open_mnemonic(datadir, setup, &mnemonic, false, true).await
}

/// Writes a file readable only by its owner.
fn write_private(path: &Path, contents: &str) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents.as_bytes())?;
    Ok(())
}

/// Opens the signet wallet in `datadir`; see [`open_with`].
pub async fn open(datadir: &Path, run_daemon: bool) -> anyhow::Result<Wallet> {
    open_with(datadir, &Setup::signet(), run_daemon).await
}

/// Opens the wallet in `datadir`. With `run_daemon`, Bark's background tasks
/// (syncing, mailbox, claiming Lightning receives) run until it is dropped.
pub async fn open_with(datadir: &Path, setup: &Setup, run_daemon: bool) -> anyhow::Result<Wallet> {
    let mnemonic = mnemonic(datadir)?;
    open_mnemonic(datadir, setup, &mnemonic, run_daemon, false).await
}

/// The wallet's mnemonic, from `datadir/mnemonic`: the seed the service's
/// own keys are derived from too ([`crate::keys`]).
pub fn mnemonic(datadir: &Path) -> anyhow::Result<bip39::Mnemonic> {
    let words = std::fs::read_to_string(datadir.join(MNEMONIC_FILE))
        .with_context(|| format!("no wallet in {}; run `create`", datadir.display()))?;
    Ok(bip39::Mnemonic::from_str(words.trim())?)
}

async fn open_mnemonic(
    datadir: &Path,
    setup: &Setup,
    mnemonic: &bip39::Mnemonic,
    run_daemon: bool,
    create: bool,
) -> anyhow::Result<Wallet> {
    let db_path = datadir.join(DB_FILE);
    let db: Arc<dyn BarkPersister> = Arc::new(SqliteClient::open(&db_path)?);
    // SQLite creates the file with the default umask; Bark warns unless only
    // the owner can read it.
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o600))?;
    }
    let network = setup.network;
    let onchain = OnchainWallet::load_or_create(network, mnemonic.to_seed(""), db.clone()).await?;
    Wallet::open(
        network,
        WalletSeed::new_from_mnemonic(network, mnemonic),
        setup.config.clone(),
        OpenWalletArgs {
            run_daemon,
            datadir: Some(datadir.to_owned()),
            persister: Some(db),
            onchain: Some(Arc::new(tokio::sync::RwLock::new(onchain))),
            create_if_not_exists: create,
            ..Default::default()
        },
    )
    .await
}

/// One line per wallet movement, in place of Bark's multi-line debug output.
pub fn describe_movement(movement: &Movement) -> String {
    let mut line = format!(
        "movement {} {}/{} {}: {}, fee {}",
        movement.id,
        movement.subsystem.name,
        movement.subsystem.kind,
        movement.status,
        movement.effective_balance,
        movement.offchain_fee,
    );
    if let Some(hash) = movement
        .metadata
        .get("payment_hash")
        .and_then(|hash| hash.as_str())
    {
        line.push_str(&format!(", payment hash {hash}"));
    }
    line
}
