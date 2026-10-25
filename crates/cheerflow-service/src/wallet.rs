//! The streamer's Bark wallet: where it lives and how to open it. Signet only,
//! on Second's Ark server, for now.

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

/// The platform's per-user data directory (e.g. `$XDG_DATA_HOME` on Linux),
/// then `cheerflowd/<network>`.
pub fn default_datadir() -> anyhow::Result<PathBuf> {
    let data = dirs::data_dir().context("no data directory for this platform; pass --datadir")?;
    Ok(data.join("cheerflowd").join(NETWORK.to_string()))
}

fn config() -> Config {
    Config {
        server_address: SERVER.to_owned(),
        esplora_address: Some(ESPLORA.to_owned()),
        user_agent: Some(USER_AGENT.to_owned()),
        ..Config::network_default(NETWORK)
    }
}

/// Creates a wallet in `datadir`, writing a new mnemonic to `datadir/mnemonic`.
pub async fn create(datadir: &Path) -> anyhow::Result<Wallet> {
    let mnemonic_path = datadir.join(MNEMONIC_FILE);
    if mnemonic_path.exists() {
        bail!("a wallet already exists in {}", datadir.display());
    }
    std::fs::create_dir_all(datadir)?;
    let mnemonic = bip39::Mnemonic::generate(12)?;
    write_private(&mnemonic_path, &mnemonic.to_string())?;
    open_with(datadir, &mnemonic, false, true).await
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

/// Opens the wallet in `datadir`. With `run_daemon`, Bark's background tasks
/// (syncing, mailbox, claiming Lightning receives) run until it is dropped.
pub async fn open(datadir: &Path, run_daemon: bool) -> anyhow::Result<Wallet> {
    let mnemonic_path = datadir.join(MNEMONIC_FILE);
    let words = std::fs::read_to_string(&mnemonic_path)
        .with_context(|| format!("no wallet in {}; run `create`", datadir.display()))?;
    let mnemonic = bip39::Mnemonic::from_str(words.trim())?;
    open_with(datadir, &mnemonic, run_daemon, false).await
}

async fn open_with(
    datadir: &Path,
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
    let onchain = OnchainWallet::load_or_create(NETWORK, mnemonic.to_seed(""), db.clone()).await?;
    Wallet::open(
        NETWORK,
        WalletSeed::new_from_mnemonic(NETWORK, mnemonic),
        config(),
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
    if let Some(hash) = movement.metadata.get("payment_hash").and_then(|hash| hash.as_str()) {
        line.push_str(&format!(", payment hash {hash}"));
    }
    line
}
