//! The service on its own thread and tokio runtime, apart from Dioxus's, so
//! wallet work can't stall the window (spike A2). It runs what
//! `cheerflow serve` runs (`cheerflow_service::host`), with the app's
//! defaults (`cheerflow-wallet.md` §3.1.1); the window talks to it through
//! two channels: requests in, [`Update`]s out.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context;
use cheerflow_proto::currency::Currency;
use cheerflow_rates::{Http, Oracle, Source, Timing};
use cheerflow_service::backup::BackupKey;
use cheerflow_service::backups::{self, Backups};
use cheerflow_service::delivery::{self, ALERT_AGE};
use cheerflow_service::endpoints::{self, EndpointSettings};
use cheerflow_service::filter;
use cheerflow_service::host::{self, Overlays, Running};
use cheerflow_service::keys::Derived;
use cheerflow_service::ledger::Ledger;
use cheerflow_service::overlay::Feeder;
use cheerflow_service::overlay::instances::{Instance, Instances};
use cheerflow_service::overlay::server::{DEFAULT_PORT, Event as OverlayEvent, Overlay};
use cheerflow_service::overlay::store::Store;
use cheerflow_service::overlay::widgets::{self, Registry};
use cheerflow_service::pipeline::{self, Pipeline};
use cheerflow_service::pool::PoolSize;
use cheerflow_service::profile;
use cheerflow_service::refresh::Thresholds;
use cheerflow_service::restore::{self, Prepared};
use cheerflow_service::review::{Action, Answer};
use cheerflow_service::run::{self, Command, NewSettings, Report, SendLog, StreamCommand};
use cheerflow_service::send;
use cheerflow_service::sink::{Delivery, MockSink, Sink};
use cheerflow_service::startup::{LEDGER_FILE, Service};
use cheerflow_service::streamlabs::{self, Account, Streamlabs};
use cheerflow_service::user_value::{
    AcceptOnStreamStart, AlertCreatedAt, BackupFolder, BalanceFirst, BalanceUnit, BlockedWords,
    RefreshOnPause, RefreshWhileAccepting, RestoredAt, SessionsFollowObs, WordsSavedAt,
};
use cheerflow_service::wallet::{self, NotCreated, Setup};
use nostr::key::Keys;
use nostr::types::{RelayUrl, Timestamp};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::quit::Risk;
use crate::settings::{self, Form};
use crate::state::{
    self, Balance, Cheer, Name, Restore, Saving, SendQuote, Sending, StreamSettings, Update,
};

/// How often the balance is read besides after credits: payments that
/// aren't cheers, and refreshes, change it too.
const BALANCE_INTERVAL: Duration = Duration::from_secs(30);

/// The service threads' stack. Polling Bark's payments (the Send screen)
/// takes more than the 2 MiB tokio gives a thread by default, at least in a
/// debug build.
const SERVICE_STACK: usize = 8 * 1024 * 1024;

/// A Skip alert asked longer ago than this (while the service started) is
/// too late: it would end whatever alert is showing by then.
const SKIP_STALE: Duration = Duration::from_secs(3);

/// How long quitting waits for the service to publish `paused` and stop.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// How long to wait before trying again to create the wallet when the Ark
/// server can't be reached: doubling from the first to the last.
const CREATE_RETRY: Duration = Duration::from_secs(5);
const CREATE_RETRY_MAX: Duration = Duration::from_secs(60);

/// The widget created on first run (`cheerflow-wallet.md` §3.1.1).
const ALERT_WIDGET: &str = "cheerflow.alert";

pub enum Request {
    /// Restore from the recovery words and a backup file
    /// (`restore-proposal.md` §2), in place of a wallet that has never
    /// received anything (§2a), such as the one made at first launch.
    Restore {
        words: String,
        file: PathBuf,
    },
    /// Go ahead with a restore whose recovery was incomplete.
    RestoreAnyway,
    /// Back up to this folder as well, or to none but the data directory's.
    SetBackupFolder(Option<PathBuf>),
    /// The streamer has read what to do after a restore.
    RestoreNoted,
    /// Start or end a stream, or choose about a continued one
    /// (`stream-sessions-proposal.md`).
    Stream(StreamCommand),
    /// Settings › Streams.
    SetStreamSettings(StreamSettings),
    Accept,
    Pause,
    /// Apply the settings form.
    ApplySettings(Form),
    /// Change the relays, one URL per line: restarts the service, so only
    /// while paused.
    SetRelays(String),
    /// Add an overlay of this widget type.
    AddOverlay(String),
    /// Remove this overlay.
    RemoveOverlay(String),
    /// Open this overlay's settings page in the browser.
    OverlaySettings(String),
    /// Send this overlay a test alert.
    TestAlert(String),
    /// Show this cheer on every alert overlay, whatever the rules made of
    /// it (`browser-source.md` §5.4.3).
    ShowCheer(String),
    /// Act on the review queue (§3.17).
    Review(Action),
    /// Set the refresh thresholds, in sats as typed: when paused, while
    /// accepting.
    SetRefresh(String, String),
    /// End the alert showing on every alert overlay, as `overlay skip`
    /// does on one: asked `asked`, from the tray or the window.
    SkipAlert {
        from_tray: bool,
        asked: Instant,
    },
    /// Set the word filter's words, as typed: one per line.
    SetBlockedWords(String),
    /// Pause, then quit once nothing's pending (refreshes, claims).
    QuitWhenDone,
    /// Work out paying this invoice, address or BIP 321 URI, with the
    /// amount as typed (sats; empty if the destination has one), for the
    /// streamer to confirm.
    QuoteSend {
        destination: String,
        amount: String,
    },
    /// Send the payment worked out.
    ConfirmSend,
    /// Put the Send screen's payment away: one worked out isn't sent.
    CancelSend,
    /// Send the recovery words, to show.
    ShowWords,
    /// Stop showing the recovery words.
    HideWords,
    /// The streamer says they saved the recovery words.
    BackedUp,
    /// Show the balance in this unit first, from now on.
    SetBalanceFirst(BalanceUnit),
    /// Publish `paused`, stop, and answer once stopped. A std channel, so
    /// the UI thread can wait on it with a timeout outside any Dioxus task
    /// (those stop while the window is hidden).
    Shutdown(std_mpsc::Sender<()>),
}

/// Called from the service thread once the service has stopped with an
/// error, so the window shows it even while hidden, when Dioxus runs no
/// tasks to apply the update. Set by the window once it exists; before
/// that, the window is still showing.
pub type OnFailure = Arc<OnceLock<Box<dyn Fn() + Send + Sync>>>;

/// What the service runs on.
pub struct Options {
    pub datadir: PathBuf,
    pub setup: Setup,
    /// The relays for a new endpoint: [`host::DEFAULT_RELAYS`] unless given
    /// (the regtest stack's).
    pub relays: Option<Vec<RelayUrl>>,
    /// Where the cheer page is, for the cheer link.
    pub spa_url: String,
    /// What quitting now would leave undone, kept current here for the
    /// tray's Quit.
    pub risk: Arc<Mutex<Risk>>,
    pub on_failure: OnFailure,
    /// Brings the window forward from the service thread, for what the
    /// streamer must see now (a Skip alert from the tray that skipped
    /// nothing); set once the window can be shown.
    pub on_attention: OnFailure,
}

/// Starts the service thread. The thread isn't joined: quitting waits for
/// [`Request::Shutdown`]'s answer instead, then exits the process.
pub fn start(
    options: Options,
) -> (
    mpsc::UnboundedSender<Request>,
    mpsc::UnboundedReceiver<Update>,
) {
    let (requests, request_receiver) = mpsc::unbounded_channel();
    let (update_sender, updates) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("service".to_owned())
        .spawn(move || {
            let failed = update_sender.clone();
            let mut requests = request_receiver;
            // A run on a runtime of its own: when a restore replaces the
            // wallet, dropping it closes everything that had the old one
            // open (the overlay, its ledger connections), and the next run
            // opens the restored one.
            loop {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_name("service-worker")
                    .thread_stack_size(SERVICE_STACK)
                    .enable_all()
                    .build()
                    .expect("failed to build the service runtime");
                let ran = runtime.block_on(run(&options, &mut requests, update_sender.clone()));
                match ran {
                    Ok(Next::Stop) => break,
                    Ok(Next::Again) => {
                        runtime.shutdown_timeout(STOP_TIMEOUT);
                        continue;
                    }
                    Err(error) => {
                        let _ = failed.send(Update::Stopped(Some(format!("{error:#}"))));
                        if let Some(on_failure) = options.on_failure.get() {
                            on_failure();
                        }
                        // Still answer a quit, so it needn't wait out its timeout.
                        runtime.block_on(async {
                            while let Some(request) = requests.recv().await {
                                if let Request::Shutdown(done) = request {
                                    let _ = done.send(());
                                }
                            }
                        });
                        break;
                    }
                }
            }
        })
        .expect("failed to start the service thread");
    (requests, updates)
}

/// What the service thread does after a [`run`].
enum Next {
    Stop,
    /// Run again: a restore replaced the wallet.
    Again,
}

