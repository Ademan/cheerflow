//! Spike A1: a Bark wallet on Second's signet Ark server, running alongside a
//! Nostr client in one process. Run `cheerflowd --help` for usage.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use bark::movement::Movement;
use bark::onchain::OnchainWallet;
use bark::payment_request::PaymentInitOutput;
use bark::persist::BarkPersister;
use bark::persist::sqlite::SqliteClient;
use bark::{Config, OpenWalletArgs, Wallet, WalletSeed};
use bitcoin::{Amount, Network};
use clap::{Parser, Subcommand};
use futures_util::StreamExt;
use nostr_sdk::prelude::*;

const NETWORK: Network = Network::Signet;
const SERVER: &str = "https://ark.signet.2nd.dev";
const ESPLORA: &str = "https://esplora.signet.2nd.dev";
const USER_AGENT: &str = "cheerflow/0.1.0";
const DEFAULT_RELAY: &str = "wss://nos.lol";
const MNEMONIC_FILE: &str = "mnemonic";
const DB_FILE: &str = "db.sqlite";

/// A Bark wallet on Second's signet Ark server, with a Nostr client.
#[derive(Parser)]
struct Cli {
    /// Wallet directory [default: the platform's data directory, then
    /// cheerflowd/signet]
    #[arg(long, global = true)]
    datadir: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a wallet (writes a new mnemonic to DATADIR/mnemonic)
    Create,
    /// Show the server, balances and pending boards
    Info,
    /// Print an on-chain address to fund the wallet
    OnchainAddress,
    /// Move on-chain funds into Ark
    Board {
        /// Amount with a unit (e.g. 10000sat), or `all`
        amount: BoardAmount,
    },
    /// Print the address at an already derived key index, or a newly derived one
    ArkAddress {
        /// Key index to peek at (must already be derived)
        index: Option<u32>,
    },
    /// Mint a Lightning invoice, and cancel it unless --keep
    Invoice {
        /// Amount with a unit (e.g. 1000sat)
        amount: Amount,
        /// Leave the invoice open to be paid
        #[arg(long)]
        keep: bool,
    },
    /// Pay an Ark address, Lightning invoice or BIP 321 URI
    Send {
        /// Ark address, Lightning invoice or BIP 321 URI
        destination: String,
        /// Amount with a unit (e.g. 2000sat), if the destination doesn't
        /// carry one
        amount: Option<Amount>,
    },
    /// Run the wallet's daemon, print wallet movements, and check that a relay
    /// forwards kind 21059 events
    Watch {
        /// Relay to probe
        #[arg(default_value = DEFAULT_RELAY)]
        relay: String,
    },
}

#[derive(Clone, Copy)]
enum BoardAmount {
    All,
    Amount(Amount),
}

impl FromStr for BoardAmount {
    type Err = <Amount as FromStr>::Err;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "all" => Ok(Self::All),
            amount => amount.parse().map(Self::Amount),
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // nostr-sdk and Bark's gRPC client both use rustls, which needs a crypto
    // provider chosen before the first connection.
    env_logger::init();

    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("a rustls crypto provider is already installed"))?;

    let cli = Cli::parse();
    let datadir = match cli.datadir {
        Some(datadir) => datadir,
        None => default_datadir()?,
    };

    match cli.command {
        Command::Create => create(&datadir).await,
        Command::Info => info(&open(&datadir, false).await?).await,
        Command::OnchainAddress => onchain_address(&open(&datadir, false).await?).await,
        Command::Board { amount } => board(&open(&datadir, false).await?, amount).await,
        Command::ArkAddress { index } => ark_address(&open(&datadir, false).await?, index).await,
        Command::Invoice { amount, keep } => {
            invoice(&open(&datadir, false).await?, amount, keep).await
        }
        Command::Send { destination, amount } => {
            send(&open(&datadir, false).await?, &destination, amount).await
        }
        Command::Watch { relay } => watch(&datadir, &relay).await,
    }
}

