//! `cheerflow serve`: the headless service on the wallet in DATADIR, with
//! its keys derived from the wallet's seed, its default endpoint signed by
//! the seed's NIP-06 identity, live rates, cheers shown by the overlay
//! (OBS browser sources), and donations going to an in-memory sink, or to
//! Streamlabs once connected.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use cheerflow_proto::amount::{Amount, Denomination, Limit, LimitKind};
use cheerflow_proto::currency::Currency;
use cheerflow_proto::endpoint::Endpoint;
use cheerflow_proto::method::Method;
use cheerflow_rates::{Http, Oracle, Source, Timing};
use cheerflow_service::credit::VTXO_LIMITS;
use cheerflow_service::delivery::{self, ALERT_AGE};
use cheerflow_service::endpoints::{self, EndpointSettings, PublishTo};
use cheerflow_service::keys;
use cheerflow_service::overlay::Feeder;
use cheerflow_service::overlay::server::{self as overlay_server, DEFAULT_PORT, Event, Overlay};
use cheerflow_service::overlay::store::Store;
use cheerflow_service::pipeline::{self, Outcome, Pipeline};
use cheerflow_service::pool::PoolSize;
use cheerflow_service::relay::Relays;
use cheerflow_service::run::{self, Command, Report};
use cheerflow_service::sink::{Delivery, MockSink, Sink};
use cheerflow_service::startup::{self, Service};
use cheerflow_service::streamlabs::{self, Account, Credentials, Streamlabs};
use cheerflow_service::wallet::{self, RegtestStack, Setup};
use nostr::key::Keys;
use nostr::nips::nip19::{Nip19Coordinate, ToBech32};
use nostr::prelude::SignEvent;
use nostr::types::{RelayUrl, Timestamp};
use tokio::io::AsyncBufReadExt;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// The installation's account and its service key's rotation: always the
/// first until restores look for theirs (`cheerflow-wallet.md` §3.1).
const ACCOUNT: u32 = 0;
const ROTATION: u32 = 0;

/// How long a published endpoint is valid (§3.16).
const ENDPOINT_LIFETIME: u64 = 30 * 24 * 60 * 60;

/// The message and name limits (`browser-source.md` §6.5): Streamlabs' own
/// while it is connected, longer otherwise (proposed values).
const STREAMLABS_MAX_LEN_MESSAGE: u32 = 255;
const STREAMLABS_MAX_LEN_NAME: u32 = 25;
const MAX_LEN_MESSAGE: u32 = 500;
const MAX_LEN_NAME: u32 = 50;

/// The most addresses the pool keeps free (§3.16), within half the gap
/// limit, and how many it derives at a time.
const POOL_TARGET: u32 = 1_000;
const POOL_BATCH: u32 = 10;

/// Where `contrib/regtest/regtest up` describes the stack.
const DEFAULT_REGTEST_ENV: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/regtest/env");