/// Opens the wallet (creating it on first run, with no questions:
/// `cheerflow-wallet.md` §3.1.1) and starts the overlay, then runs the service in
/// sessions ([`session`]) until asked to stop: a change of relays ends one
/// and starts the next, while the wallet and the overlay (and OBS's
/// connections to it) stay up.
async fn run(
    options: &Options,
    requests: &mut mpsc::UnboundedReceiver<Request>,
    updates: mpsc::UnboundedSender<Update>,
) -> anyhow::Result<Next> {
    let _ = updates.send(Update::Opening);
    let mut retry = CREATE_RETRY;
    let opened = loop {
        match host::open(&options.datadir, &options.setup, true).await {
            Ok(opened) => {
                if retry != CREATE_RETRY {
                    let _ = updates.send(Update::Opening);
                }
                break opened;
            }
            Err(error) if error.downcast_ref::<NotCreated>().is_some() => {
                let _ = updates.send(Update::Unreachable(format!("{error:#}")));
                if !wait_to_retry(retry, requests, &options.on_attention, &updates).await {
                    return Ok(Next::Stop);
                }
                retry = (retry * 2).min(CREATE_RETRY_MAX);
            }
            Err(error) => return Err(error),
        }
    };
    // The live wallet's folder, not necessarily the data directory itself.
    let datadir = &opened.datadir.clone();
    let mut service = opened.service;
    let keys = opened.keys;
    let _ = updates.send(Update::Restored(
        service.ledger.user_value(RestoredAt)?.is_some(),
    ));
    let _ = updates.send(Update::Backups(backups_shown(datadir, &service.ledger)?));

    let settings = match service.ledger.endpoint_settings(endpoints::DEFAULT)? {
        Some(settings) => settings,
        None => {
            let relays = options.relays.clone().unwrap_or_else(host::default_relays);
            let settings = host::default_settings(relays);
            service.ledger.save_endpoint_settings(
                endpoints::DEFAULT,
                &settings,
                Timestamp::now(),
            )?;
            settings
        }
    };
    let _ = updates.send(Update::BackedUp(
        service.ledger.user_value(WordsSavedAt)?.is_some(),
    ));
    // One list for every session, so a change reaches the overlay's feed
    // and Streamlabs at once.
    let words = service.ledger.user_value(BlockedWords)?;
    let _ = updates.send(Update::BlockedWords(words.clone()));
    let blocked = filter::Blocked::new(words);
    let delivery_settings = delivery::Settings {
        currency: settings.currency,
        alert_age: ALERT_AGE,
        salt: keys.salt,
        blocked: blocked.clone(),
    };
    let store = Store::open(&datadir.join(LEDGER_FILE))?;
    create_alert(datadir, &mut service.ledger)?;
    let Overlays {
        feeder,
        overlay,
        mut events,
    } = host::start_overlay(datadir, DEFAULT_PORT, delivery_settings).await?;
    send_overlays(datadir, &overlay, &updates).await;
    send_widgets(datadir, &updates);

    let pool_size = opened.pool_size;
    let mut session = Session {
        service,
        keys,
        feeder: Some(feeder),
        pool_size,
        after: None,
        blocked: blocked.clone(),
    };
    loop {
        let ended = run_session(
            session,
            (options, datadir, &store, &overlay),
            &mut events,
            requests,
            &updates,
        )
        .await?;
        let restart = match ended {
            Ended::Stopped => return Ok(Next::Stop),
            Ended::Replaced => return Ok(Next::Again),
            Ended::Restart(restart) => restart,
        };
        let Restart {
            stopped,
            keys,
            relays,
            created_at,
        } = *restart;
        let mut service = stopped.service;
        // As the session left them (changed live, perhaps), with the new
        // relays. A relay dropped keeps its row: the endpoint is still
        // published there, for links that name it.
        let mut settings = service
            .ledger
            .endpoint_settings(endpoints::DEFAULT)?
            .context("no endpoint settings")?;
        settings.relays = relays;
        service
            .ledger
            .save_endpoint_settings(endpoints::DEFAULT, &settings, Timestamp::now())?;
        session = Session {
            service,
            keys,
            feeder: stopped.overlay,
            pool_size,
            after: Some(created_at),
            blocked: blocked.clone(),
        };
    }
}

/// Waits `delay` before the wallet is tried again. `false`: the window asked
/// to quit, which is answered, or is gone. Without a wallet there's nothing
/// to pause or wait for, and the window offers nothing else.
async fn wait_to_retry(
    delay: Duration,
    requests: &mut mpsc::UnboundedReceiver<Request>,
    attention: &OnFailure,
    updates: &mpsc::UnboundedSender<Update>,
) -> bool {
    let wait = tokio::time::sleep(delay);
    tokio::pin!(wait);
    loop {
        tokio::select! {
            () = &mut wait => return true,
            request = requests.recv() => match request {
                Some(Request::Shutdown(done)) => {
                    let _ = done.send(());
                    return false;
                }
                None => return false,
                Some(Request::SkipAlert { from_tray, .. }) => skipped(
                    Err("Cheerflow isn't running yet, so nothing was skipped.".to_owned()),
                    from_tray,
                    attention,
                    updates,
                ),
                Some(_) => {}
            },
        }
    }
}

/// What a session starts with.
struct Session {
    service: Service,
    keys: Derived,
    /// The overlay's feeder; `None` only if a session lost it.
    feeder: Option<Feeder>,
    pool_size: PoolSize,
    /// When the endpoint the last session published was created; its
    /// next version must be newer.
    after: Option<Timestamp>,
    /// The word filter's words, shared with the overlay's feed.
    blocked: filter::Blocked,
}

/// How a session ended.
enum Ended {
    /// Quit, or the window closed: the wallet's daemon is stopped.
    Stopped,
    /// To start again on other relays.
    Restart(Box<Restart>),
    /// A restore replaced the wallet: everything starts again.
    Replaced,
}

/// What the next session starts from.
struct Restart {
    stopped: run::Stopped,
    keys: Derived,
    relays: Vec<RelayUrl>,
    /// When the last endpoint version was created.
    created_at: Timestamp,
}

/// Publishes the endpoint from the saved settings and runs the loop with
/// it until it ends.
async fn run_session(
    session: Session,
    (options, datadir, store, overlay): (&Options, &Path, &Store, &Overlay),
    events: &mut mpsc::Receiver<OverlayEvent>,
    requests: &mut mpsc::UnboundedReceiver<Request>,
    updates: &mpsc::UnboundedSender<Update>,
) -> anyhow::Result<Ended> {
    let Session {
        mut service,
        keys,
        feeder,
        pool_size,
        after,
        blocked,
    } = session;
    let settings = service
        .ledger
        .endpoint_settings(endpoints::DEFAULT)?
        .context("no endpoint settings")?;
    let identity = keys.identity.clone();
    let name = Name {
        name: profile::effective_name(&settings.name, &identity.public_key()),
        derived: settings.name.trim().is_empty(),
    };
    let _ = updates.send(Update::Name(name.clone()));
    let _ = updates.send(Update::Settings(Form::from_settings(&settings)));
    let thresholds = Thresholds::read(&service.ledger)?;
    let _ = updates.send(Update::Thresholds(thresholds));
    let _ = updates.send(Update::StreamSettings(StreamSettings {
        follow_obs: service.ledger.user_value(SessionsFollowObs)?,
        accept_on_start: service.ledger.user_value(AcceptOnStreamStart)?,
    }));
    let _ = updates.send(Update::BalanceFirst(
        service.ledger.user_value(BalanceFirst)?,
    ));
    options.risk.lock().unwrap().lower = thresholds.on_pause;
    let _ = updates.send(Update::Relays(
        settings
            .relays
            .iter()
            .map(|relay| relay.to_string())
            .collect(),
    ));
    let account = Account::load(datadir)?;
    let streamlabs = account.is_some();
    let published =
        host::publish_endpoint(&mut service, &keys, &settings, streamlabs, after).await?;
    for rejected in &published.rejected {
        let _ = updates.send(Update::Notice(format!(
            "{} didn't take the cheer link: {}",
            rejected.relay, rejected.reason
        )));
    }
    let _ = updates.send(Update::Started {
        link: host::cheer_link(&options.spa_url, &published.naddr),
    });
    spawn_profile(
        identity,
        name.name.clone(),
        settings.relays.clone(),
        updates.clone(),
    );

    let now = Timestamp::now();
    let pipeline_settings = pipeline::Settings {
        streamer: name.name,
        ..pipeline::Settings::default()
    };
    let mut pipeline = Pipeline::new(keys.service.clone(), pipeline_settings, now);
    pipeline.add_endpoint(&published.event)?;
    let rates = Oracle::new(Http::new()?, Source::native_defaults(), Timing::default());
    let delivery_settings = delivery::Settings {
        currency: settings.currency,
        alert_age: ALERT_AGE,
        salt: keys.salt,
        blocked,
    };
    let parts = Parts {
        service,
        keys,
        settings,
        streamlabs,
        created_at: published.endpoint.created_at,
        pipeline,
        rates,
        pool_size,
        feeder,
        store,
        overlay,
        risk: options.risk.clone(),
        attention: options.on_attention.clone(),
        datadir: datadir.to_owned(),
        base: options.datadir.clone(),
        setup: options.setup.clone(),
        late_answers: published.late,
    };
    match account {
        Some(account) => {
            let sink = Streamlabs::new(
                streamlabs::Http::new()?,
                account,
                Some(datadir.join(streamlabs::ACCOUNT_FILE)),
            );
            let delivery = Delivery {
                sink,
                settings: delivery_settings,
            };
            run_loop(parts, delivery, events, requests, updates).await
        }
        None => {
            let delivery = Delivery {
                sink: Arc::new(MockSink::new()),
                settings: delivery_settings,
            };
            run_loop(parts, delivery, events, requests, updates).await
        }
    }
}

/// What the loop runs with, besides its sink.
struct Parts<'a> {
    service: Service,
    keys: Derived,
    /// The default endpoint's settings, as published.
    settings: EndpointSettings,
    /// Whether donations go to Streamlabs, whose limits then apply.
    streamlabs: bool,
    /// When the published endpoint was created, for its renewal.
    created_at: Timestamp,
    pipeline: Pipeline,
    rates: Oracle<Http>,
    pool_size: PoolSize,
    feeder: Option<Feeder>,
    store: &'a Store,
    overlay: &'a Overlay,
    risk: Arc<Mutex<Risk>>,
    /// Brings the window forward (`Options::on_attention`).
    attention: OnFailure,
    /// The live wallet's folder.
    datadir: PathBuf,
    /// The data directory, which restores are made beside.
    base: PathBuf,
    setup: Setup,
    /// The slower relays' answers to the endpoint published at start.
    late_answers: mpsc::UnboundedReceiver<host::LateAnswer>,
}

