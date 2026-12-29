//! The streamer's Bark wallet: where it lives and how to open it, and the
//! network profile everything network-specific derives from ([`profile`]):
//! one network choice gives the Ark server, the chain source, the data
//! directory and the cheer page's address.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use anyhow::{Context, bail};
use bark::movement::Movement;
use bark::onchain::OnchainWallet;
use bark::persist::BarkPersister;
use bark::persist::sqlite::SqliteClient;
use bark::{Config, OpenWalletArgs, RecoveryStatus, Wallet, WalletSeed};

use crate::startup::LEDGER_FILE;

/// The network type every network choice uses.
pub use bitcoin::Network;

/// The network Cheerflow runs on unless told otherwise: signet, for the
/// pilot.
pub const DEFAULT_NETWORK: Network = Network::Signet;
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

/// What depends on the network, all in one place. Nothing else names a
/// network's servers or addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    pub network: Network,
    /// The Ark server; `None` for regtest, whose comes from the stack
    /// ([`RegtestStack`]).
    pub ark_server: Option<&'static str>,
    /// The chain source (Esplora); regtest uses the stack's bitcoind. To
    /// become a setting.
    pub esplora: Option<&'static str>,
    /// Where the cheer page built for this network is hosted: cheer links
    /// start with it. A page is built for one network
    /// (`CHEERFLOW_NETWORK`), so each network has its own.
    pub spa_url: &'static str,
}

/// The profile of `network`; only mainnet, signet and regtest have one.
pub fn profile(network: Network) -> anyhow::Result<Profile> {
    Ok(match network {
        Network::Bitcoin => Profile {
            network,
            // Second's; others are listed at ark.observer. To become a
            // setting.
            ark_server: Some("https://ark.second.tech"),
            // Second's, like the Ark server. mempool.space
            // (https://mempool.space/api) is the option to revisit, e.g. for
            // independent checks of the round transactions funds depend on.
            esplora: Some("https://mempool.second.tech/api"),
            spa_url: "https://tip.cheerflow.org/",
        },
        Network::Signet => Profile {
            network,
            ark_server: Some("https://ark.signet.2nd.dev"),
            esplora: Some("https://esplora.signet.2nd.dev"),
            spa_url: "https://signet.tip.cheerflow.org/",
        },
        Network::Regtest => Profile {
            network,
            ark_server: None,
            esplora: None,
            // `dx serve`'s, with the page built for regtest.
            spa_url: "http://localhost:8080/",
        },
        other => bail!("Cheerflow doesn't run on {other}"),
    })
}

/// The platform's per-user local data directory, then
/// `cheerflow/<network>`: `%LOCALAPPDATA%` on Windows, not the roaming
/// `%APPDATA%`, which a roaming profile copies to other computers, so two
/// of them could run the same wallet; `$XDG_DATA_HOME` on Linux;
/// `~/Library/Application Support` on macOS.
pub fn default_datadir(network: Network) -> anyhow::Result<PathBuf> {
    let data =
        dirs::data_local_dir().context("no data directory for this platform; pass --datadir")?;
    Ok(data.join("cheerflow").join(network.to_string()))
}

/// The network a wallet is on, and Bark's settings for it (servers, chain
/// source).
#[derive(Debug, Clone)]
pub struct Setup {
    pub network: Network,
    pub config: Config,
}

impl Setup {
    /// A public network, from its [`profile`]. Regtest runs on the local
    /// stack instead ([`RegtestStack::setup`]).
    pub fn new(network: Network) -> anyhow::Result<Setup> {
        let profile = profile(network)?;
        if network == Network::Regtest {
            bail!("regtest runs on the local stack: pass --regtest");
        }
        let server = profile
            .ark_server
            .with_context(|| format!("no Ark server is chosen for {network} yet"))?;
        Ok(Setup {
            network,
            config: Config {
                server_address: server.to_owned(),
                esplora_address: profile.esplora.map(str::to_owned),
                user_agent: Some(USER_AGENT.to_owned()),
                vtxo_key_gap_limit: GAP_LIMIT,
                ..Config::network_default(network)
            },
        })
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
    /// The `env` file tests read: `REGTEST_ENV` if set (e.g.
    /// `target/regtest-0.9.0/env`), else the default stack's.
    pub fn test_env() -> PathBuf {
        std::env::var_os("REGTEST_ENV")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/regtest/env")
            })
    }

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

/// How far creating the wallet in a data directory got ([`found`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// There's nothing of a wallet.
    Nothing,
    /// The words were written, but Bark never made its wallet, which takes
    /// the Ark server: nothing has used the words yet. [`create_with`]
    /// finishes it.
    Unfinished,
    /// Bark has a wallet for the words.
    Wallet,
}