/// The platform's per-user data directory (e.g. `$XDG_DATA_HOME` on Linux),
/// then `cheerflowd/<network>`.
fn default_datadir() -> anyhow::Result<PathBuf> {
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

async fn create(datadir: &Path) -> anyhow::Result<()> {
    let mnemonic_path = datadir.join(MNEMONIC_FILE);
    if mnemonic_path.exists() {
        bail!("a wallet already exists in {}", datadir.display());
    }
    std::fs::create_dir_all(datadir)?;
    let mnemonic = bip39::Mnemonic::generate(12)?;
    write_private(&mnemonic_path, &mnemonic.to_string())?;

    let wallet = open_with(datadir, &mnemonic, false, true).await?;
    println!("Created a signet wallet in {}", datadir.display());
    println!("Fingerprint: {}", wallet.properties().await?.fingerprint);
    Ok(())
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

async fn open(datadir: &Path, run_daemon: bool) -> anyhow::Result<Wallet> {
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
    let db: Arc<dyn BarkPersister> = Arc::new(SqliteClient::open(datadir.join(DB_FILE))?);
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

async fn sync(wallet: &Wallet) -> anyhow::Result<()> {
    wallet.sync_onchain().await.context("on-chain sync failed")?;
    wallet.sync().await;
    Ok(())
}

async fn info(wallet: &Wallet) -> anyhow::Result<()> {
    sync(wallet).await?;
    if let Some(ark) = wallet.ark_info().await? {
        println!(
            "Server: {SERVER}, {} network, VTXO lifetime {} blocks, minimum board {}",
            ark.network, ark.vtxo_lifetime, ark.min_board_amount,
        );
    }
    let onchain = wallet.onchain().context("no on-chain wallet")?;
    println!("On-chain balance: {}", onchain.read().await.balance().await);
    println!("Ark balance: {:#?}", wallet.balance().await?);
    Ok(())
}

async fn onchain_address(wallet: &Wallet) -> anyhow::Result<()> {
    let onchain = wallet.onchain().context("no on-chain wallet")?;
    println!("{}", onchain.write().await.address().await?);
    Ok(())
}

async fn board(wallet: &Wallet, amount: BoardAmount) -> anyhow::Result<()> {
    sync(wallet).await?;
    let pending = match amount {
        BoardAmount::All => wallet.board_all().await?,
        BoardAmount::Amount(amount) => wallet.board_amount(amount).await?,
    };
    println!("Board broadcast: {pending:#?}");
    println!("It completes after confirmation; run `watch` (or `info`) to let the wallet register it.");
    Ok(())
}

async fn ark_address(wallet: &Wallet, index: Option<u32>) -> anyhow::Result<()> {
    let (address, index) = match index {
        Some(index) => (wallet.peek_address(index).await?, index),
        None => wallet.new_address_with_index().await?,
    };
    println!("{address} (index {index})");
    Ok(())
}

async fn invoice(wallet: &Wallet, amount: Amount, keep: bool) -> anyhow::Result<()> {
    let invoice = wallet
        .bolt11_invoice(amount, Some("Cheerflow spike".to_owned()), None)
        .await?;
    println!("{invoice}");
    if !keep {
        wallet
            .cancel_lightning_receive(ark::lightning::PaymentHash::from(invoice))
            .await?;
        println!("Cancelled.");
    }
    Ok(())
}

async fn send(wallet: &Wallet, destination: &str, amount: Option<Amount>) -> anyhow::Result<()> {
    sync(wallet).await?;
    let request = wallet.parse_payment_request(destination).await?;
    let option = request.default_option().context("no usable payment method")?;
    let amount = request.amount.or(amount);
    let output = wallet
        .send_payment(&option.method, amount, None::<&str>, true)
        .await?;
    match output {
        PaymentInitOutput::Ark(movement) => println!("Sent over Ark, movement {movement}"),
        PaymentInitOutput::Lightning(invoice) => {
            println!("Paid invoice, payment hash {}", invoice.payment_hash())
        }
        PaymentInitOutput::Onchain(txid) => println!("Sent on-chain, txid {txid}"),
    }
    let balance = wallet.balance().await?;
    println!("Balance: spendable {}, pending {}", balance.spendable, balance.pending_in_round);
    Ok(())
}

/// One line per wallet movement, in place of Bark's multi-line debug output.
fn print_movement(movement: &Movement) {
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
    println!("{line}");
}

async fn watch(datadir: &Path, relay: &str) -> anyhow::Result<()> {
    let started = std::time::Instant::now();
    let wallet = open(datadir, true).await?;
    println!("[{:.1?}] Wallet open, daemon running", started.elapsed());

    // Nostr: subscribe to kind 21059 events for a throwaway key, then publish
    // one to it from a second client (a client doesn't report its own events),
    // to see the relay forward it.
    let keys = Keys::generate();
    let client = Client::default();
    client.add_relay(relay).await?;
    client.connect().await;
    let filter = Filter::new()
        .kind(Kind::Custom(21059))
        .pubkey(keys.public_key());
    client.subscribe(filter).await?;
    let mut nostr = client.notifications();
    println!("[{:.1?}] Subscribed on {relay}", started.elapsed());

    let sender = Client::default();
    sender.add_relay(relay).await?;
    sender.connect().await;
    let probe = EventBuilder::new(Kind::Custom(21059), "cheerflowd relay probe")
        .tag(Tag::public_key(keys.public_key()))
        .finalize(&Keys::generate())?;
    // send_event succeeds even when every relay rejects the event; the
    // rejections are in `failed`.
    let output = sender.send_event(&probe).await?;
    for url in output.success.keys() {
        println!("[{:.1?}] {url} accepted kind 21059 probe {}", started.elapsed(), probe.id);
    }
    for (url, reason) in &output.failed {
        println!("[{:.1?}] {url} rejected kind 21059 probe: {reason}", started.elapsed());
    }

    let mut movements = wallet.subscribe_notifications();
    println!("Watching wallet movements and Nostr events; Ctrl-C to stop.");
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            Some(notification) = movements.next() => {
                print!("[{:.1?}] Wallet: ", started.elapsed());
                match notification.movement() {
                    Some(movement) => print_movement(movement),
                    None => println!("{notification:?}"),
                }
            }
            Some(notification) = nostr.next() => {
                if let ClientNotification::Event { relay_url, event, .. } = notification {
                    println!("[{:.1?}] Nostr: kind {} {} from {relay_url}", started.elapsed(), event.kind, event.id);
                }
            }
            _ = tick.tick() => {
                let balance = wallet.balance().await?;
                println!(
                    "[{:.1?}] Balance: spendable {}, pending {}",
                    started.elapsed(), balance.spendable, balance.pending_in_round,
                );
            }
        }
    }
    sender.shutdown().await;
    client.shutdown().await;
    Ok(())
}