/// The endpoint as the streamer has set it, and its renewal.
struct Current {
    keys: Derived,
    settings: EndpointSettings,
    streamlabs: bool,
    /// When the endpoint published last was created.
    created_at: Timestamp,
    renewal: tokio::task::JoinHandle<()>,
}

/// Why the loop is stopping.
enum Exit {
    /// The loop ended by itself (failed, or its commands closed).
    Ended(Result<anyhow::Result<run::Stopped>, tokio::task::JoinError>),
    /// Quit, answered on the channel once stopped; `None`: the window is
    /// gone.
    Quit(Option<std_mpsc::Sender<()>>),
    /// The streamer changed the relays.
    Restart(Vec<RelayUrl>),
    /// Quit asked to wait until nothing was pending, and nothing is.
    QuitDone,
    /// A restore is prepared in this folder, to put in place of this
    /// wallet.
    Replace(PathBuf),
}

/// Runs the loop, passing the window's requests on and its reports back,
/// until asked to stop or restart, or the loop fails.
async fn run_loop<S: Sink + Send + Sync + 'static>(
    parts: Parts<'_>,
    delivery: Delivery<S>,
    events: &mut mpsc::Receiver<OverlayEvent>,
    requests: &mut mpsc::UnboundedReceiver<Request>,
    updates: &mpsc::UnboundedSender<Update>,
) -> anyhow::Result<Ended> {
    let blocked = delivery.settings.blocked.clone();
    let Running {
        commands,
        mut reports,
        task: mut running,
    } = {
        // Backups need the ledger's record of them; without it, the loop runs
        // without backups and says why.
        let backups = Backups::new(
            &parts.datadir,
            BackupKey::new(parts.keys.backup),
            parts.setup.network,
            &parts.service.ledger,
        );
        if let Err(error) = &backups {
            let _ = updates.send(Update::Notice(format!(
                "Backups are off until Cheerflow restarts: {error:#}"
            )));
        }
        host::spawn(
            parts.service,
            parts.keys.service.clone(),
            parts.pipeline,
            parts.rates,
            delivery,
            parts.feeder,
            parts.pool_size,
            backups.ok(),
        )
    };
    host::forward_late(parts.late_answers, commands.clone());
    let renew = host::signer(&parts.keys, &parts.settings, parts.streamlabs);
    let mut current = Current {
        renewal: host::spawn_renewal(commands.clone(), parts.created_at, renew),
        keys: parts.keys,
        settings: parts.settings,
        streamlabs: parts.streamlabs,
        created_at: parts.created_at,
    };
    let (store, overlay) = (parts.store, parts.overlay);
    let datadir = parts.datadir;
    let base = parts.base;
    let setup = parts.setup;
    let risk = parts.risk;
    let attention = parts.attention;
    // A restore being prepared, and one prepared whose recovery was
    // incomplete, waiting for the streamer.
    let mut preparing: Option<Preparing> = None;
    let mut prepared: Option<Prepared> = None;
    // A payment out being worked out, worked out and waiting for the
    // streamer, and being sent: beside the loop, so a slow Lightning
    // payment holds nothing up.
    let mut quoting: Option<JoinHandle<anyhow::Result<send::Quote>>> = None;
    let mut quote: Option<send::Quote> = None;
    let mut sending: Option<JoinHandle<(send::Quote, anyhow::Result<send::Sent>)>> = None;
    let mut quit_when_done = false;
    send_cheers(store, updates);
    send_review(&commands, updates).await;
    let mut accepting = false;
    let mut balance = tokio::time::interval(BALANCE_INTERVAL);

    let exit = loop {
        tokio::select! {
            finished = &mut running => break Exit::Ended(finished),
            quoted = joined(&mut quoting) => {
                quoting = None;
                let _ = updates.send(Update::Send(Some(match quoted {
                    Ok(Ok(worked_out)) => {
                        let shown = Sending::Quoted(send_quote(&worked_out));
                        quote = Some(worked_out);
                        shown
                    }
                    Ok(Err(error)) => Sending::Failed(format!("{error:#}")),
                    Err(error) => Sending::Failed(format!("{error}")),
                })));
            }
            sent = joined(&mut sending) => {
                sending = None;
                risk.lock().unwrap().sending = 0;
                let shown = match sent {
                    Ok((quote, result)) => {
                        let shown = match &result {
                            Ok(sent) => Sending::Sent {
                                quote: send_quote(&quote),
                                reference: sent.reference.clone(),
                            },
                            Err(error) => Sending::Failed(format!("Not sent: {error:#}")),
                        };
                        let result = result.map_err(|error| format!("{error:#}"));
                        let _ = commands.send(Command::Sent(SendLog { quote, result })).await;
                        shown
                    }
                    Err(error) => Sending::Failed(format!("The payment's task failed ({error}); check the balance and the activity before trying again.")),
                };
                let _ = updates.send(Update::Send(Some(shown)));
                send_balance(&commands, updates, &risk).await;
            }
            Some(report) = reports.recv() => {
                if let Report::Status { accepting: now, .. } = &report {
                    accepting = *now;
                }
                if let Report::OutOfRound { waiting, refreshing } = &report {
                    let mut risk = risk.lock().unwrap();
                    risk.waiting = *waiting;
                    risk.refreshing = *refreshing;
                }
                for update in state::from_report(&report) {
                    let _ = updates.send(update);
                }
                let (balance, cheers) = state::refreshes(&report);
                if balance {
                    send_balance(&commands, updates, &risk).await;
                }
                if cheers {
                    send_cheers(store, updates);
                }
                if matches!(report, Report::Review(_)) {
                    send_review(&commands, updates).await;
                }
            }
            result = finished(&mut preparing) => {
                preparing = None;
                match result {
                    Ok(done) if done.recovery.complete() => break Exit::Replace(done.dir),
                    Ok(done) => {
                        let _ = updates.send(Update::Restore(incomplete(&done)));
                        prepared = Some(done);
                    }
                    Err(why) => {
                        let _ = updates.send(Update::Restore(Restore::Failed(why)));
                    }
                }
            }
            Some(event) = events.recv() => {
                if let OverlayEvent::Streaming { started, .. } = &event {
                    let command = if *started {
                        StreamCommand::ObsStarted
                    } else {
                        StreamCommand::ObsStopped
                    };
                    commands.send(Command::Stream(command)).await?;
                }
                if let Some(notice) = state::from_overlay(&event) {
                    let _ = updates.send(Update::Notice(notice));
                }
            }
            _ = balance.tick() => {
                send_balance(&commands, updates, &risk).await;
                // Whether OBS has each overlay open changes too, and credits
                // join the queue after an hour waiting for a rate.
                send_overlays(&datadir, overlay, updates).await;
                send_review(&commands, updates).await;
            }
            request = requests.recv() => match request {
                Some(Request::Accept) => {
                    commands.send(Command::Accept).await?;
                    // Whether OBS shows the alert box matters from now on.
                    send_overlays(&datadir, overlay, updates).await;
                }
                Some(Request::Pause) => commands.send(Command::Pause).await?,
                Some(Request::ApplySettings(form)) => {
                    apply_form(form, &mut current, &commands, updates).await;
                }
                Some(Request::SetRelays(text)) => {
                    let failed = |why: String| {
                        let _ = updates.send(Update::RelaysSaving(Saving::Failed(why)));
                    };
                    match settings::parse_relays(&text) {
                        Err(why) => failed(why),
                        Ok(relays) if relays == current.settings.relays => {
                            failed("Those are the relays in use.".to_owned())
                        }
                        // A restart while accepting would drop requests
                        // unannounced; paused, payers already know.
                        Ok(_) if accepting => failed(
                            "Pause cheers first: changing relays restarts the service.".to_owned(),
                        ),
                        Ok(relays) => {
                            let _ = updates.send(Update::RelaysSaving(Saving::InProgress));
                            break Exit::Restart(relays);
                        }
                    }
                }
                Some(Request::AddOverlay(widget)) => {
                    match add_overlay(&datadir, &widget) {
                        Ok(_) => send_overlays(&datadir, overlay, updates).await,
                        Err(error) => {
                            let _ = updates.send(Update::Notice(format!(
                                "Couldn't add the overlay: {error:#}"
                            )));
                        }
                    }
                }
                Some(Request::RemoveOverlay(id)) => {
                    if let Err(error) = Instances::new(&datadir).remove(&id) {
                        let _ = updates.send(Update::Notice(format!(
                            "Couldn't remove the overlay: {error:#}"
                        )));
                    }
                    send_overlays(&datadir, overlay, updates).await;
                }
                Some(Request::OverlaySettings(id)) => {
                    let _ = updates.send(match overlay.settings_url(&id) {
                        Ok(url) => Update::Open(url),
                        Err(error) => Update::OverlayNote {
                            id,
                            note: format!("Couldn't open its settings: {error:#}"),
                        },
                    });
                }
                Some(Request::TestAlert(id)) => {
                    let note = match overlay.test_alert(&id, serde_json::json!({})).await {
                        Ok(()) => "Test alert sent.".to_owned(),
                        Err(error) => format!("Couldn't send a test alert: {error:#}"),
                    };
                    let _ = updates.send(Update::OverlayNote { id, note });
                }
                Some(Request::ShowCheer(id)) => {
                    let notice = match overlay.show_everywhere(&id).await {
                        Ok(0) => "No alert overlay to show it on: add an alert box under Overlays for OBS.".to_owned(),
                        Ok(1) => "Showing it on your alert overlay.".to_owned(),
                        Ok(n) => format!("Showing it on your {n} alert overlays."),
                        Err(error) => format!("Couldn't show the cheer: {error:#}"),
                    };
                    let _ = updates.send(Update::Notice(notice));
                }
                Some(Request::Review(action)) => review(action, &commands, updates).await,
                Some(Request::SetRefresh(on_pause, while_accepting)) => {
                    let saved = match settings::parse_thresholds(&on_pause, &while_accepting) {
                        Err(why) => Err(why),
                        Ok(thresholds) => async {
                            run::set_user_value(&commands, RefreshOnPause, thresholds.on_pause).await?;
                            run::set_user_value(&commands, RefreshWhileAccepting, thresholds.while_accepting).await?;
                            anyhow::Ok(thresholds)
                        }
                        .await
                        .map_err(|error| format!("{error:#}")),
                    };
                    match saved {
                        Ok(thresholds) => {
                            risk.lock().unwrap().lower = thresholds.on_pause;
                            let _ = updates.send(Update::Thresholds(thresholds));
                            let _ = updates.send(Update::RefreshSaving(Saving::Saved { unreached: Vec::new() }));
                        }
                        Err(why) => {
                            let _ = updates.send(Update::RefreshSaving(Saving::Failed(why)));
                        }
                    }
                }
                Some(Request::SkipAlert { from_tray, asked }) => {
                    let said = if asked.elapsed() > SKIP_STALE {
                        Err("Cheerflow was still starting, so nothing was skipped. Skip again if an alert is showing.".to_owned())
                    } else {
                        match overlay.skip_everywhere().await {
                            Ok(0) => Err("No alert overlay to skip: add an alert box under Overlays for OBS.".to_owned()),
                            Ok(1) => Ok("Skipped on your alert overlay.".to_owned()),
                            Ok(n) => Ok(format!("Skipped on your {n} alert overlays.")),
                            Err(error) => Err(format!("Couldn't skip: {error:#}")),
                        }
                    };
                    skipped(said, from_tray, &attention, updates);
                }
                Some(Request::SetBlockedWords(text)) => {
                    let words = filter::parse(&text);
                    match run::set_user_value(&commands, BlockedWords, words.clone()).await {
                        Ok(()) => {
                            blocked.set(words.clone());
                            let _ = updates.send(Update::BlockedWords(words));
                            let _ = updates.send(Update::BlockedSaving(Saving::Saved { unreached: Vec::new() }));
                        }
                        Err(error) => {
                            let _ = updates.send(Update::BlockedSaving(Saving::Failed(format!("{error:#}"))));
                        }
                    }
                }
                Some(Request::QuitWhenDone) => {
                    // The end of a stream: pausing also starts a refresh.
                    commands.send(Command::Pause).await?;
                    quit_when_done = true;
                }
                Some(Request::ShowWords) => match wallet::mnemonic(&datadir) {
                    Ok(mnemonic) => {
                        let words = mnemonic.to_string().split(' ').map(str::to_owned).collect();
                        let _ = updates.send(Update::Words(Some(words)));
                    }
                    Err(error) => {
                        let _ = updates.send(Update::Notice(format!(
                            "Couldn't read the recovery words: {error:#}"
                        )));
                    }
                },
                Some(Request::HideWords) => {
                    let _ = updates.send(Update::Words(None));
                }
                Some(Request::BackedUp) => {
                    let saved =
                        run::set_user_value(&commands, WordsSavedAt, Some(Timestamp::now())).await;
                    let _ = updates.send(match saved {
                        Ok(()) => Update::BackedUp(true),
                        Err(error) => Update::Notice(format!("Couldn't save that: {error:#}")),
                    });
                }
                Some(Request::SetBalanceFirst(unit)) => {
                    let saved = run::set_user_value(&commands, BalanceFirst, unit).await;
                    let _ = updates.send(match saved {
                        Ok(()) => Update::BalanceFirst(unit),
                        Err(error) => Update::Notice(format!("Couldn't save that: {error:#}")),
                    });
                }
                Some(Request::QuoteSend { destination, amount }) if sending.is_none() => {
                    quote = None;
                    if let Some(task) = quoting.take() {
                        task.abort();
                    }
                    match send::parse_sats(&amount) {
                        Ok(amount) => match send::wallet(&commands).await {
                            Ok(wallet) => {
                                let _ = updates.send(Update::Send(Some(Sending::Quoting)));
                                quoting = Some(tokio::spawn(async move {
                                    send::quote(&wallet, &destination, amount).await
                                }));
                            }
                            Err(error) => {
                                let _ = updates.send(Update::Send(Some(Sending::Failed(format!("{error:#}")))));
                            }
                        },
                        Err(error) => {
                            let _ = updates.send(Update::Send(Some(Sending::Failed(format!("{error:#}")))));
                        }
                    }
                }
                // One is being sent.
                Some(Request::QuoteSend { .. }) => {}
                Some(Request::ConfirmSend) => {
                    if let (Some(confirmed), None) = (quote.take(), &sending) {
                        match send::wallet(&commands).await {
                            Ok(wallet) => {
                                risk.lock().unwrap().sending = confirmed.total;
                                let _ = updates.send(Update::Send(Some(Sending::InProgress(send_quote(&confirmed)))));
                                sending = Some(tokio::spawn(async move {
                                    let result = send::send(&wallet, &confirmed).await;
                                    (confirmed, result)
                                }));
                            }
                            Err(error) => {
                                let _ = updates.send(Update::Send(Some(Sending::Failed(format!("{error:#}")))));
                            }
                        }
                    }
                }
                Some(Request::CancelSend) => {
                    quote = None;
                    if let Some(task) = quoting.take() {
                        task.abort();
                    }
                    if sending.is_none() {
                        let _ = updates.send(Update::Send(None));
                    }
                }
                // A restore starts everything again, which would stop a
                // payment halfway.
                Some(Request::Restore { .. }) if sending.is_some() => {
                    let _ = updates.send(Update::Restore(Restore::Failed(
                        "A payment is still being sent; restore once it's done.".to_owned(),
                    )));
                }
                Some(Request::Restore { words, file }) if preparing.is_none() => {
                    prepared = None;
                    let refused = |why: String| Update::Restore(Restore::Failed(format!(
                        "A restore can only replace a wallet that has never received anything, and this one {why}. Nothing was changed."
                    )));
                    match ask_replaceable(&commands).await {
                        Ok(Ok(())) => {
                            let _ = updates.send(Update::Restore(Restore::InProgress));
                            preparing = Some(Box::pin(prepare(base.clone(), setup.clone(), words, file)));
                        }
                        Ok(Err(why)) => {
                            let _ = updates.send(refused(why));
                        }
                        Err(error) => {
                            let _ = updates.send(Update::Restore(Restore::Failed(format!("{error:#}"))));
                        }
                    }
                }
                // Already preparing one.
                Some(Request::Restore { .. }) => {}
                Some(Request::RestoreAnyway) => {
                    if let Some(done) = prepared.take() {
                        break Exit::Replace(done.dir);
                    }
                }
                Some(Request::SetBackupFolder(folder)) => {
                    let set = match &folder {
                        Some(folder) => usable_folder(folder),
                        None => Ok(()),
                    };
                    let set = match set {
                        Ok(()) => run::set_user_value(&commands, BackupFolder, folder.clone())
                            .await
                            .map_err(|error| format!("{error:#}")),
                        Err(why) => Err(why),
                    };
                    let _ = updates.send(match set {
                        Ok(()) => {
                            let _ = updates.send(Update::BackupFolder(
                                folder.as_ref().map(|f| f.display().to_string()),
                            ));
                            Update::BackupNote(match folder {
                                Some(_) => "Saved: the next backup goes there too, within 5 minutes.".to_owned(),
                                None => "Saved: backups go only to this computer's folder.".to_owned(),
                            })
                        }
                        Err(why) => Update::BackupNote(format!("Not saved: {why}")),
                    });
                }
                Some(Request::Stream(command)) => commands.send(Command::Stream(command)).await?,
                Some(Request::SetStreamSettings(settings)) => {
                    let saved = async {
                        run::set_user_value(&commands, SessionsFollowObs, settings.follow_obs).await?;
                        run::set_user_value(&commands, AcceptOnStreamStart, settings.accept_on_start).await
                    }
                    .await;
                    let _ = updates.send(match saved {
                        Ok(()) => Update::StreamSettings(settings),
                        Err(error) => Update::Notice(format!("Couldn't save that: {error:#}")),
                    });
                }
                Some(Request::RestoreNoted) => {
                    let saved = run::set_user_value(&commands, RestoredAt, None).await;
                    let _ = updates.send(match saved {
                        Ok(()) => Update::Restored(false),
                        Err(error) => Update::Notice(format!("Couldn't save that: {error:#}")),
                    });
                }
                Some(Request::Shutdown(done)) => break Exit::Quit(Some(done)),
                // The window is gone.
                None => break Exit::Quit(None),
            },
        }
        if quit_when_done && risk.lock().unwrap().clear() {
            break Exit::QuitDone;
        }
    };
    current.renewal.abort();
    // Nobody waits on the window's side: once stopped, this thread exits
    // the process.
    let exit_process = matches!(exit, Exit::QuitDone);
    let replace = match &exit {
        Exit::Replace(dir) => Some(dir.clone()),
        _ => None,
    };
    let finished = match &exit {
        Exit::Ended(_) => None,
        Exit::Quit(_) | Exit::Restart(_) | Exit::QuitDone | Exit::Replace(_) => {
            let _ = commands.send(Command::Shutdown).await;
            Some(tokio::time::timeout(STOP_TIMEOUT, &mut running).await)
        }
    };
    let finished = match (exit, finished) {
        (Exit::Ended(finished), _) => (finished, None, None),
        (Exit::Quit(done), Some(Ok(finished))) => (finished, done, None),
        (Exit::QuitDone, Some(Ok(finished))) => (finished, None, None),
        (Exit::QuitDone, _) => anyhow::bail!("the service didn't stop in time"),
        (Exit::Replace(_), Some(Ok(finished))) => (finished, None, None),
        (Exit::Replace(_), _) => anyhow::bail!("the service didn't stop in time to restore"),
        (Exit::Restart(relays), Some(Ok(finished))) => (finished, None, Some(relays)),
        (Exit::Quit(done), _) => {
            if let Some(done) = done {
                let _ = done.send(());
            }
            anyhow::bail!("the service didn't stop in time");
        }
        (Exit::Restart(_), _) => anyhow::bail!("the service didn't stop in time to restart"),
    };
    // What the loop reported as it stopped, such as its last `paused`.
    while let Ok(report) = reports.try_recv() {
        for update in state::from_report(&report) {
            let _ = updates.send(update);
        }
    }
    let (finished, done, restart) = finished;
    let stopped = match finished? {
        Ok(stopped) => stopped,
        Err(error) => {
            if let Some(done) = done {
                let _ = done.send(());
            }
            return Err(error);
        }
    };
    if let Some(prepared) = replace {
        return replace_wallet(stopped, &base, &prepared, updates).await;
    }
    if let Some(relays) = restart {
        let _ = updates.send(Update::Restarting);
        return Ok(Ended::Restart(Box::new(Restart {
            stopped,
            keys: current.keys,
            relays,
            created_at: current.created_at,
        })));
    }
    let result = stopped.service.wallet.stop_daemon_wait().await;
    if result.is_ok() {
        let _ = updates.send(Update::Stopped(None));
    }
    if let Some(done) = done {
        let _ = done.send(());
    }
    if exit_process {
        crate::log("Nothing pending any more; quitting");
        std::process::exit(0);
    }
    result.map(|()| Ended::Stopped)
}

