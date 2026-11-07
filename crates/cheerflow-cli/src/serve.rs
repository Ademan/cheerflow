//! `cheerflow serve`: the headless service on the wallet in DATADIR, with
//! its keys derived from the wallet's seed, its default endpoint signed by
//! the seed's NIP-06 identity, live rates, and donations going to an
//! in-memory sink until the Streamlabs adapter exists.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use cheerflow_proto::amount::{Amount, Denomination, Limit, LimitKind};
use cheerflow_proto::currency::Currency;
use cheerflow_proto::endpoint::Endpoint;
use cheerflow_proto::method::Method;
use cheerflow_rates::{Http, Oracle, Source, Timing};
use cheerflow_service::credit::VTXO_LIMITS;
use cheerflow_service::delivery::{self, ALERT_AGE};
use cheerflow_service::keys;
use cheerflow_service::pipeline::{self, Outcome, Pipeline};
use cheerflow_service::pool::PoolSize;
use cheerflow_service::relay::Relays;
use cheerflow_service::run::{self, Command, Report};
use cheerflow_service::sink::{Delivery, MockSink};
use cheerflow_service::startup;
use cheerflow_service::wallet::Setup;
use nostr::key::Keys;
use nostr::nips::nip19::{Nip19Coordinate, ToBech32};
use nostr::prelude::SignEvent;
use nostr::types::{RelayUrl, Timestamp};
use tokio::io::AsyncBufReadExt;
use tokio::sync::mpsc;

/// The installation's account and its service key's rotation: always the
/// first until restores look for theirs (`cheerflow-wallet.md` §3.1).
const ACCOUNT: u32 = 0;
const ROTATION: u32 = 0;

/// How long a published endpoint is valid (§3.16).
const ENDPOINT_LIFETIME: u64 = 30 * 24 * 60 * 60;

/// Bark's message and name limits on Streamlabs (§3.1, item 3).
const MAX_LEN_MESSAGE: u32 = 255;
const MAX_LEN_NAME: u32 = 25;

/// The most addresses the pool keeps free (§3.16), within half the gap
/// limit, and how many it derives at a time.
const POOL_TARGET: u32 = 1_000;
const POOL_BATCH: u32 = 10;

#[derive(clap::Args)]
pub struct Args {
    /// A relay to listen and publish on (repeat for more)
    #[arg(long = "relay", required = true)]
    relays: Vec<RelayUrl>,
    /// The streamer's Streamlabs currency, also the endpoint's display
    /// currency (e.g. USD)
    #[arg(long)]
    currency: Option<String>,
    /// The smallest cheer, in --currency (or BTC without one)
    #[arg(long)]
    min: Option<String>,
    /// The largest cheer, in --currency (or BTC without one)
    #[arg(long)]
    max: Option<String>,
    /// The streamer's name, for Lightning invoice memos
    #[arg(long, default_value = "")]
    name: String,
    /// Accept cheers at once, rather than starting paused
    #[arg(long)]
    accept: bool,
}