#[derive(clap::Args)]
pub struct Args {
    /// A relay for the endpoint to list, where the service listens and
    /// publishes (repeat for more). Replaces the saved relays; needed on the
    /// first run, except with --regtest, whose default is the stack's relay.
    /// Relays dropped from the list still get the endpoint, for old links
    #[arg(long = "relay", value_name = "URL")]
    relays: Vec<RelayUrl>,
    /// Drop a relay from the saved list (repeat for more)
    #[arg(long = "no-relay", value_name = "URL")]
    no_relays: Vec<RelayUrl>,
    /// Run on the local regtest stack (`contrib/regtest`) rather than
    /// signet: its Ark server, bitcoind and relay, with a wallet of its own,
    /// created on first run in the stack's data directory (so `regtest
    /// reset` removes it) unless --datadir is given. For testing the cheer
    /// page with no signet funds; build the page with
    /// CHEERFLOW_NETWORK=regtest
    #[arg(long)]
    regtest: bool,
    /// The regtest stack's env file, written by `regtest up`
    #[arg(long, default_value = DEFAULT_REGTEST_ENV, value_name = "FILE")]
    regtest_env: PathBuf,
    /// The streamer's currency (e.g. USD): the endpoint's display currency,
    /// the overlay's, and Streamlabs' when a cheer's own currency isn't one
    /// Streamlabs takes. Saved, like --min, --max and --name: later runs
    /// keep it unless given again
    #[arg(long, conflicts_with = "no_currency")]
    currency: Option<String>,
    /// Remove the saved currency (BTC only)
    #[arg(long)]
    no_currency: bool,
    /// The smallest cheer, in the currency (or BTC without one)
    #[arg(long, conflicts_with = "no_min")]
    min: Option<String>,
    /// Remove the saved smallest cheer
    #[arg(long)]
    no_min: bool,
    /// The largest cheer, in the currency (or BTC without one)
    #[arg(long, conflicts_with = "no_max")]
    max: Option<String>,
    /// Remove the saved largest cheer
    #[arg(long)]
    no_max: bool,
    /// The streamer's name, for Lightning invoice memos
    #[arg(long)]
    name: Option<String>,
    /// Accept cheers at once, rather than starting paused
    #[arg(long)]
    accept: bool,
    /// Post donations to Streamlabs (connect it first with
    /// `streamlabs-connect`), rather than only keeping them in memory
    #[arg(long)]
    streamlabs: bool,
    /// Don't serve the overlay (OBS browser sources)
    #[arg(long)]
    no_overlay: bool,
    /// The overlay's port; OBS URLs name it
    #[arg(long, default_value_t = DEFAULT_PORT)]
    overlay_port: u16,
    /// Where the cheer page is hosted, for the cheer link: any static host,
    /// or the streamer's own. The default is `dx serve`'s, for development
    #[arg(long, default_value = "http://localhost:8080/")]
    spa_url: String,
}

impl Args {
    /// The wallet directory when none is given: with --regtest, one in the
    /// stack's data directory.
    pub fn default_datadir(&self) -> Option<PathBuf> {
        self.regtest.then(|| {
            let env = std::fs::canonicalize(&self.regtest_env)
                .unwrap_or_else(|_| self.regtest_env.clone());
            env.parent()
                .unwrap_or(Path::new("."))
                .join("data")
                .join("cheerflow-serve")
        })
    }
}

/// `cheerflow streamlabs-connect`.
#[derive(clap::Args)]
pub struct ConnectArgs {
    /// Your Streamlabs app's client id
    #[arg(long)]
    client_id: String,
    /// The port of the app's redirect URI, http://localhost:PORT/streamlabs
    #[arg(long, default_value_t = 8435)]
    port: u16,
}

/// Connects the streamer's own Streamlabs app (`cheerflow-wallet.md`
/// §3.10.1, option 1): asks for its secret, sends the streamer to approve
/// it, takes the code from the redirect and saves the token in DATADIR.
pub async fn connect(datadir: &Path, args: ConnectArgs) -> anyhow::Result<()> {
    let path = streamlabs::REDIRECT_PATH;
    let redirect_uri = format!("http://localhost:{}{path}", args.port);
    println!("Your Streamlabs app's redirect URI must be exactly {redirect_uri}");
    println!("Paste the app's client secret, then press Enter:");
    let mut secret = String::new();
    tokio::io::BufReader::new(tokio::io::stdin())
        .read_line(&mut secret)
        .await?;
    let credentials = Credentials {
        client_id: args.client_id,
        client_secret: secret.trim().to_owned(),
        redirect_uri,
    };
    if credentials.client_secret.is_empty() {
        anyhow::bail!("no client secret");
    }

    // A browser may take localhost for either loopback address.
    let mut listeners = Vec::new();
    for address in [
        format!("127.0.0.1:{}", args.port),
        format!("[::1]:{}", args.port),
    ] {
        if let Ok(listener) = TcpListener::bind(&address).await {
            listeners.push(listener);
        }
    }
    if listeners.is_empty() {
        anyhow::bail!("port {} is in use; pass another with --port", args.port);
    }
    let state = Keys::generate().secret_key().to_secret_hex();
    println!("Open this in your browser and approve the app:");
    println!("{}", streamlabs::authorize_url(&credentials, &state));
    // Streamlabs' codes last 5 minutes.
    let code = tokio::time::timeout(
        Duration::from_secs(10 * 60),
        streamlabs::wait_for_code(&listeners, path, &state),
    )
    .await
    .context("no answer from the browser within 10 minutes")??;

    let http = streamlabs::Http::new()?;
    let token = streamlabs::exchange_code(&http, &credentials, &code).await?;
    let account = Account { credentials, token };
    std::fs::create_dir_all(datadir)?;
    account.save(&datadir.join(streamlabs::ACCOUNT_FILE))?;
    println!(
        "Connected{}; saved in {}",
        if account.token.refresh.is_some() {
            ""
        } else {
            " (no refresh token)"
        },
        datadir.join(streamlabs::ACCOUNT_FILE).display()
    );
    Ok(())
}