/// A task's result once it's done; never, if there's none.
/// Says what Skip alert did. Skipping nothing is also put in Activity, and
/// brings the window forward if asked from the tray, where the streamer
/// would otherwise think it skipped.
fn skipped(
    said: Result<String, String>,
    from_tray: bool,
    attention: &OnFailure,
    updates: &mpsc::UnboundedSender<Update>,
) {
    if let Err(why) = &said {
        let _ = updates.send(Update::Notice(why.clone()));
    }
    let failed = said.is_err();
    let _ = updates.send(Update::Skipped(said));
    if failed
        && from_tray
        && let Some(show) = attention.get()
    {
        show();
    }
}

async fn joined<T>(task: &mut Option<JoinHandle<T>>) -> Result<T, tokio::task::JoinError> {
    match task {
        Some(task) => task.await,
        None => std::future::pending().await,
    }
}

/// A payment worked out, as the Send screen shows it.
fn send_quote(quote: &send::Quote) -> SendQuote {
    SendQuote {
        kind: quote.kind.to_string(),
        destination: quote.destination.clone(),
        amount: quote.amount,
        fee: quote.fee,
        total: quote.total,
        note: quote.note.clone(),
    }
}

/// A restore being prepared ([`prepare`]). Not `Send` (it holds the
/// restored ledger across awaits), so it's polled on the loop's own task.
type Preparing = Pin<Box<dyn Future<Output = Result<Prepared, String>>>>;