pub async fn serve(datadir: &Path, args: Args) -> anyhow::Result<()> {
    let setup = Setup::signet();
    let currency = args
        .currency
        .as_deref()
        .map(|code| Currency::from_code(code).with_context(|| format!("no currency {code}")))
        .transpose()?;
    let denomination = currency.map_or(Denomination::Btc, Denomination::Fiat);
    let limit = |kind, value: &Option<String>| -> anyhow::Result<Option<Limit>> {
        value
            .as_deref()
            .map(|value| {
                Ok(Limit {
                    kind,
                    amount: Amount::parse(value, denomination.code())
                        .with_context(|| format!("bad amount {value}"))?,
                    method: None,
                })
            })
            .transpose()
    };
    let limits: Vec<Limit> = [
        limit(LimitKind::Min, &args.min)?,
        limit(LimitKind::Max, &args.max)?,
    ]
    .into_iter()
    .flatten()
    .collect();

    let derived = keys::derive(
        &cheerflow_service::wallet::mnemonic(datadir)?,
        setup.network,
        ACCOUNT,
        ROTATION,
    )?;
    let gap_limit = setup.config.vtxo_key_gap_limit;
    let pool_size = PoolSize::new(POOL_TARGET.min(gap_limit / 2), POOL_BATCH, gap_limit)?;
    let (service, repairs) =
        startup::start(datadir, &setup, derived.service.public_key(), pool_size).await?;
    println!("Started: {repairs:?}");
    println!("Service key: {}", derived.service.public_key());
    println!("Identity: {}", derived.identity.public_key().to_bech32()?);

    let now = Timestamp::now();
    let endpoint = Endpoint {
        identity: derived.identity.public_key(),
        created_at: now,
        identifier: String::new(),
        service: derived.service.public_key(),
        relays: args.relays.clone(),
        methods: vec![Method::Lightning, Method::Ark],
        limits,
        min_vtxo: Some(VTXO_LIMITS.min),
        max_vtxos: VTXO_LIMITS.max,
        currency: currency.map(Denomination::Fiat),
        max_len_message: Some(MAX_LEN_MESSAGE),
        max_len_name: Some(MAX_LEN_NAME),
        pow: None,
        expiration: Some(Timestamp::from_secs(now.as_secs() + ENDPOINT_LIFETIME)),
        description: String::new(),
    };
    let event = derived.identity.sign_event(endpoint.to_unsigned())?;
    publish_endpoint(&derived.service, &event, &args.relays).await?;
    let naddr = Nip19Coordinate::new(endpoint.coordinate(), args.relays.clone()).to_bech32()?;
    println!("Endpoint: {naddr}");
    println!("Donation link: https://<spa host>/?e={naddr}");

    let settings = pipeline::Settings {
        streamer: args.name,
        ..pipeline::Settings::default()
    };
    let mut pipeline = Pipeline::new(derived.service.clone(), settings, now);
    pipeline.add_endpoint(&event)?;
    let rates = Oracle::new(Http::new()?, Source::native_defaults(), Timing::default());
    let sink = Arc::new(MockSink::new());
    let delivery = Delivery {
        sink: sink.clone(),
        settings: delivery::Settings {
            currency,
            alert_age: ALERT_AGE,
            salt: derived.salt,
        },
    };

    let (commands, command_receiver) = mpsc::channel(8);
    let (report_sender, mut reports) = mpsc::channel(256);
    let mut running = tokio::spawn(run::run(
        service,
        derived.service,
        pipeline,
        rates,
        delivery,
        pool_size,
        command_receiver,
        report_sender,
    ));
    if args.accept {
        commands.send(Command::Accept).await?;
    }
    println!("Type `accept`, `pause` or `quit` (or Ctrl-C).");

    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let mut stdin_open = true;
    let mut posted = 0;
    let result = loop {
        tokio::select! {
            result = &mut running => break result,
            Some(report) = reports.recv() => {
                print_report(&report);
                if let Report::Delivered(_) = report {
                    for (id, post) in sink.posted().into_iter().skip(posted) {
                        println!("  posted {id}: {post:?}");
                        posted += 1;
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => commands.send(Command::Shutdown).await?,
            line = lines.next_line(), if stdin_open => match line? {
                Some(line) => match line.trim() {
                    "accept" => commands.send(Command::Accept).await?,
                    "pause" => commands.send(Command::Pause).await?,
                    "quit" => commands.send(Command::Shutdown).await?,
                    "" => {}
                    other => println!("Unknown command {other:?}: accept, pause or quit"),
                },
                // Without a terminal, run until Ctrl-C.
                None => stdin_open = false,
            },
        }
    };
    let service = result??;
    drop(service);
    println!("Stopped.");
    Ok(())
}

/// Publishes the endpoint to its relays before the service starts listening
/// there, so viewers can find it.
async fn publish_endpoint(
    service: &Keys,
    event: &nostr::event::Event,
    relays: &[RelayUrl],
) -> anyhow::Result<()> {
    let client = Relays::connect(service, relays, Timestamp::now()).await?;
    let published = client.publish(event, relays).await;
    client.shutdown().await;
    let published = published?;
    for (relay, reason) in &published.rejected {
        println!("Endpoint not published to {relay}: {reason}");
    }
    if published.accepted.is_empty() {
        anyhow::bail!("no relay took the endpoint");
    }
    Ok(())
}

fn print_report(report: &Report) {
    let now = Timestamp::now();
    match report {
        Report::Handled(Outcome::Invoiced(id)) => println!("[{now}] invoiced request {id}"),
        Report::Handled(Outcome::Refused(refused)) => {
            println!("[{now}] refused a request: {}", refused.reason)
        }
        Report::Handled(Outcome::Dropped(dropped)) => {
            println!("[{now}] dropped a wrap: {dropped:?}")
        }
        Report::Credited(credits) => {
            for credit in credits {
                println!(
                    "[{now}] credited {} sats ({:?}, counted: {}) to {}: total {}, {:?}",
                    credit.sats,
                    credit.method,
                    credit.counted,
                    credit.request_id,
                    credit.total,
                    credit.status
                );
            }
        }
        Report::Flushed(flushed) => println!("[{now}] replies: {flushed:?}"),
        Report::Delivered(delivered) => {
            println!("[{now}] donations: {delivered:?}");
            if delivered.reconnect {
                println!("[{now}] the sink refused its token: reconnect it");
            }
        }
        Report::Status {
            accepting,
            published,
        } => println!(
            "[{now}] status {}: {} relays took it, {} didn't",
            if *accepting { "accepting" } else { "paused" },
            published.accepted.len(),
            published.rejected.len()
        ),
        Report::Failed { task, error } => println!("[{now}] {task} failed: {error}"),
    }
}
