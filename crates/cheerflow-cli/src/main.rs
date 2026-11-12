//! Spike A1: a Bark wallet on Second's signet Ark server, running alongside a
//! Nostr client in one process. Run `cheerflow --help` for usage.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use anyhow::Context;
use bark::Wallet;
use bark::payment_request::PaymentInitOutput;
use bark::vtxo::VtxoState;
use bitcoin::Amount;
use cheerflow_service::wallet::{self, SERVER};
use clap::{Parser, Subcommand};
use futures_util::StreamExt;
use nostr_sdk::prelude::*;

mod overlay;
mod review;
mod serve;

const DEFAULT_RELAY: &str = "wss://nos.lol";

/// A Bark wallet on Second's signet Ark server, with a Nostr client.
#[derive(Parser)]
struct Cli {
    /// Wallet directory [default: the platform's data directory, then
    /// cheerflow/signet]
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
    /// Refresh VTXOs in the next round: those due (near expiry, or not worth
    /// exiting at current fees), or all spendable ones with --all
    Refresh {
        /// Refresh every spendable VTXO, not just those due
        #[arg(long)]
        all: bool,
        /// Don't wait for the round: register a delegated participation,
        /// which the server plays out without us. The wallet finishes it
        /// (forfeits, new VTXOs) the next time it runs after the round, e.g.
        /// with `watch` or `serve`.
        #[arg(long)]
        no_wait: bool,
    },
    /// Run the wallet's daemon, print wallet movements, and check that a relay
    /// forwards kind 21059 events
    Watch {
        /// Relay to probe
        #[arg(default_value = DEFAULT_RELAY)]
        relay: String,
    },
    /// Run the service: answer cheers on the given relays, with keys from
    /// the wallet's seed, until `quit` or Ctrl-C
    Serve(serve::Args),
    /// Connect your own Streamlabs app, so `serve --streamlabs` can post
    /// donations
    StreamlabsConnect(serve::ConnectArgs),
    /// Manage the overlay's widgets for OBS browser sources
    #[command(subcommand)]
    Overlay(overlay::Command),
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
    let regtest_datadir = match &cli.command {
        Command::Serve(args) => args.default_datadir(),
        _ => None,
    };
    let datadir = match (cli.datadir, regtest_datadir) {
        (Some(datadir), _) | (None, Some(datadir)) => datadir,
        (None, None) => wallet::default_datadir()?,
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
        Command::Refresh { all, no_wait } => {
            refresh(&open(&datadir, false).await?, all, no_wait).await
        }
        Command::Watch { relay } => watch(&datadir, &relay).await,
        Command::Serve(args) => serve::serve(&datadir, args).await,
        Command::StreamlabsConnect(args) => serve::connect(&datadir, args).await,
        Command::Overlay(command) => overlay::run(&datadir, command),
    }
}

async fn create(datadir: &Path) -> anyhow::Result<()> {
    let wallet = wallet::create(datadir).await?;
    println!("Created a signet wallet in {}", datadir.display());
    println!("Fingerprint: {}", wallet.properties().await?.fingerprint);
    Ok(())
}

async fn open(datadir: &Path, run_daemon: bool) -> anyhow::Result<Wallet> {
    wallet::open(datadir, run_daemon).await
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
    vtxos(wallet).await
}