/// The restore being prepared, once it's done; never, if none is.
async fn finished(preparing: &mut Option<Preparing>) -> Result<Prepared, String> {
    match preparing {
        Some(preparing) => preparing.await,
        None => std::future::pending().await,
    }
}

/// Prepares a restore for the data directory `base` (`restore-proposal.md`
/// §2, steps 1–5), or says why it failed, for the streamer.
async fn prepare(
    base: PathBuf,
    setup: Setup,
    words: String,
    file: PathBuf,
) -> Result<Prepared, String> {
    let mnemonic = restore::parse_words(&words).map_err(|error| error.to_string())?;
    restore::prepare(&base, &setup, &mnemonic, &file)
        .await
        .map_err(|error| error.to_string())
}

fn incomplete(prepared: &Prepared) -> Restore {
    let recovery = &prepared.recovery;
    // Undecided ones are missing only once the recovery is done; given up
    // on, they are either way.
    let (undecided_sats, undecided) = if recovery.in_progress {
        (0, 0)
    } else {
        (recovery.failed_sats, recovery.failed)
    };
    Restore::Incomplete {
        failed_sats: undecided_sats + recovery.abandoned_sats,
        failed: undecided + recovery.abandoned,
        foreign: recovery.foreign,
    }
}

/// Makes the restore prepared in `prepared` the live wallet in place of the
/// stopped one, if that still has never received anything
/// (`restore-proposal.md` §2a). Either way, everything then starts again:
/// on the restored wallet, or the same one.
async fn replace_wallet(
    stopped: run::Stopped,
    base: &Path,
    prepared: &Path,
    updates: &mpsc::UnboundedSender<Update>,
) -> anyhow::Result<Ended> {
    let _ = updates.send(Update::Opening);
    stopped.service.wallet.stop_daemon_wait().await?;
    // Again, now that nothing can arrive: a cheer may have come during the
    // restore.
    let restore = match restore::check_replaceable(&stopped.service).await? {
        Ok(replaceable) => {
            drop(stopped);
            match restore::install(base, prepared, Some(replaceable)) {
                Ok(installed) => Restore::Done {
                    replaced: installed.replaced.map(|dir| dir.display().to_string()),
                },
                Err(error) => Restore::Failed(format!("{error:#}")),
            }
        }
        Err(why) => Restore::Failed(format!(
            "This wallet can't be replaced any more: {why}. Nothing was changed."
        )),
    };
    let _ = updates.send(Update::Restore(restore));
    Ok(Ended::Replaced)
}

async fn ask_replaceable(commands: &mpsc::Sender<Command>) -> anyhow::Result<Result<(), String>> {
    let (reply, answer) = oneshot::channel();
    commands
        .send(Command::Replaceable(reply))
        .await
        .map_err(|_| anyhow::anyhow!("the service has stopped"))?;
    answer
        .await
        .map_err(|_| anyhow::anyhow!("the service has stopped"))?
}

/// The backups as the window shows them, from the ledger.
fn backups_shown(datadir: &Path, ledger: &Ledger) -> anyhow::Result<state::Backups> {
    let status = ledger.backup_status()?;
    Ok(state::Backups {
        last_ok: status.last_ok.map(|(at, _)| Timestamp::from_secs(at)),
        failed: status.last_attempt.and_then(|(_, error)| error),
        local: datadir.join(backups::FOLDER).display().to_string(),
        second: ledger
            .user_value(BackupFolder)?
            .map(|folder| folder.display().to_string()),
    })
}

/// Whether backups can be written to `folder`, or why not, for the
/// streamer.
fn usable_folder(folder: &Path) -> Result<(), String> {
    if !folder.is_absolute() || !folder.is_dir() {
        return Err(format!("{} isn't a folder.", folder.display()));
    }
    let probe = folder.join(".cheerflow-write-test");
    std::fs::write(&probe, b"")
        .and_then(|()| std::fs::remove_file(&probe))
        .map_err(|error| format!("Cheerflow can't write to {}: {error}.", folder.display()))
}

/// Creates the alert box on first run, unless overlays were already set up
/// (with `cheerflow overlay`), and never again, so removing it sticks
/// (`cheerflow-wallet.md` §3.1.1).
fn create_alert(datadir: &Path, ledger: &mut Ledger) -> anyhow::Result<()> {
    if ledger.user_value(AlertCreatedAt)?.is_some() {
        return Ok(());
    }
    let instances = Instances::new(datadir);
    if instances.list()?.is_empty() {
        let manifest = widgets::manifest(ALERT_WIDGET)?.context("no built-in alert box")?;
        // Its alert queue starts now, so cheers before OBS opens it still
        // alert.
        instances.create(&manifest.id, &manifest.name, manifest.defaults.clone())?;
    }
    ledger.set_user_value(AlertCreatedAt, Some(Timestamp::now()))
}