pub async fn serve(datadir: &Path, args: Args) -> anyhow::Result<()> {
    // Before starting anything.
    anyhow::ensure!(
        args.spa_url.starts_with("https://") || args.spa_url.starts_with("http://"),
        "--spa-url must be an http(s) URL"
    );
    let account = if args.streamlabs {
        Some(
            Account::load(datadir)?
                .context("Streamlabs isn't connected; run `streamlabs-connect` first")?,
        )
    } else {
        None
    };
    let (setup, default_relay) = if args.regtest {
        let stack = RegtestStack::read(&args.regtest_env)?;
        let setup = stack.setup();
        if wallet::mnemonic(datadir).is_err() {
            drop(wallet::create_with(datadir, &setup).await?);
            println!("Created a regtest wallet in {}", datadir.display());
        }
        println!("Regtest: Ark server {}, relay {}", stack.ark, stack.relay);
        (setup, Some(RelayUrl::parse(&stack.relay)?))
    } else {
        (Setup::signet(), None)
    };

    let derived = keys::derive(
        &cheerflow_service::wallet::mnemonic(datadir)?,
        setup.network,
        ACCOUNT,
        ROTATION,
    )?;
    let gap_limit = setup.config.vtxo_key_gap_limit;
    let pool_size = PoolSize::new(POOL_TARGET.min(gap_limit / 2), POOL_BATCH, gap_limit)?;
    let (mut service, repairs) =
        startup::start(datadir, &setup, derived.service.public_key(), pool_size).await?;
    println!("Started: {repairs:?}");
    println!("Service key: {}", derived.service.public_key());
    println!("Identity: {}", derived.identity.public_key().to_bech32()?);

    let now = Timestamp::now();
    let saved = service.ledger.endpoint_settings(endpoints::DEFAULT)?;
    let endpoint_settings = apply_flags(saved.clone(), &args, default_relay)?;
    if saved.as_ref() != Some(&endpoint_settings) {
        service
            .ledger
            .save_endpoint_settings(endpoints::DEFAULT, &endpoint_settings, now)?;
        println!("Saved the endpoint settings.");
    }
    print_settings(&endpoint_settings);
    let EndpointSettings {
        currency,
        name,
        limits,
        relays,
    } = endpoint_settings;
    let endpoint = Endpoint {
        identity: derived.identity.public_key(),
        created_at: now,
        identifier: String::new(),
        service: derived.service.public_key(),
        relays: relays.clone(),
        methods: vec![Method::Lightning, Method::Ark],
        limits,
        min_vtxo: Some(VTXO_LIMITS.min),
        max_vtxos: VTXO_LIMITS.max,
        currency: currency.map(Denomination::Fiat),
        max_len_message: Some(if args.streamlabs {
            STREAMLABS_MAX_LEN_MESSAGE
        } else {
            MAX_LEN_MESSAGE
        }),
        max_len_name: Some(if args.streamlabs {
            STREAMLABS_MAX_LEN_NAME
        } else {
            MAX_LEN_NAME
        }),
        pow: None,
        expiration: Some(Timestamp::from_secs(now.as_secs() + ENDPOINT_LIFETIME)),
        description: String::new(),
    };
    let event = derived.identity.sign_event(endpoint.to_unsigned())?;
    let publish_to = service.ledger.endpoint_publish_to(endpoints::DEFAULT)?;
    let took = publish_endpoint(&derived.service, &event, &publish_to).await?;
    service
        .ledger
        .endpoint_published(endpoints::DEFAULT, &took, Timestamp::now())?;
    let naddr = Nip19Coordinate::new(endpoint.coordinate(), relays.clone()).to_bech32()?;
    println!("Endpoint: {naddr}");
    println!("Cheer link: {}", cheer_link(&args.spa_url, &naddr));

    let settings = pipeline::Settings {
        streamer: name,
        ..pipeline::Settings::default()
    };
    let mut pipeline = Pipeline::new(derived.service.clone(), settings, now);
    pipeline.add_endpoint(&event)?;
    let rates = Oracle::new(Http::new()?, Source::native_defaults(), Timing::default());
    let settings = delivery::Settings {
        currency,
        alert_age: ALERT_AGE,
        salt: derived.salt,
    };
    let overlay = if args.no_overlay {
        None
    } else {
        let ledger = datadir.join(cheerflow_service::startup::LEDGER_FILE);
        let last = Store::open(&ledger)?.last_seq()?;
        let (feeder, feed, status) = Feeder::new(settings.clone(), last);
        let (events, event_receiver) = mpsc::channel(32);
        let config = overlay_server::Config {
            datadir: datadir.to_owned(),
            ledger,
            port: args.overlay_port,
            alert_age: ALERT_AGE,
        };
        let overlay = Overlay::start(config, feed, status, events).await?;
        println!("Overlay on http://{}", overlay.addr);
        crate::overlay::command(&overlay, datadir, "overlay").await;
        Some((feeder, overlay, event_receiver))
    };
    let parts = Parts {
        service,
        keys: derived.service,
        pipeline,
        pool_size,
        accept: args.accept,
        datadir: datadir.to_owned(),
        overlay,
    };

    if let Some(account) = account {
        let sink = Streamlabs::new(
            streamlabs::Http::new()?,
            account,
            Some(datadir.join(streamlabs::ACCOUNT_FILE)),
        );
        println!("Posting donations to Streamlabs.");
        let delivery = Delivery { sink, settings };
        run_until_stopped(parts, rates, delivery, |_| {}).await
    } else {
        let sink = Arc::new(MockSink::new());
        println!("Posting donations to memory only (pass --streamlabs to post them).");
        let delivery = Delivery {
            sink: sink.clone(),
            settings,
        };
        let mut posted = 0;
        let show = move |report: &Report| {
            if let Report::Delivered(_) = report {
                for (id, post) in sink.posted().into_iter().skip(posted) {
                    println!("  posted {id}: {post:?}");
                    posted += 1;
                }
            }
        };
        run_until_stopped(parts, rates, delivery, show).await
    }
}