/// Lists unspent VTXOs, soonest expiry first, marking those due for refresh.
async fn vtxos(wallet: &Wallet) -> anyhow::Result<()> {
    let tip = wallet.chain().tip().await?.to_u32();
    let threshold = wallet.config().vtxo_refresh_expiry_threshold;
    let due: Vec<_> = wallet.get_vtxos_to_refresh().await?.iter().map(|v| v.id()).collect();
    let rounds = wallet.pending_round_states().await?;
    let mut vtxos = wallet.vtxos().await?;
    vtxos.sort_by_key(|v| v.expiry_height());
    println!("VTXOs at height {tip} (refreshed {threshold} blocks before expiry):");
    if vtxos.is_empty() {
        println!("  none");
    }
    for vtxo in &vtxos {
        let expiry = vtxo.expiry_height().to_u32();
        let when = match expiry.checked_sub(tip) {
            Some(left) => format!("in {left} blocks"),
            None => format!("{} blocks ago", tip - expiry),
        };
        let mark = if due.contains(&vtxo.id()) {
            ", due for refresh".to_owned()
        } else if let VtxoState::Locked { holder: Some(holder) } = &vtxo.state
            && let Some(round) = rounds
                .iter()
                .find(|r| r.state().lock_holder().as_ref() == Some(holder))
        {
            format!(", in pending round #{}", round.id())
        } else {
            String::new()
        };
        println!(
            "  {} {} {}, expires at {expiry} ({when}){mark}",
            vtxo.id(),
            vtxo.amount(),
            vtxo.state.kind(),
        );
    }
    if let Some(height) = wallet.get_next_required_refresh_blockheight().await? {
        println!("Next refresh due at height {}", height.to_u32());
    }
    if !rounds.is_empty() {
        println!("Pending rounds:");
    }
    for round in &rounds {
        let state = round.state();
        let inputs = state.locked_pending_inputs();
        let locked: Amount = inputs.iter().map(|v| v.amount()).sum();
        print!(
            "  #{} {}, {} inputs locked ({locked}), {} to come",
            round.id(),
            state.flow_kind(),
            inputs.len(),
            state.pending_balance(),
        );
        match state.funding_tx().map(|tx| tx.compute_txid()) {
            Some(txid) => match wallet.chain().tx_confirmed(txid).await? {
                Some(height) => println!(", funding tx {txid} confirmed at {}", height.to_u32()),
                None => println!(", funding tx {txid} unconfirmed"),
            },
            None => println!(),
        }
    }
    Ok(())
}

/// Joins the next round to refresh VTXOs, and waits for it to finish, or
/// with `no_wait` registers a delegated participation and returns.
async fn refresh(wallet: &Wallet, all: bool, no_wait: bool) -> anyhow::Result<()> {
    sync(wallet).await?;
    let vtxos = if all {
        wallet.spendable_vtxos().await?
    } else {
        wallet.get_vtxos_to_refresh().await?
    };
    if vtxos.is_empty() {
        let locked = wallet.pending_round_input_vtxos().await?;
        if locked.is_empty() {
            println!("Nothing to refresh.");
        } else {
            let total: Amount = locked.iter().map(|v| v.amount()).sum();
            println!(
                "Nothing to refresh: {} VTXOs ({total}) are already locked in a pending \
                 round; `info` shows its progress.",
                locked.len(),
            );
        }
        return Ok(());
    }
    let total: Amount = vtxos.iter().map(|v| v.amount()).sum();
    if no_wait {
        let round = if all {
            wallet
                .refresh_vtxos_delegated(vtxos.iter().map(|v| v.id()))
                .await?
                .map(|state| state.id())
        } else {
            wallet.maybe_schedule_maintenance_refresh_delegated().await?
        };
        let Some(round) = round else {
            println!("Nothing was refreshed.");
            return Ok(());
        };
        println!(
            "Registered {} VTXOs ({total}) for the next round as pending round #{round}.",
            vtxos.len(),
        );
        eprintln!(
            "warning: the refresh isn't finished. After the round, run the wallet \
             (`cheerflow watch` or `serve`) until `info` no longer lists round #{round}: \
             it must forfeit the old VTXOs to receive the new ones."
        );
        return Ok(());
    }
    println!("Refreshing {} VTXOs ({total}); waiting for the next round...", vtxos.len());
    let status = if all {
        wallet.refresh_vtxos(vtxos.iter().map(|v| v.id())).await?
    } else {
        wallet.maintenance_refresh().await?
    };
    match status {
        Some(status) => println!("Round: {status:?}"),
        None => println!("Nothing was refreshed."),
    }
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
    let probe = EventBuilder::new(Kind::Custom(21059), "cheerflow relay probe")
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
                    Some(movement) => println!("{}", wallet::describe_movement(movement)),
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
