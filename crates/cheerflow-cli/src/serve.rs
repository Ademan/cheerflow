//! `cheerflow serve`: the headless service on the wallet in DATADIR, with
//! its keys derived from the wallet's seed, its default endpoint signed by
//! the seed's NIP-06 identity, live rates, cheers shown by the overlay
//! (OBS browser sources), and donations going to an in-memory sink, or to
//! Streamlabs once connected.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use bitcoin::Network;
use cheerflow_proto::amount::{Amount, Denomination, Limit, LimitKind};
use cheerflow_proto::currency::Currency;
use cheerflow_rates::{Http, Oracle, Source, Timing};
use cheerflow_service::backup::BackupKey;
use cheerflow_service::backups::Backups;
use cheerflow_service::delivery::{self, ALERT_AGE};
use cheerflow_service::endpoints::{self, EndpointSettings};
use cheerflow_service::host::{self, Overlays, Running};
use cheerflow_service::overlay::server::{DEFAULT_PORT, Event};
use cheerflow_service::pipeline::{self, Outcome, Pipeline};
use cheerflow_service::pool::PoolSize;
use cheerflow_service::profile;
use cheerflow_service::restore;
use cheerflow_service::run::{Command, Report, StreamChange, StreamCommand};
use cheerflow_service::sink::{Delivery, MockSink, Sink};
use cheerflow_service::startup::Service;
use cheerflow_service::streamlabs::{self, Account, Credentials, Streamlabs};
use cheerflow_service::wallet::{self, RegtestStack, Setup};
use nostr::key::Keys;
use nostr::nips::nip19::ToBech32;
use nostr::types::{RelayUrl, Timestamp};
use tokio::io::AsyncBufReadExt;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// Where `contrib/regtest/regtest up` describes the stack.
pub const DEFAULT_REGTEST_ENV: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/regtest/env");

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
    /// or the streamer's own, with a page built for the same network
    /// [default: the network's (wallet::profile); `dx serve`'s on regtest]
    #[arg(long)]
    spa_url: Option<String>,
}

impl Args {
    /// The wallet directory when none is given: with --regtest, one in the
    /// stack's data directory.
    pub fn default_datadir(&self) -> Option<PathBuf> {
        self.regtest.then(|| regtest_datadir(&self.regtest_env))
    }
}