/// What the service runs with, besides its rates and sink.
struct Parts {
    service: Service,
    keys: Keys,
    pipeline: Pipeline,
    pool_size: PoolSize,
    accept: bool,
    datadir: std::path::PathBuf,
    overlay: Option<(Feeder, Overlay, mpsc::Receiver<Event>)>,
}

/// Runs the service, taking commands from stdin, until it stops.
/// `after_report` sees every report once it's printed.
async fn run_until_stopped<S: Sink + Send + Sync + 'static>(
    parts: Parts,
    rates: Oracle<Http>,
    delivery: Delivery<S>,
    mut after_report: impl FnMut(&Report),
) -> anyhow::Result<()> {
    let (commands, command_receiver) = mpsc::channel(8);
    let (report_sender, mut reports) = mpsc::channel(256);
    let (feeder, overlay, mut events) = match parts.overlay {
        Some((feeder, overlay, events)) => (Some(feeder), Some(overlay), Some(events)),
        None => (None, None, None),
    };
    let mut running = tokio::spawn(run::run(
        parts.service,
        parts.keys,
        parts.pipeline,
        rates,
        delivery,
        feeder,
        parts.pool_size,
        command_receiver,
        report_sender,
    ));
    if parts.accept {
        commands.send(Command::Accept).await?;
    }
    println!("Type `accept`, `pause` or `quit` (or Ctrl-C).");
    println!("Review: {}", crate::review::HELP);
    if overlay.is_some() {
        println!("Overlay: {}", crate::overlay::HELP);
    }
    let mut accepting = parts.accept;

    let mut lines = stdin_lines();
    let mut stdin_open = true;
    let result = loop {
        tokio::select! {
            result = &mut running => break result,
            Some(report) = reports.recv() => {
                print_report(&report);
                after_report(&report);
            }
            _ = tokio::signal::ctrl_c() => commands.send(Command::Shutdown).await?,
            Some(event) = async { events.as_mut()?.recv().await }, if events.is_some() => {
                match event {
                    Event::Streaming { started: true, .. } if !accepting => println!(
                        "OBS started streaming, but cheers are paused: type `accept` to take them."
                    ),
                    Event::Streaming { started, .. } => {
                        println!("OBS {} streaming.", if started { "started" } else { "stopped" })
                    }
                    Event::Unanswered { instance, cheer: Some(cheer) } => println!(
                        "overlay: {instance} didn't start the alert for {cheer} in time, so it \
                         wasn't shown; `replay {instance} {cheer}` to try again."
                    ),
                    Event::Unanswered { instance, cheer: None } => {
                        println!("overlay: {instance} didn't start the test alert in time.")
                    }
                    Event::Failed(error) => println!("overlay: {error}"),
                }
            }
            line = lines.recv(), if stdin_open => match line {
                Some(line) => match line.trim() {
                    "accept" => {
                        accepting = true;
                        commands.send(Command::Accept).await?
                    }
                    "pause" => {
                        accepting = false;
                        commands.send(Command::Pause).await?
                    }
                    "quit" => commands.send(Command::Shutdown).await?,
                    "" => {}
                    other => {
                        let mut handled = crate::review::command(&commands, other).await;
                        if handled.is_none()
                            && let Some(overlay) = &overlay
                        {
                            handled = crate::overlay::command(overlay, &parts.datadir, other).await;
                        }
                        match handled {
                            Some(Ok(())) => {}
                            Some(Err(error)) => println!("{error:#}"),
                            None => println!("Unknown command {other:?}: accept, pause or quit"),
                        }
                    }
                },
                // Without a terminal, run until Ctrl-C.
                None => {
                    stdin_open = false;
                    println!("No more commands from stdin; Ctrl-C stops the service.");
                }
            },
        }
    };
    let service = result??;
    drop(service);
    println!("Stopped.");
    Ok(())
}