/// What `datadir` has of a wallet. The words are written first, then Bark
/// makes its wallet, then the ledger is made, so anything else means files
/// were lost: that fails, rather than have an empty wallet made in the
/// place of one that may have held funds.
pub async fn found(datadir: &Path) -> anyhow::Result<Found> {
    let words = datadir.join(MNEMONIC_FILE).exists();
    let db_path = datadir.join(DB_FILE);
    // Opening the database would create it.
    let wallet = db_path.exists()
        && SqliteClient::open(&db_path)?
            .read_properties()
            .await?
            .is_some();
    let ledger = datadir.join(LEDGER_FILE).exists();
    match (words, wallet, ledger) {
        (true, true, _) => Ok(Found::Wallet),
        (true, false, false) => Ok(Found::Unfinished),
        (false, false, false) => Ok(Found::Nothing),
        (false, _, _) => bail!(
            "the recovery words are missing from {}, which has held a wallet",
            datadir.display()
        ),
        (true, false, true) => bail!(
            "Bark's wallet is missing from {}, which has held one",
            datadir.display()
        ),
    }
}

/// Bark couldn't make its wallet, usually because the Ark server couldn't be
/// reached. The words are kept, so [`create_with`] can be tried again. Found
/// in an error with `downcast_ref`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotCreated;

impl std::fmt::Display for NotCreated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("couldn't create the wallet")
    }
}

/// Creates a wallet in `datadir`, writing a new mnemonic to
/// `datadir/mnemonic`, or finishes one left [`Found::Unfinished`], from the
/// mnemonic already there. Fails with [`NotCreated`] if it's still
/// unfinished.
pub async fn create_with(datadir: &Path, setup: &Setup) -> anyhow::Result<Wallet> {
    let mnemonic = match found(datadir).await? {
        Found::Wallet => bail!("a wallet already exists in {}", datadir.display()),
        Found::Unfinished => mnemonic(datadir)?,
        Found::Nothing => {
            std::fs::create_dir_all(datadir)?;
            let mnemonic = bip39::Mnemonic::generate(12)?;
            write_private(&datadir.join(MNEMONIC_FILE), &mnemonic.to_string())?;
            mnemonic
        }
    };
    match open_mnemonic(datadir, setup, &mnemonic, false, true, None).await {
        Err(error) if matches!(found(datadir).await, Ok(Found::Unfinished)) => {
            Err(error.context(NotCreated))
        }
        opened => opened,
    }
}

/// Creates a wallet in `datadir` from `mnemonic`, writing it to
/// `datadir/mnemonic`, without Bark's daemon. Bark runs its recovery from
/// the seed as it creates the database; what it found is returned with the
/// wallet. Fails, creating nothing usable, if the Ark server can't be
/// reached.
pub async fn recover_with(
    datadir: &Path,
    setup: &Setup,
    mnemonic: &bip39::Mnemonic,
) -> anyhow::Result<(Wallet, RecoveryStatus)> {
    let mnemonic_path = datadir.join(MNEMONIC_FILE);
    if mnemonic_path.exists() || datadir.join(DB_FILE).exists() {
        bail!("a wallet already exists in {}", datadir.display());
    }
    std::fs::create_dir_all(datadir)?;
    write_private(&mnemonic_path, &mnemonic.to_string())?;
    let (sender, receiver) = std::sync::mpsc::channel();
    let callback: Box<dyn FnOnce(RecoveryStatus) + Send + Sync> = Box::new(move |status| {
        let _ = sender.send(status);
    });
    let wallet = open_mnemonic(datadir, setup, mnemonic, false, true, Some(callback)).await?;
    // Bark calls back exactly once for an open that returns a wallet.
    let status = receiver
        .try_recv()
        .context("Bark didn't report its recovery")?;
    Ok((wallet, status))
}

/// Writes a new file readable only by its owner, whole or not at all, even
/// if the computer stops meanwhile. On Windows a new file takes its folder's
/// permissions, and the data directory is the user's own.
fn write_private(path: &Path, contents: &str) -> anyhow::Result<()> {
    use std::io::Write;

    // Left by a write that was interrupted, so never used.
    let partial = path.with_extension("partial");
    if partial.exists() {
        std::fs::remove_file(&partial)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&partial)?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&partial, path)?;
    Ok(())
}

/// Opens the wallet in `datadir`. With `run_daemon`, Bark's background tasks
/// (syncing, mailbox, claiming Lightning receives) run until it is dropped.
pub async fn open_with(datadir: &Path, setup: &Setup, run_daemon: bool) -> anyhow::Result<Wallet> {
    let mnemonic = mnemonic(datadir)?;
    open_mnemonic(datadir, setup, &mnemonic, run_daemon, false, None).await
}