/// `serve --regtest`'s wallet directory, in the stack's data directory.
pub fn regtest_datadir(regtest_env: &Path) -> PathBuf {
    let env = std::fs::canonicalize(regtest_env).unwrap_or_else(|_| regtest_env.to_owned());
    env.parent()
        .unwrap_or(Path::new("."))
        .join("data")
        .join("cheerflow-serve")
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

/// Serves the live wallet of the data directory `base`.
pub async fn serve(base: &Path, network: Network, args: Args) -> anyhow::Result<()> {
    let datadir = &restore::live(base)?;
    let network = if args.regtest {
        Network::Regtest
    } else {
        network
    };
    let spa_url = match &args.spa_url {
        Some(url) => url.clone(),
        None => wallet::profile(network)?.spa_url.to_owned(),
    };
    // Before starting anything.
    anyhow::ensure!(
        spa_url.starts_with("https://") || spa_url.starts_with("http://"),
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
        println!("Regtest: Ark server {}, relay {}", stack.ark, stack.relay);
        (stack.setup(), Some(RelayUrl::parse(&stack.relay)?))
    } else {
        (Setup::new(network)?, None)
    };

    // Only a regtest wallet is created here; on signet, `create` first.
    let opened = host::open(base, &setup, args.regtest).await?;
    if opened.created {
        println!("Created a regtest wallet in {}", datadir.display());
    }
    let mut service = opened.service;
    let derived = opened.keys;
    println!("Started: {:?}", opened.repairs);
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
    let published = host::publish_endpoint(
        &mut service,
        &derived,
        &endpoint_settings,
        args.streamlabs,
        None,
    )
    .await?;
    for rejected in &published.rejected {
        let unlisted = if rejected.listed {
            ""
        } else {
            " (no longer listed)"
        };
        println!(
            "Endpoint not published to {}{unlisted}: {}",
            rejected.relay, rejected.reason
        );
    }
    println!("Endpoint: {}", published.naddr);
    println!(
        "Cheer link: {}",
        host::cheer_link(&spa_url, &published.naddr)
    );

    // The profile names the streamer on the cheer page; without a name of
    // their own, the one derived from the identity key.
    let name = profile::effective_name(&endpoint_settings.name, &derived.identity.public_key());
    if endpoint_settings.name.trim().is_empty() {
        println!("Name: {name} (derived; set one with --name)");
    }
    let identity = derived.identity.clone();
    let (profile_name, profile_relays) = (name.clone(), endpoint_settings.relays.clone());
    tokio::spawn(async move {
        match profile::publish(&identity, &profile_name, &profile_relays).await {
            Ok(profile::Outcome::Current) => println!("Profile: already current."),
            Ok(profile::Outcome::Published(published)) => println!(
                "Profile published to {} relay(s).",
                published.accepted.len()
            ),
            Err(error) => println!("Profile not published: {error:#}"),
        }
    });

    let settings = pipeline::Settings {
        streamer: name,
        ..pipeline::Settings::default()
    };
    let mut pipeline = Pipeline::new(derived.service.clone(), settings, now);
    pipeline.add_endpoint(&published.event)?;
    let rates = Oracle::new(Http::new()?, Source::native_defaults(), Timing::default());
    let settings = delivery::Settings {
        currency: endpoint_settings.currency,
        alert_age: ALERT_AGE,
        salt: derived.salt,
        blocked: cheerflow_service::filter::Blocked::new(
            service
                .ledger
                .user_value(cheerflow_service::user_value::BlockedWords)?,
        ),
    };
    let overlay = if args.no_overlay {
        None
    } else {
        let overlays = host::start_overlay(datadir, args.overlay_port, settings.clone()).await?;
        println!("Overlay on http://{}", overlays.overlay.addr);
        crate::overlay::command(&overlays.overlay, datadir, "overlay").await;
        Some(overlays)
    };
    let renewal = Renewal {
        created_at: published.endpoint.created_at,
        sign: Box::new(host::signer(&derived, &endpoint_settings, args.streamlabs)),
    };
    // As the app takes them, so the CLI makes files `restore` can use.
    let backups = match Backups::new(
        datadir,
        BackupKey::new(derived.backup),
        network,
        &service.ledger,
    ) {
        Ok(backups) => Some(backups),
        Err(error) => {
            println!("Backups are off: {error:#}");
            None
        }
    };
    let parts = Parts {
        service,
        backups,
        renewal,
        keys: derived.service,
        pipeline,
        pool_size: opened.pool_size,
        accept: args.accept,
        datadir: datadir.to_owned(),
        overlay,
        late_answers: published.late,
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
    backups: Option<Backups>,
    renewal: Renewal,
    keys: Keys,
    pipeline: Pipeline,
    pool_size: PoolSize,
    accept: bool,
    datadir: std::path::PathBuf,
    overlay: Option<Overlays>,
    /// The slower relays' answers to the endpoint published at start.
    late_answers: mpsc::UnboundedReceiver<host::LateAnswer>,
}

/// What renews the endpoint while the service runs.
struct Renewal {
    created_at: Timestamp,
    sign: Box<dyn Fn(Timestamp) -> anyhow::Result<nostr::event::Event> + Send>,
}

/// Runs the service, taking commands from stdin, until it stops.
/// `after_report` sees every report once it's printed.
async fn run_until_stopped<S: Sink + Send + Sync + 'static>(
    parts: Parts,
    rates: Oracle<Http>,
    delivery: Delivery<S>,
    mut after_report: impl FnMut(&Report),
) -> anyhow::Result<()> {
    let (feeder, overlay, mut events) = match parts.overlay {
        Some(overlays) => (
            Some(overlays.feeder),
            Some(overlays.overlay),
            Some(overlays.events),
        ),
        None => (None, None, None),
    };
    let Running {
        commands,
        mut reports,
        task: mut running,
    } = host::spawn(
        parts.service,
        parts.keys,
        parts.pipeline,
        rates,
        delivery,
        feeder,
        parts.pool_size,
        parts.backups,
    );
    host::forward_late(parts.late_answers, commands.clone());
    let renewal = host::spawn_renewal(
        commands.clone(),
        parts.renewal.created_at,
        parts.renewal.sign,
    );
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
                if let Report::Status { accepting: now, .. } = &report {
                    accepting = *now;
                }
                print_report(&report);
                if let Report::Stream(stream) = &report
                    && (stream.session.is_some() || stream.obs_live)
                    && !accepting
                {
                    println!("You're live, but cheers are paused: type `accept` to take them.");
                }
                after_report(&report);
            }
            _ = tokio::signal::ctrl_c() => commands.send(Command::Shutdown).await?,
            Some(event) = async { events.as_mut()?.recv().await }, if events.is_some() => {
                match event {
                    Event::Streaming { started, .. } => {
                        println!("OBS {} streaming.", if started { "started" } else { "stopped" });
                        let command = if started {
                            StreamCommand::ObsStarted
                        } else {
                            StreamCommand::ObsStopped
                        };
                        commands.send(Command::Stream(command)).await?;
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
                    // Stream sessions (stream-sessions-proposal.md §3); the
                    // obs-* ones stand in for OBS's events.
                    stream if stream.starts_with("stream ") => {
                        let command = match stream.trim_start_matches("stream ").trim() {
                            "start" => Some(StreamCommand::Start),
                            "end" => Some(StreamCommand::End),
                            "new" => Some(StreamCommand::NewStream),
                            "keep" => Some(StreamCommand::KeepStream),
                            "obs-start" => Some(StreamCommand::ObsStarted),
                            "obs-stop" => Some(StreamCommand::ObsStopped),
                            _ => None,
                        };
                        match command {
                            Some(command) => commands.send(Command::Stream(command)).await?,
                            None => println!("stream start|end|new|keep|obs-start|obs-stop"),
                        }
                    }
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
                            None => println!("Unknown command {other:?}: accept, pause, stream … or quit"),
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
    renewal.abort();
    drop(result??);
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
        Report::AcknowledgementShort(settled) => println!(
            "[{now}] acknowledgement {} for request {}: taken by {:?}, refused by {:?}, unanswered by {:?}",
            settled.outbox_id,
            settled.request_id,
            settled.accepted,
            settled.refused,
            settled.unanswered
        ),
        Report::Fed(fed) => println!(
            "[{now}] overlay feed: {} cheers changed",
            fed.versions.len()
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
        Report::EndpointRefused(rejected) => println!(
            "[{now}] endpoint not published to {}{}: {}",
            rejected.relay,
            if rejected.listed {
                ""
            } else {
                " (no longer listed)"
            },
            rejected.reason
        ),
        Report::Endpoint { rejected } => {
            println!("[{now}] renewed the endpoint");
            for rejected in rejected {
                println!(
                    "[{now}]   not published to {}: {}",
                    rejected.relay, rejected.reason
                );
            }
        }
        // Every 30 s: only when something is out of round.
        Report::OutOfRound {
            waiting,
            refreshing,
        } => {
            if *refreshing > 0 {
                println!("[{now}] refreshing {refreshing} sats received out of round");
            } else if *waiting > 0 {
                println!("[{now}] {waiting} sats received out of round wait for a refresh");
            }
        }
        Report::Review(items) => {
            for item in items {
                println!("[{now}] to review: {}", crate::review::summary(item));
            }
            println!("[{now}] `review` lists the queue");
        }
        Report::Recovery(progress) => {
            if let Some(pending) = progress.pending {
                println!(
                    "[{now}] recovery from the words in progress: {} VTXOs ({} sats) still missing, {} ({} sats) given up on",
                    pending.missing,
                    pending.missing_sats,
                    pending.abandoned,
                    pending.abandoned_sats
                );
            }
            if let Some(last) = progress.finished {
                println!(
                    "[{now}] recovery from the words done; {} VTXOs ({} sats) given up on",
                    last.abandoned, last.abandoned_sats
                );
            }
        }
        Report::BackedUp(taken) => println!(
            "[{now}] backed up ({}): {:?}, pruned {:?}",
            taken.why.name(),
            taken.files,
            taken.pruned
        ),
        Report::Stream(stream) => {
            let what = match stream.happened {
                Some(StreamChange::Started { by, accepted }) => {
                    format!(
                        "stream started ({}){}",
                        by.name(),
                        if accepted { "; accepting cheers" } else { "" }
                    )
                }
                Some(StreamChange::Continued { by, accepted }) => format!(
                    "stream continued ({}): it ended under 15 minutes ago{}",
                    by.name(),
                    if accepted { "; accepting cheers" } else { "" }
                ),
                Some(StreamChange::Ended { by }) => format!("stream ended ({})", by.name()),
                Some(StreamChange::Split) => {
                    "a new stream, split from the continued one".to_owned()
                }
                None => "stream".to_owned(),
            };
            let session = match stream.session {
                Some(session) => format!("session {} since {}", session.id, session.started_at),
                None => "no session".to_owned(),
            };
            println!(
                "[{now}] {what}: {session}{}{}",
                if stream.obs_live { ", OBS live" } else { "" },
                match stream.continued_from {
                    Some(_) => " (continued: `stream new` splits it, `stream keep` keeps it)",
                    None => "",
                }
            );
        }
        Report::Failed { task, error } => println!("[{now}] {task} failed: {error}"),
    }
}