/// Lines from stdin, read on a thread of their own. Tokio's stdin reads on
/// its blocking pool, and the runtime waits for that read before the
/// process can exit: after Ctrl-C, `serve` stopped but hung until Enter or
/// Ctrl-D. A plain thread doesn't hold the process up. The channel closes
/// at end of input, or on a read error.
fn stdin_lines() -> mpsc::Receiver<String> {
    let (sender, receiver) = mpsc::channel(16);
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let line = match line {
                Ok(line) => line,
                Err(error) => {
                    println!("Can't read stdin: {error}");
                    break;
                }
            };
            if sender.blocking_send(line).is_err() {
                break;
            }
        }
    });
    receiver
}

/// The saved endpoint settings, changed by the flags given. The first run
/// needs relays: from --relay, or with --regtest the stack's.
fn apply_flags(
    saved: Option<EndpointSettings>,
    args: &Args,
    default_relay: Option<RelayUrl>,
) -> anyhow::Result<EndpointSettings> {
    let mut settings = saved.unwrap_or(EndpointSettings {
        currency: None,
        name: String::new(),
        limits: Vec::new(),
        relays: default_relay.into_iter().collect(),
    });
    if args.no_currency {
        settings.currency = None;
    } else if let Some(code) = &args.currency {
        settings.currency =
            Some(Currency::from_code(code).with_context(|| format!("no currency {code}"))?);
    }
    let denomination = settings
        .currency
        .map_or(Denomination::Btc, Denomination::Fiat);
    for (kind, value, remove) in [
        (LimitKind::Min, &args.min, args.no_min),
        (LimitKind::Max, &args.max, args.no_max),
    ] {
        if !remove && value.is_none() {
            continue;
        }
        settings
            .limits
            .retain(|limit| limit.kind != kind || limit.method.is_some());
        if let Some(value) = value {
            settings.limits.push(Limit {
                kind,
                amount: Amount::parse(value, denomination.code())
                    .with_context(|| format!("bad amount {value}"))?,
                method: None,
            });
        }
    }
    if let Some(name) = &args.name {
        settings.name.clone_from(name);
    }
    if !args.relays.is_empty() {
        settings.relays.clear();
        for relay in &args.relays {
            if !settings.relays.contains(relay) {
                settings.relays.push(relay.clone());
            }
        }
    }
    settings
        .relays
        .retain(|relay| !args.no_relays.contains(relay));
    anyhow::ensure!(
        !settings.relays.is_empty(),
        "the endpoint has no relays: pass --relay (they are saved for later runs)"
    );
    Ok(settings)
}

