//! The service on its own thread and tokio runtime, apart from Dioxus's, so
//! wallet work can't stall the window (spike A2). It runs what
//! `cheerflow serve` runs (`cheerflow_service::host`), with the app's
//! defaults (`cheerflow-wallet.md` §3.1.1); the window talks to it through
//! two channels: requests in, [`Update`]s out.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use cheerflow_rates::{Http, Oracle, Source, Timing};
use cheerflow_service::delivery::{self, ALERT_AGE};
use cheerflow_service::endpoints;
use cheerflow_service::host::{self, Overlays, Running};
use cheerflow_service::overlay::server::DEFAULT_PORT;
use cheerflow_service::overlay::store::Store;
use cheerflow_service::pipeline::{self, Pipeline};
use cheerflow_service::run::{Command, Report};
use cheerflow_service::sink::{Delivery, MockSink, Sink};
use cheerflow_service::startup::LEDGER_FILE;
use cheerflow_service::streamlabs::{self, Account, Streamlabs};
use cheerflow_service::wallet::Setup;
use nostr::types::{RelayUrl, Timestamp};
use tokio::sync::{mpsc, oneshot};

use crate::state::{self, Balance, Cheer, Update};

/// How often the balance is read besides after credits: payments that
/// aren't cheers, and refreshes, change it too.
const BALANCE_INTERVAL: Duration = Duration::from_secs(30);

/// How long quitting waits for the service to publish `paused` and stop.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(10);

pub enum Request {
    Accept,
    Pause,
    /// Publish `paused`, stop, and answer once stopped. A std channel, so
    /// the UI thread can wait on it with a timeout outside any Dioxus task
    /// (those stop while the window is hidden).
    Shutdown(std_mpsc::Sender<()>),
}

/// What the service runs on.
pub struct Options {
    pub datadir: PathBuf,
    pub setup: Setup,
    /// The relays for a new endpoint: [`host::DEFAULT_RELAYS`] unless given
    /// (the regtest stack's).
    pub relays: Option<Vec<RelayUrl>>,
    /// Where the cheer page is, for the cheer link.
    pub spa_url: String,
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
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("service-worker")
                .enable_all()
                .build()
                .expect("failed to build the service runtime");
            let failed = update_sender.clone();
            let mut requests = request_receiver;
            if let Err(error) = runtime.block_on(run(options, &mut requests, update_sender)) {
                let _ = failed.send(Update::Stopped(Some(format!("{error:#}"))));
                // Still answer a quit, so it needn't wait out its timeout.
                runtime.block_on(async {
                    while let Some(request) = requests.recv().await {
                        if let Request::Shutdown(done) = request {
                            let _ = done.send(());
                        }
                    }
                });
            }
        })
        .expect("failed to start the service thread");
    (requests, updates)
}

/// Opens the wallet (creating it on first run), publishes the endpoint,
/// starts the overlay and runs the service until asked to stop.
async fn run(
    options: Options,
    requests: &mut mpsc::UnboundedReceiver<Request>,
    updates: mpsc::UnboundedSender<Update>,
) -> anyhow::Result<()> {
    let datadir = &options.datadir;
    let opened = host::open(datadir, &options.setup, true).await?;
    let mut service = opened.service;
    let keys = opened.keys;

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
    let account = Account::load(datadir)?;
    let streamlabs = account.is_some();
    let published = host::publish_endpoint(&mut service, &keys, &settings, streamlabs).await?;
    for rejected in &published.rejected {
        let _ = updates.send(Update::Notice(format!(
            "{} didn't take the cheer link: {}",
            rejected.relay, rejected.reason
        )));
    }
    let _ = updates.send(Update::Started {
        link: host::cheer_link(&options.spa_url, &published.naddr),
    });

    let now = Timestamp::now();
    let pipeline_settings = pipeline::Settings {
        streamer: settings.name.clone(),
        ..pipeline::Settings::default()
    };
    let mut pipeline = Pipeline::new(keys.service.clone(), pipeline_settings, now);
    pipeline.add_endpoint(&published.event)?;
    let rates = Oracle::new(Http::new()?, Source::native_defaults(), Timing::default());
    let delivery_settings = delivery::Settings {
        currency: settings.currency,
        alert_age: ALERT_AGE,
        salt: keys.salt,
    };
    let overlays = host::start_overlay(datadir, DEFAULT_PORT, delivery_settings.clone()).await?;
    let store = Store::open(&datadir.join(LEDGER_FILE))?;
    let renew = host::signer(&keys, &settings, streamlabs);
    let created_at = published.endpoint.created_at;
    let parts = Parts {
        service,
        keys: keys.service,
        pipeline,
        rates,
        pool_size: opened.pool_size,
        overlays,
        store,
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
            run_loop(parts, delivery, (created_at, renew), requests, &updates).await
        }
        None => {
            let delivery = Delivery {
                sink: Arc::new(MockSink::new()),
                settings: delivery_settings,
            };
            run_loop(parts, delivery, (created_at, renew), requests, &updates).await
        }
    }
}

/// What the loop runs with, besides its sink.
struct Parts {
    service: cheerflow_service::startup::Service,
    keys: nostr::key::Keys,
    pipeline: Pipeline,
    rates: Oracle<Http>,
    pool_size: cheerflow_service::pool::PoolSize,
    overlays: Overlays,
    store: Store,
}