/// The overlay instances, with their links for OBS and whether OBS has
/// them open.
async fn send_overlays(datadir: &Path, overlay: &Overlay, updates: &mpsc::UnboundedSender<Update>) {
    let registry = Registry::new(datadir);
    let listed = match overlay.summary().await {
        Ok(summaries) => summaries
            .into_iter()
            .map(|summary| {
                let manifest = registry.manifest(&summary.instance.widget)?;
                let size = manifest.as_ref().and_then(|m| m.size);
                let instance = summary.instance;
                Ok(state::Overlay {
                    drag_url: overlay.drag_url(&instance, size),
                    url: summary.url,
                    widget: manifest.map_or(instance.widget.clone(), |m| m.name),
                    alerts: summary.alerts,
                    pages: summary.pages,
                    id: instance.id,
                    name: instance.name,
                    size,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>(),
        Err(error) => Err(error),
    };
    let _ = updates.send(match listed {
        Ok(overlays) => Update::Overlays(overlays),
        Err(error) => Update::Notice(format!("Couldn't list the overlays: {error:#}")),
    });
}

/// The widget types overlays can be made from.
fn send_widgets(datadir: &Path, updates: &mpsc::UnboundedSender<Update>) {
    let _ = updates.send(match Registry::new(datadir).list() {
        Ok(manifests) => Update::Widgets(
            manifests
                .into_iter()
                .map(|m| state::Widget {
                    id: m.id,
                    name: m.name,
                })
                .collect(),
        ),
        Err(error) => Update::Notice(format!("Couldn't list the widget types: {error:#}")),
    });
}

/// Adds an overlay of `widget` with its default settings, named after it.
/// Its alert queue starts now, so cheers before OBS opens it still alert.
fn add_overlay(datadir: &Path, widget: &str) -> anyhow::Result<Instance> {
    let manifest = Registry::new(datadir)
        .manifest(widget)?
        .with_context(|| format!("no widget type {widget}"))?;
    Instances::new(datadir).create(&manifest.id, &manifest.name, manifest.defaults.clone())
}

/// Publishes the profile named `name` in the background, telling the
/// streamer if that fails (it's tried again at the next start).
fn spawn_profile(
    identity: Keys,
    name: String,
    relays: Vec<RelayUrl>,
    updates: mpsc::UnboundedSender<Update>,
) {
    tokio::spawn(async move {
        if let Err(error) = profile::publish(&identity, &name, &relays).await {
            let _ = updates.send(Update::Notice(format!(
                "Couldn't publish your profile, so your cheer page may not show your name: {error:#}"
            )));
        }
    });
}

/// Applies the settings form: checked, then published, saved and used
/// through the loop ([`Command::ApplySettings`]); the renewal follows the
/// new settings, and a changed name republishes the profile.
async fn apply_form(
    form: Form,
    current: &mut Current,
    commands: &mpsc::Sender<Command>,
    updates: &mpsc::UnboundedSender<Update>,
) {
    let _ = updates.send(Update::Saving(Saving::InProgress));
    let failed = |why: String| {
        let _ = updates.send(Update::Saving(Saving::Failed(why)));
    };
    let new = match form.apply(&current.settings) {
        Ok(new) => new,
        Err(why) => return failed(why),
    };
    // A currency nobody prices would leave every cheer in it unpriced.
    if let Some(currency) = new.currency
        && new.currency != current.settings.currency
        && !has_rate(currency).await
    {
        return failed(format!(
            "Cheerflow couldn't get a bitcoin price in {} from its rate sources, so it couldn't price cheers in it. Try again later, or choose another currency.",
            currency.code()
        ));
    }
    let now = host::next_created_at(Some(current.created_at), Timestamp::now());
    let sign = host::signer(&current.keys, &new, current.streamlabs);
    let endpoint = match sign(now) {
        Ok(endpoint) => endpoint,
        Err(error) => return failed(format!("Couldn't sign the new settings: {error:#}")),
    };
    let identity = current.keys.identity.public_key();
    let streamer = profile::effective_name(&new.name, &identity);
    let (reply, answer) = oneshot::channel();
    let command = Command::ApplySettings(
        Box::new(NewSettings {
            settings: new.clone(),
            endpoint,
            streamer: streamer.clone(),
        }),
        reply,
    );
    if commands.send(command).await.is_err() {
        return failed("The service has stopped.".to_owned());
    }
    let unreached = match answer.await {
        Ok(Ok(rejected)) => rejected.into_iter().map(|r| r.relay.to_string()).collect(),
        Ok(Err(error)) => return failed(format!("Couldn't publish the new settings: {error:#}")),
        Err(_) => return failed("The service has stopped.".to_owned()),
    };

    current.renewal.abort();
    current.renewal = host::spawn_renewal(commands.clone(), now, sign);
    current.created_at = now;
    if new.name != current.settings.name {
        let _ = updates.send(Update::Name(Name {
            name: streamer.clone(),
            derived: new.name.is_empty(),
        }));
        spawn_profile(
            current.keys.identity.clone(),
            streamer,
            new.relays.clone(),
            updates.clone(),
        );
    }
    let _ = updates.send(Update::Settings(Form::from_settings(&new)));
    let _ = updates.send(Update::Saving(Saving::Saved { unreached }));
    current.settings = new;
}

/// Whether the rate sources price `currency` now.
async fn has_rate(currency: Currency) -> bool {
    let Ok(http) = Http::new() else {
        return false;
    };
    let oracle = Oracle::new(http, Source::native_defaults(), Timing::default());
    oracle
        .quote(currency, Timestamp::now().as_secs())
        .await
        .is_some()
}

/// The whole review queue.
async fn send_review(commands: &mpsc::Sender<Command>, updates: &mpsc::UnboundedSender<Update>) {
    match ask_review(commands, Action::List).await {
        Ok(Answer::Items(items)) => {
            let _ = updates.send(Update::Review(items));
        }
        Ok(_) => {}
        Err(error) => {
            let _ = updates.send(Update::Notice(format!(
                "Couldn't read the review queue: {error:#}"
            )));
        }
    }
}

/// [`Request::Review`]: carries `action` out, says what it did, and sends
/// the queue as it now is.
async fn review(
    action: Action,
    commands: &mpsc::Sender<Command>,
    updates: &mpsc::UnboundedSender<Update>,
) {
    let update = match ask_review(commands, action.clone()).await {
        Ok(Answer::Items(items)) => Update::Review(items),
        Ok(Answer::Candidates(candidates)) => Update::Candidates(candidates),
        Ok(answer) => Update::ReviewNote(crate::review::done(&action, &answer)),
        Err(error) => Update::ReviewNote(format!("That didn't work: {error:#}")),
    };
    let changed = matches!(update, Update::ReviewNote(_));
    let _ = updates.send(update);
    if changed {
        send_review(commands, updates).await;
    }
}

async fn ask_review(commands: &mpsc::Sender<Command>, action: Action) -> anyhow::Result<Answer> {
    let (reply, answer) = oneshot::channel();
    commands
        .send(Command::Review(action, reply))
        .await
        .map_err(|_| anyhow::anyhow!("the service has stopped"))?;
    answer
        .await
        .map_err(|_| anyhow::anyhow!("the service has stopped"))?
}

async fn send_balance(
    commands: &mpsc::Sender<Command>,
    updates: &mpsc::UnboundedSender<Update>,
    risk: &Mutex<Risk>,
) {
    let (reply, answer) = oneshot::channel();
    if commands.send(Command::Balance(reply)).await.is_err() {
        return;
    }
    match answer.await {
        Ok(Ok(run::WalletBalance {
            balance,
            currency,
            quote,
        })) => {
            {
                let mut risk = risk.lock().unwrap();
                risk.claiming = balance.claimable_lightning_receive.to_sat();
                risk.outgoing = (balance.pending_arkoor_send
                    + balance.pending_lightning_send
                    + balance.pending_offboard)
                    .to_sat();
            }
            let _ = updates.send(Update::Balance(Balance {
                spendable: balance.spendable.to_sat(),
                refreshing: balance.pending_in_round.to_sat(),
                incoming: balance.claimable_lightning_receive.to_sat(),
                needs_refresh: balance.needs_refresh.to_sat(),
                boarding: balance.pending_board.to_sat(),
                sending: (balance.pending_arkoor_send
                    + balance.pending_lightning_send
                    + balance.pending_offboard)
                    .to_sat(),
                exiting: balance.pending_exit.to_sat(),
                local: currency.map(|currency| {
                    let rate = quote
                        .filter(|quote| quote.currency == currency)
                        .map(|quote| quote.rate);
                    (currency, rate)
                }),
            }));
        }
        Ok(Err(error)) => {
            let _ = updates.send(Update::Notice(format!(
                "Couldn't read the balance: {error:#}"
            )));
        }
        Err(_) => {}
    }
}

fn send_cheers(store: &Store, updates: &mpsc::UnboundedSender<Update>) {
    match store.latest(state::RECENT) {
        Ok(cheers) => {
            let cheers = cheers.iter().filter_map(Cheer::from_feed).collect();
            let _ = updates.send(Update::Cheers(cheers));
        }
        Err(error) => {
            let _ = updates.send(Update::Notice(format!(
                "Couldn't read recent cheers: {error:#}"
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Instant;

    use cheerflow_service::refresh;
    use cheerflow_service::wallet::RegtestStack;

    use super::*;

    /// Held by each test that runs the overlay, on its fixed port. It also
    /// keeps their wallets' Bark recoveries apart: Bark 0.9 runs one
    /// recovery from seed per process, not per wallet, and refuses another
    /// started meanwhile.
    static OVERLAY_PORT: Mutex<()> = Mutex::new(());

    /// Waits up to 60 s for an update matching `wanted`, failing on a stop.
    fn wait_for(
        updates: &mut mpsc::UnboundedReceiver<Update>,
        what: &str,
        wanted: impl Fn(&Update) -> bool,
    ) -> Update {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            assert!(Instant::now() < deadline, "no {what} within 60 s");
            match updates.try_recv() {
                Ok(update) if wanted(&update) => return update,
                Ok(Update::Stopped(error)) => panic!("stopped while waiting for {what}: {error:?}"),
                Ok(_) => {}
                Err(mpsc::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(50))
                }
                Err(error) => panic!("{error}"),
            }
        }
    }

    /// The service thread as the window drives it, on the regtest stack
    /// (`contrib/regtest/regtest up`): a new wallet, the cheer link, Accept,
    /// the balance, and Quit.
    #[test]
    #[ignore = "needs the regtest stack"]
    fn runs_for_the_window() {
        let _port = OVERLAY_PORT.lock().unwrap_or_else(|e| e.into_inner());
        let _ = rustls::crypto::ring::default_provider().install_default();
        let stack = RegtestStack::read(&RegtestStack::test_env()).expect("the regtest stack is up");
        let datadir =
            std::env::temp_dir().join(format!("cheerflow-app-test-{}", std::process::id()));
        let options = Options {
            datadir: datadir.clone(),
            setup: stack.setup(),
            relays: Some(vec![RelayUrl::parse(&stack.relay).unwrap()]),
            spa_url: "http://localhost:8080/".to_owned(),
            risk: Arc::default(),
            on_failure: OnFailure::default(),
            on_attention: OnFailure::default(),
        };
        let risk = options.risk.clone();
        let (requests, mut updates) = start(options);

        wait_for(&mut updates, "not backed up", |u| {
            *u == Update::BackedUp(false)
        });
        let overlays = wait_for(&mut updates, "the overlays", |u| {
            matches!(u, Update::Overlays(_))
        });
        let Update::Overlays(overlays) = overlays else {
            unreachable!()
        };
        assert_eq!(overlays.len(), 1, "the alert box: {overlays:?}");
        assert!(overlays[0].alerts, "the OBS warning counts on it");
        assert!(
            overlays[0]
                .drag_url
                .ends_with("?layer-name=Alert%20box&layer-width=800&layer-height=600"),
            "{overlays:?}"
        );
        let name = wait_for(&mut updates, "the name", |u| matches!(u, Update::Name(_)));
        let Update::Name(name) = name else {
            unreachable!()
        };
        assert!(name.derived, "{name:?}");
        assert_eq!(name.name.split(' ').count(), 2, "{name:?}");
        // Settings › Streams, both on by default.
        let defaults = StreamSettings {
            follow_obs: true,
            accept_on_start: true,
        };
        wait_for(&mut updates, "the stream settings", |u| {
            *u == Update::StreamSettings(defaults)
        });
        let started = wait_for(&mut updates, "the cheer link", |u| {
            matches!(u, Update::Started { .. })
        });
        let Update::Started { link } = started else {
            unreachable!()
        };
        assert!(
            link.starts_with("http://localhost:8080/?e=naddr1"),
            "{link}"
        );
        // The cheers list is read as the loop starts, before its first
        // status.
        wait_for(&mut updates, "the cheers", |u| {
            *u == Update::Cheers(Vec::new())
        });
        // Then the review queue, empty in a new wallet.
        wait_for(&mut updates, "the review queue", |u| {
            *u == Update::Review(Vec::new())
        });
        wait_for(&mut updates, "paused", |u| *u == Update::Accepting(false));
        // Settings › Streams: saved.
        let off = StreamSettings {
            follow_obs: false,
            accept_on_start: false,
        };
        requests.send(Request::SetStreamSettings(off)).unwrap();
        wait_for(&mut updates, "saved", |u| *u == Update::StreamSettings(off));
        requests.send(Request::SetStreamSettings(defaults)).unwrap();
        wait_for(&mut updates, "saved", |u| {
            *u == Update::StreamSettings(defaults)
        });
        // Starting a stream accepts cheers (stream-sessions-proposal.md §3);
        // ending it leaves them accepted.
        requests
            .send(Request::Stream(StreamCommand::Start))
            .unwrap();
        wait_for(&mut updates, "accepting", |u| *u == Update::Accepting(true));
        wait_for(
            &mut updates,
            "the stream",
            |u| matches!(u, Update::Stream(stream) if stream.started_at.is_some()),
        );
        requests.send(Request::Stream(StreamCommand::End)).unwrap();
        wait_for(
            &mut updates,
            "the stream ended",
            |u| matches!(u, Update::Stream(stream) if stream.started_at.is_none()),
        );
        // No pause follows.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match updates.try_recv() {
                Ok(update) => {
                    assert_ne!(update, Update::Accepting(false), "ending a stream paused")
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        wait_for(&mut updates, "the balance", |u| {
            matches!(u, Update::Balance(_))
        });

        let named = Form {
            name: " Ada ".to_owned(),
            currency: "USD".to_owned(),
            min: String::new(),
            max: String::new(),
        };
        requests.send(Request::ApplySettings(named)).unwrap();
        wait_for(&mut updates, "the name set", |u| {
            *u == Update::Name(Name {
                name: "Ada".to_owned(),
                derived: false,
            })
        });
        // Limits, applied live; then a form that can't be applied.
        let limited = Form {
            name: "Ada".to_owned(),
            currency: "USD".to_owned(),
            min: "1".to_owned(),
            max: "50".to_owned(),
        };
        requests
            .send(Request::ApplySettings(limited.clone()))
            .unwrap();
        // Shown with the currency's decimal places.
        let shown = Form {
            min: "1.00".to_owned(),
            max: "50.00".to_owned(),
            ..limited.clone()
        };
        wait_for(&mut updates, "the new settings", |u| {
            *u == Update::Settings(shown.clone())
        });
        wait_for(&mut updates, "saved", |u| {
            *u == Update::Saving(Saving::Saved {
                unreached: Vec::new(),
            })
        });
        let backwards = Form {
            min: "60".to_owned(),
            ..limited
        };
        requests.send(Request::ApplySettings(backwards)).unwrap();
        wait_for(&mut updates, "refused", |u| {
            matches!(u, Update::Saving(Saving::Failed(_)))
        });

        // Overlays: add one, open its settings, test the alert box,
        // remove the new one.
        let alert = overlays[0].id.clone();
        requests
            .send(Request::AddOverlay("cheerflow.recent".to_owned()))
            .unwrap();
        let added = wait_for(
            &mut updates,
            "two overlays",
            |u| matches!(u, Update::Overlays(list) if list.len() == 2),
        );
        let Update::Overlays(added) = added else {
            unreachable!()
        };
        let recent = added.iter().find(|o| o.id != alert).unwrap().clone();
        assert_eq!(recent.widget, "Recent cheers", "{recent:?}");
        assert_eq!(recent.pages, 0);
        requests
            .send(Request::OverlaySettings(recent.id.clone()))
            .unwrap();
        wait_for(
            &mut updates,
            "its settings page",
            |u| matches!(u, Update::Open(url) if url.starts_with("http://127.0.0.1:28420/s/")),
        );
        requests.send(Request::TestAlert(alert.clone())).unwrap();
        wait_for(
            &mut updates,
            "the test alert's note",
            |u| matches!(u, Update::OverlayNote { id, .. } if *id == alert),
        );
        // Skip alert reaches the alert box; one asked while the service
        // was starting skips nothing, and says so.
        requests
            .send(Request::SkipAlert {
                from_tray: false,
                asked: Instant::now(),
            })
            .unwrap();
        wait_for(&mut updates, "skipped", |u| {
            *u == Update::Skipped(Ok("Skipped on your alert overlay.".to_owned()))
        });
        requests
            .send(Request::SkipAlert {
                from_tray: false,
                asked: Instant::now() - 2 * SKIP_STALE,
            })
            .unwrap();
        wait_for(
            &mut updates,
            "a late skip refused",
            |u| matches!(u, Update::Skipped(Err(why)) if why.contains("still starting")),
        );
        // Showing a cheer that isn't there says so.
        requests
            .send(Request::ShowCheer("r_nope".to_owned()))
            .unwrap();
        wait_for(
            &mut updates,
            "the show's notice",
            |u| matches!(u, Update::Notice(note) if note.contains("no cheer r_nope")),
        );
        requests
            .send(Request::RemoveOverlay(recent.id.clone()))
            .unwrap();
        wait_for(
            &mut updates,
            "one overlay again",
            |u| matches!(u, Update::Overlays(list) if list.len() == 1 && list[0].id == alert),
        );

        // Refresh thresholds: the defaults, then set, then refused.
        assert_eq!(risk.lock().unwrap().lower, refresh::ON_PAUSE);
        requests
            .send(Request::SetRefresh(
                "20,000".to_owned(),
                "300000".to_owned(),
            ))
            .unwrap();
        wait_for(&mut updates, "the new thresholds", |u| {
            *u == Update::Thresholds(Thresholds {
                on_pause: 20_000,
                while_accepting: 300_000,
            })
        });
        assert_eq!(risk.lock().unwrap().lower, 20_000);
        requests
            .send(Request::SetRefresh("5".to_owned(), "300000".to_owned()))
            .unwrap();
        wait_for(&mut updates, "thresholds refused", |u| {
            matches!(u, Update::RefreshSaving(Saving::Failed(_)))
        });

        // Relays: refused while accepting; paused, the service restarts on
        // them, with a new link. The second relay is never up: the
        // endpoint only needs one to take it.
        let relays = format!("{}\nws://127.0.0.1:9", stack.relay);
        requests.send(Request::SetRelays(relays.clone())).unwrap();
        wait_for(&mut updates, "refused while accepting", |u| {
            matches!(u, Update::RelaysSaving(Saving::Failed(_)))
        });
        requests.send(Request::Pause).unwrap();
        wait_for(&mut updates, "paused", |u| *u == Update::Accepting(false));
        requests.send(Request::SetRelays(relays)).unwrap();
        wait_for(&mut updates, "restarting", |u| *u == Update::Restarting);
        let restarted = wait_for(&mut updates, "the new link", |u| {
            matches!(u, Update::Started { .. })
        });
        assert_ne!(
            restarted,
            Update::Started { link },
            "the link names the relays"
        );
        wait_for(&mut updates, "paused again", |u| {
            *u == Update::Accepting(false)
        });

        requests.send(Request::ShowWords).unwrap();
        let words = wait_for(&mut updates, "the words", |u| {
            matches!(u, Update::Words(Some(_)))
        });
        assert!(matches!(words, Update::Words(Some(words)) if words.len() == 12));
        // The balance's unit is saved.
        requests
            .send(Request::SetBalanceFirst(BalanceUnit::Sats))
            .unwrap();
        wait_for(&mut updates, "sats first", |u| {
            *u == Update::BalanceFirst(BalanceUnit::Sats)
        });

        requests.send(Request::BackedUp).unwrap();
        wait_for(&mut updates, "backed up", |u| *u == Update::BackedUp(true));

        // The word filter: saved as typed, read back as entries.
        requests
            .send(Request::SetBlockedWords("Darn\nheck*, darn\n".to_owned()))
            .unwrap();
        wait_for(&mut updates, "the new words", |u| {
            *u == Update::BlockedWords(vec!["darn".to_owned(), "heck*".to_owned()])
        });
        wait_for(&mut updates, "the words saved", |u| {
            matches!(u, Update::BlockedSaving(Saving::Saved { .. }))
        });

        // Send: what's refused is said, and nothing is sent; Cancel puts
        // it away.
        let refused = |requests: &mpsc::UnboundedSender<Request>,
                       updates: &mut mpsc::UnboundedReceiver<Update>,
                       destination: &str,
                       amount: &str,
                       why: &str| {
            requests
                .send(Request::QuoteSend {
                    destination: destination.to_owned(),
                    amount: amount.to_owned(),
                })
                .unwrap();
            wait_for(
                updates,
                why,
                |u| matches!(u, Update::Send(Some(Sending::Failed(said))) if said.contains(why)),
            );
        };
        // BIP 173's mainnet example, on regtest.
        let mainnet = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
        refused(&requests, &mut updates, mainnet, "5k", "whole number");
        refused(&requests, &mut updates, mainnet, "1000", "another network");
        refused(
            &requests,
            &mut updates,
            "nonsense",
            "",
            "can pay on this network",
        );
        requests.send(Request::CancelSend).unwrap();
        wait_for(&mut updates, "put away", |u| *u == Update::Send(None));

        let (done, stopped) = std_mpsc::channel();
        requests.send(Request::Shutdown(done)).unwrap();
        stopped.recv_timeout(STOP_TIMEOUT).expect("stopped in time");
        wait_for(&mut updates, "paused on quitting", |u| {
            *u == Update::Accepting(false)
        });
        wait_for(&mut updates, "stopped", |u| *u == Update::Stopped(None));
        let _ = std::fs::remove_dir_all(&datadir);
    }

    /// Options for a wallet in `datadir` on the regtest stack.
    fn regtest_options(stack: &RegtestStack, datadir: &Path) -> Options {
        Options {
            datadir: datadir.to_owned(),
            setup: stack.setup(),
            relays: Some(vec![RelayUrl::parse(&stack.relay).unwrap()]),
            spa_url: "http://localhost:8080/".to_owned(),
            risk: Arc::default(),
            on_failure: OnFailure::default(),
            on_attention: OnFailure::default(),
        }
    }

    fn quit(requests: &mpsc::UnboundedSender<Request>) {
        let (done, stopped) = std_mpsc::channel();
        requests.send(Request::Shutdown(done)).unwrap();
        stopped.recv_timeout(STOP_TIMEOUT).expect("stopped in time");
    }

    /// A first launch with no Ark server to reach says so and keeps trying,
    /// and quitting meanwhile is answered.
    #[test]
    fn quits_while_the_server_is_out_of_reach() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir =
            std::env::temp_dir().join(format!("cheerflow-app-unreachable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut setup = Setup::new(wallet::Network::Signet).unwrap();
        setup.config.server_address = "http://127.0.0.1:1".to_owned();
        setup.config.esplora_address = Some("http://127.0.0.1:1".to_owned());
        let (requests, mut updates) = start(Options {
            datadir: dir.clone(),
            setup,
            relays: Some(Vec::new()),
            spa_url: "http://localhost:8080/".to_owned(),
            risk: Arc::default(),
            on_failure: OnFailure::default(),
            on_attention: OnFailure::default(),
        });
        wait_for(&mut updates, "unreachable", |u| {
            matches!(u, Update::Unreachable(_))
        });
        quit(&requests);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A start that fails says why, and tells the window, which may be
    /// hidden; quitting is still answered.
    #[test]
    fn a_failed_start_tells_the_window() {
        let dir = std::env::temp_dir().join(format!("cheerflow-app-failed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // A ledger without the words: a wallet that lost files, never
        // replaced.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(LEDGER_FILE), b"").unwrap();
        let told = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let on_failure = OnFailure::default();
        let _ = on_failure.set(Box::new({
            let told = told.clone();
            move || told.store(true, std::sync::atomic::Ordering::SeqCst)
        }));
        let (requests, mut updates) = start(Options {
            datadir: dir.clone(),
            setup: Setup::new(wallet::Network::Signet).unwrap(),
            relays: Some(Vec::new()),
            spa_url: "http://localhost:8080/".to_owned(),
            risk: Arc::default(),
            on_failure,
            on_attention: OnFailure::default(),
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let error = loop {
            assert!(std::time::Instant::now() < deadline, "no stop within 30 s");
            match updates.try_recv() {
                Ok(Update::Stopped(error)) => break error,
                Ok(_) | Err(mpsc::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(error) => panic!("{error}"),
            }
        };
        assert!(error.unwrap().contains("words are missing"));
        // Sent just before the window is told.
        std::thread::sleep(Duration::from_millis(200));
        assert!(told.load(std::sync::atomic::Ordering::SeqCst));
        quit(&requests);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same, on the regtest stack, with the Ark server coming within
    /// reach later: the wallet is then made from the words first written.
    #[test]
    #[ignore = "needs the regtest stack"]
    fn a_first_launch_offline_finishes_once_online() {
        let _port = OVERLAY_PORT.lock().unwrap_or_else(|e| e.into_inner());
        let _ = rustls::crypto::ring::default_provider().install_default();
        let stack = RegtestStack::read(&RegtestStack::test_env()).expect("the regtest stack is up");
        let dir =
            std::env::temp_dir().join(format!("cheerflow-app-offline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // A port nothing listens on, until the proxy below does.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut options = regtest_options(&stack, &dir);
        options.setup.config.server_address = format!("http://127.0.0.1:{port}");
        let (requests, mut updates) = start(options);
        wait_for(&mut updates, "unreachable", |u| {
            matches!(u, Update::Unreachable(_))
        });
        let words = wallet::mnemonic(&dir).unwrap();

        let ark = stack.ark.trim_start_matches("http://").to_owned();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.spawn(async move {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .unwrap();
            loop {
                let (mut from, _) = listener.accept().await.unwrap();
                let ark = ark.clone();
                tokio::spawn(async move {
                    let mut to = tokio::net::TcpStream::connect(ark).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
                });
            }
        });
        wait_for(&mut updates, "the cheer link", |u| {
            matches!(u, Update::Started { .. })
        });
        assert_eq!(wallet::mnemonic(&dir).unwrap(), words);
        quit(&requests);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Backups and restores as the window drives them, on the regtest
    /// stack: a second folder, the backup on quit; then a new installation,
    /// whose new wallet the restore replaces, after which the service
    /// starts again on the restored wallet.
    #[test]
    #[ignore = "needs the regtest stack"]
    fn restores_for_the_window() {
        let _port = OVERLAY_PORT.lock().unwrap_or_else(|e| e.into_inner());
        let _ = rustls::crypto::ring::default_provider().install_default();
        let stack = RegtestStack::read(&RegtestStack::test_env()).expect("the regtest stack is up");
        let dir =
            std::env::temp_dir().join(format!("cheerflow-app-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (live, second) = (dir.join("live"), dir.join("stick"));
        std::fs::create_dir_all(&second).unwrap();

        // The live wallet: a name, a second folder, then quit.
        let (requests, mut updates) = start(regtest_options(&stack, &live));
        let shown = wait_for(&mut updates, "the backups", |u| {
            matches!(u, Update::Backups(_))
        });
        let Update::Backups(shown) = shown else {
            unreachable!()
        };
        assert_eq!((shown.last_ok, shown.second.as_deref()), (None, None));
        wait_for(&mut updates, "the cheer link", |u| {
            matches!(u, Update::Started { .. })
        });
        requests
            .send(Request::SetBackupFolder(Some(dir.join("missing"))))
            .unwrap();
        wait_for(
            &mut updates,
            "a missing folder refused",
            |u| matches!(u, Update::BackupNote(note) if note.starts_with("Not saved")),
        );
        requests
            .send(Request::SetBackupFolder(Some(second.clone())))
            .unwrap();
        wait_for(&mut updates, "the second folder", |u| {
            *u == Update::BackupFolder(Some(second.display().to_string()))
        });
        let named = Form {
            name: "Ada".to_owned(),
            currency: "USD".to_owned(),
            min: String::new(),
            max: String::new(),
        };
        requests.send(Request::ApplySettings(named)).unwrap();
        wait_for(&mut updates, "the name set", |u| {
            matches!(u, Update::Name(Name { derived: false, .. }))
        });
        quit(&requests);
        let words = wallet::mnemonic(&live).unwrap().to_string();
        let backups: Vec<PathBuf> = std::fs::read_dir(&second)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(
            backups.len(),
            1,
            "the backup on quit, in the second folder: {backups:?}"
        );
        assert_eq!(
            std::fs::read_dir(live.join(backups::FOLDER))
                .unwrap()
                .count(),
            1,
            "and in the data directory's"
        );
        let file = backups[0].clone();

        // A new installation: its wallet is made at once, then replaced by
        // the restore. Other words are refused first, changing nothing.
        let fresh = dir.join("fresh");
        let (requests, mut updates) = start(regtest_options(&stack, &fresh));
        wait_for(&mut updates, "not backed up", |u| {
            *u == Update::BackedUp(false)
        });
        wait_for(&mut updates, "the cheer link", |u| {
            matches!(u, Update::Started { .. })
        });
        // BIP-39's test words: valid, and another wallet's.
        let other = format!("{}about", "abandon ".repeat(11));
        requests
            .send(Request::Restore {
                words: other,
                file: file.clone(),
            })
            .unwrap();
        wait_for(
            &mut updates,
            "other words refused",
            |u| matches!(u, Update::Restore(Restore::Failed(why)) if why.contains("another wallet")),
        );
        requests
            .send(Request::Restore {
                words: words.to_uppercase(),
                file,
            })
            .unwrap();
        wait_for(&mut updates, "preparing", |u| {
            *u == Update::Restore(Restore::InProgress)
        });
        let done = wait_for(&mut updates, "replaced", |u| {
            matches!(u, Update::Restore(Restore::Done { .. }))
        });
        let Update::Restore(Restore::Done {
            replaced: Some(replaced),
        }) = done
        else {
            panic!("{done:?}")
        };
        assert!(
            Path::new(&replaced).join("mnemonic").is_file(),
            "kept: {replaced}"
        );
        // Started again, on the restored wallet, the overlay with it: the
        // backup's alert box, not the replaced wallet's.
        wait_for(&mut updates, "what to do next", |u| {
            *u == Update::Restored(true)
        });
        wait_for(&mut updates, "the words count as saved", |u| {
            *u == Update::BackedUp(true)
        });
        let overlays = wait_for(&mut updates, "the overlays", |u| {
            matches!(u, Update::Overlays(_))
        });
        let Update::Overlays(overlays) = overlays else {
            unreachable!()
        };
        assert_eq!(overlays.len(), 1, "{overlays:?}");
        wait_for(&mut updates, "the backed-up name", |u| {
            *u == Update::Name(Name {
                name: "Ada".to_owned(),
                derived: false,
            })
        });
        wait_for(&mut updates, "the cheer link", |u| {
            matches!(u, Update::Started { .. })
        });
        requests.send(Request::RestoreNoted).unwrap();
        wait_for(&mut updates, "noted", |u| *u == Update::Restored(false));
        quit(&requests);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