fn print_settings(settings: &EndpointSettings) {
    let relays: Vec<&str> = settings.relays.iter().map(RelayUrl::as_str).collect();
    println!("Relays: {}", relays.join(" "));
    let limits: Vec<String> = settings
        .limits
        .iter()
        .map(|limit| {
            let kind = match limit.kind {
                LimitKind::Min => "min",
                LimitKind::Max => "max",
            };
            let method = limit
                .method
                .map(|method| format!(" ({})", method.name()))
                .unwrap_or_default();
            format!(
                "{kind} {} {}{method}",
                limit.amount.to_value_string(),
                limit.amount.denomination().code()
            )
        })
        .collect();
    println!(
        "Currency: {}; limits: {}; name: {}",
        settings
            .currency
            .as_ref()
            .map_or("none (BTC)", Currency::code),
        if limits.is_empty() {
            "none".to_owned()
        } else {
            limits.join(", ")
        },
        if settings.name.is_empty() {
            "(none)"
        } else {
            &settings.name
        },
    );
}

/// Publishes the endpoint to its relays before the service starts listening
/// there, so viewers can find it, and to relays it no longer lists, so old
/// links find it too. At least one listed relay must take it. Returns the
/// relays that did.
async fn publish_endpoint(
    service: &Keys,
    event: &nostr::event::Event,
    to: &PublishTo,
) -> anyhow::Result<Vec<RelayUrl>> {
    let all: Vec<RelayUrl> = to.listed.iter().chain(&to.removed).cloned().collect();
    let client = Relays::connect(service, &all, Timestamp::now()).await?;
    let published = client.publish(event, &all).await;
    client.shutdown().await;
    let published = published?;
    for (relay, reason) in &published.rejected {
        let unlisted = if to.removed.contains(relay) {
            " (no longer listed)"
        } else {
            ""
        };
        println!("Endpoint not published to {relay}{unlisted}: {reason}");
    }
    if !published
        .accepted
        .iter()
        .any(|relay| to.listed.contains(relay))
    {
        anyhow::bail!("none of the endpoint's relays took it");
    }
    Ok(published.accepted.into_iter().collect())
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
        Report::Fed(fed) => println!(
            "[{now}] overlay feed: {} new cheers, {} credits skipped",
            fed.entries.len(),
            fed.skipped
        ),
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
        Report::Review(items) => {
            for item in items {
                println!("[{now}] to review: {}", crate::review::summary(item));
            }
            println!("[{now}] `review` lists the queue");
        }
        Report::Failed { task, error } => println!("[{now}] {task} failed: {error}"),
    }
}

/// The link viewers open: the page at `base` with the endpoint's naddr.
fn cheer_link(base: &str, naddr: &str) -> String {
    let separator = if base.contains('?') { '&' } else { '?' };
    format!("{base}{separator}e={naddr}")
}