/// The wallet's mnemonic, from `datadir/mnemonic`: the seed the service's
/// own keys are derived from too ([`crate::keys`]).
pub fn mnemonic(datadir: &Path) -> anyhow::Result<bip39::Mnemonic> {
    let words = std::fs::read_to_string(datadir.join(MNEMONIC_FILE))
        .with_context(|| format!("no wallet in {}; run `create`", datadir.display()))?;
    bip39::Mnemonic::from_str(words.trim())
        .with_context(|| format!("the recovery words in {} are damaged", datadir.display()))
}

async fn open_mnemonic(
    datadir: &Path,
    setup: &Setup,
    mnemonic: &bip39::Mnemonic,
    run_daemon: bool,
    create: bool,
    on_recovery_finished: Option<Box<dyn FnOnce(RecoveryStatus) + Send + Sync>>,
) -> anyhow::Result<Wallet> {
    let db_path = datadir.join(DB_FILE);
    let db: Arc<dyn BarkPersister> = Arc::new(SqliteClient::open(&db_path)?);
    // SQLite creates the file with the default umask; Bark warns unless only
    // the owner can read it. (Bark checks on Unix only.)
    #[cfg(unix)]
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
            on_recovery_finished,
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

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir()
                .join(format!("cheerflow-wallet-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Signet's setup, with an Ark server nothing listens as.
    fn unreachable() -> Setup {
        let mut setup = Setup::new(Network::Signet).unwrap();
        setup.config.server_address = "http://127.0.0.1:1".to_owned();
        setup.config.esplora_address = Some("http://127.0.0.1:1".to_owned());
        setup
    }

    #[tokio::test]
    async fn a_wallet_the_server_never_saw_is_tried_again_with_its_words() {
        let dir = TempDir::new("unfinished");
        assert_eq!(found(&dir.0).await.unwrap(), Found::Nothing);
        let mut words = None;
        for _ in 0..2 {
            let error = create_with(&dir.0, &unreachable()).await.err().unwrap();
            assert!(error.downcast_ref::<NotCreated>().is_some(), "{error:#}");
            assert_eq!(found(&dir.0).await.unwrap(), Found::Unfinished);
            let kept = mnemonic(&dir.0).unwrap();
            assert_eq!(*words.get_or_insert(kept.clone()), kept);
        }
        assert!(!dir.0.join("mnemonic.partial").exists());
    }

    #[tokio::test]
    async fn never_makes_a_wallet_where_one_lost_files() {
        // A ledger is only made after Bark's wallet, so that was lost.
        let dir = TempDir::new("lost-wallet");
        create_with(&dir.0, &unreachable()).await.err().unwrap();
        std::fs::write(dir.0.join(LEDGER_FILE), b"").unwrap();
        let words = mnemonic(&dir.0).unwrap();
        let error = create_with(&dir.0, &unreachable()).await.err().unwrap();
        assert!(error.downcast_ref::<NotCreated>().is_none(), "{error:#}");
        assert!(error.to_string().contains("Bark's wallet is missing"));
        assert_eq!(mnemonic(&dir.0).unwrap(), words);

        // Nor are new words written beside a ledger without any.
        std::fs::remove_file(dir.0.join(MNEMONIC_FILE)).unwrap();
        let error = create_with(&dir.0, &unreachable()).await.err().unwrap();
        assert!(error.to_string().contains("words are missing"));
        assert!(!dir.0.join(MNEMONIC_FILE).exists());
    }

    #[tokio::test]
    async fn damaged_words_are_left_alone() {
        let dir = TempDir::new("damaged");
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(dir.0.join(MNEMONIC_FILE), "abandon aban").unwrap();
        let error = create_with(&dir.0, &unreachable()).await.err().unwrap();
        assert!(error.to_string().contains("damaged"), "{error:#}");
        let left = std::fs::read_to_string(dir.0.join(MNEMONIC_FILE)).unwrap();
        assert_eq!(left, "abandon aban");
    }

    #[test]
    fn each_network_has_its_own_page() {
        let page = |network| profile(network).unwrap().spa_url;
        assert_eq!(page(Network::Bitcoin), "https://tip.cheerflow.org/");
        assert_eq!(page(Network::Signet), "https://signet.tip.cheerflow.org/");
        assert_eq!(page(Network::Regtest), "http://localhost:8080/");
        assert!(profile(Network::Testnet).is_err());
    }

    #[test]
    fn sets_up_public_networks_only() {
        let signet = Setup::new(Network::Signet).unwrap();
        assert_eq!(signet.network, Network::Signet);
        assert_eq!(signet.config.server_address, "https://ark.signet.2nd.dev");
        assert!(Setup::new(Network::Regtest).is_err(), "the stack's");
        let mainnet = Setup::new(Network::Bitcoin).unwrap();
        assert_eq!(mainnet.config.server_address, "https://ark.second.tech");
    }
}