/// Runs the loop, passing the window's requests on and its reports back,
/// until asked to stop or the loop fails.
async fn run_loop<S: Sink + Send + Sync + 'static>(
    parts: Parts,
    delivery: Delivery<S>,
    (created_at, renew): (
        Timestamp,
        impl Fn(Timestamp) -> anyhow::Result<nostr::event::Event> + Send + 'static,
    ),
    requests: &mut mpsc::UnboundedReceiver<Request>,
    updates: &mpsc::UnboundedSender<Update>,
) -> anyhow::Result<()> {
    let Overlays {
        feeder,
        overlay: _overlay,
        mut events,
    } = parts.overlays;
    let Running {
        commands,
        mut reports,
        task: mut running,
    } = host::spawn(
        parts.service,
        parts.keys,
        parts.pipeline,
        parts.rates,
        delivery,
        Some(feeder),
        parts.pool_size,
    );
    let renewal = host::spawn_renewal(commands.clone(), created_at, renew);
    let store = parts.store;
    send_cheers(&store, updates);
    let mut accepting = false;
    let mut balance = tokio::time::interval(BALANCE_INTERVAL);

    let (finished, done) = loop {
        tokio::select! {
            finished = &mut running => break (Some(finished), None),
            Some(report) = reports.recv() => {
                if let Report::Status { accepting: now, .. } = &report {
                    accepting = *now;
                }
                for update in state::from_report(&report) {
                    let _ = updates.send(update);
                }
                let (balance, cheers) = state::refreshes(&report);
                if balance {
                    send_balance(&commands, updates).await;
                }
                if cheers {
                    send_cheers(&store, updates);
                }
            }
            Some(event) = events.recv() => {
                if let Some(notice) = state::from_overlay(&event, accepting) {
                    let _ = updates.send(Update::Notice(notice));
                }
            }
            _ = balance.tick() => send_balance(&commands, updates).await,
            request = requests.recv() => match request {
                Some(Request::Accept) => commands.send(Command::Accept).await?,
                Some(Request::Pause) => commands.send(Command::Pause).await?,
                Some(Request::Shutdown(done)) => break (None, Some(done)),
                // The window is gone.
                None => break (None, None),
            },
        }
    };
    renewal.abort();
    let finished = match finished {
        Some(finished) => finished,
        None => {
            let _ = commands.send(Command::Shutdown).await;
            match tokio::time::timeout(STOP_TIMEOUT, running).await {
                Ok(finished) => finished,
                Err(_) => {
                    if let Some(done) = done {
                        let _ = done.send(());
                    }
                    anyhow::bail!("the service didn't stop in time");
                }
            }
        }
    };
    // What the loop reported as it stopped, such as its last `paused`.
    while let Ok(report) = reports.try_recv() {
        for update in state::from_report(&report) {
            let _ = updates.send(update);
        }
    }
    let result = match finished? {
        Ok(service) => {
            service.wallet.stop_daemon_wait().await?;
            let _ = updates.send(Update::Stopped(None));
            Ok(())
        }
        Err(error) => Err(error),
    };
    if let Some(done) = done {
        let _ = done.send(());
    }
    result
}

async fn send_balance(commands: &mpsc::Sender<Command>, updates: &mpsc::UnboundedSender<Update>) {
    let (reply, answer) = oneshot::channel();
    if commands.send(Command::Balance(reply)).await.is_err() {
        return;
    }
    match answer.await {
        Ok(Ok(balance)) => {
            let _ = updates.send(Update::Balance(Balance {
                spendable: balance.spendable.to_sat(),
                incoming: balance.claimable_lightning_receive.to_sat(),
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

    use cheerflow_service::wallet::RegtestStack;

    use super::*;

    const ENV: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/regtest/env");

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
        let _ = rustls::crypto::ring::default_provider().install_default();
        let stack = RegtestStack::read(Path::new(ENV)).expect("the regtest stack is up");
        let datadir =
            std::env::temp_dir().join(format!("cheerflow-app-test-{}", std::process::id()));
        let options = Options {
            datadir: datadir.clone(),
            setup: stack.setup(),
            relays: Some(vec![RelayUrl::parse(&stack.relay).unwrap()]),
            spa_url: "http://localhost:8080/".to_owned(),
        };
        let (requests, mut updates) = start(options);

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
        wait_for(&mut updates, "paused", |u| *u == Update::Accepting(false));
        requests.send(Request::Accept).unwrap();
        wait_for(&mut updates, "accepting", |u| *u == Update::Accepting(true));
        wait_for(&mut updates, "the balance", |u| {
            matches!(u, Update::Balance(_))
        });

        let (done, stopped) = std_mpsc::channel();
        requests.send(Request::Shutdown(done)).unwrap();
        stopped.recv_timeout(STOP_TIMEOUT).expect("stopped in time");
        wait_for(&mut updates, "paused on quitting", |u| {
            *u == Update::Accepting(false)
        });
        wait_for(&mut updates, "stopped", |u| *u == Update::Stopped(None));
        let _ = std::fs::remove_dir_all(&datadir);
    }
}
