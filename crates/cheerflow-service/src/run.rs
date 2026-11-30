//! The steady loop (`cheerflow-wallet.md` §2.4), after startup: answer
//! requests, send replies, keep the status current and keep the ledger in
//! step with Bark, until told to stop.

use std::collections::HashSet;
use std::time::Duration;

use nostr::event::Event;
use nostr::key::Keys;
use nostr::types::Timestamp;
use nostr_sdk::prelude::StreamExt;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use cheerflow_proto::currency::Currency;
use cheerflow_proto::endpoint::Endpoint;
use cheerflow_proto::reply::Quote;

use crate::backups::{Backups, Taken};
use crate::endpoints::{self, EndpointSettings, PublishTo};
use crate::host;
use crate::instrument::{Failures, KeyUse, LevelsLog, Tally};
use crate::ledger::{BackupWhy, Credit, Ledger, StreamSession};
use crate::outbox::{self, Flushed};
use crate::overlay::Feeder;
use crate::overlay::feed::Prepared;
use crate::overlay::server::Status as OverlayStatus;
use crate::pipeline::{self, Outcome, Pipeline, Rates};
use crate::pool::{self, PoolSize};
use crate::reconcile;
use crate::refresh::{self, OutOfRound, Thresholds};
use crate::relay::{HEARTBEAT_INTERVAL, Published, Relays};
use crate::review::{self, Then};
use crate::sink::{self, Delivered, Delivery, Sink};
use crate::startup::Service;
use crate::user_value::UserValue;
use serde_json::json;

/// How often the ledger is reconciled with Bark, the pool topped up and
/// unsent replies retried, besides when Bark reports a movement.
pub const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(30);

/// What the streamer, or the app, asks of the loop.
#[derive(Debug)]
pub enum Command {
    /// Publish `accepting` and answer requests.
    Accept,
    /// Publish `paused` and drop requests; keep watching for payments.
    Pause,
    /// Publish `paused` and return.
    Shutdown,
    /// Publish a newer version of an endpoint (renewed, or with changed
    /// settings), signed by the streamer, to the relays it lists and to
    /// those it no longer lists that took it before, and answer with
    /// those that didn't take it. Its relays must be ones the service
    /// already listens on: changing them needs a restart.
    Publish(
        Box<Event>,
        oneshot::Sender<anyhow::Result<Vec<host::Rejected>>>,
    ),
    /// Apply the streamer's changed settings to the default endpoint:
    /// publish its new version (as [`Command::Publish`]), then save the
    /// settings and use them from now on: the currency for deliveries and
    /// the overlay's local amounts, the name in invoice memos. Nothing
    /// changes if publishing fails. Answers with the relays that didn't
    /// take it. Changing relays needs a restart, as for `Publish`.
    ApplySettings(
        Box<NewSettings>,
        oneshot::Sender<anyhow::Result<Vec<host::Rejected>>>,
    ),
    /// Read or write a [`UserValue`]; made by [`user_value`] and
    /// [`set_user_value`].
    UserValue(UserValueRequest),
    /// Answer with the wallet's balance, and a quote for it in the
    /// streamer's currency.
    Balance(oneshot::Sender<anyhow::Result<WalletBalance>>),
    /// Act on the review queue (`cheerflow-wallet.md` §3.17), answering on
    /// the channel.
    Review(
        review::Action,
        oneshot::Sender<anyhow::Result<review::Answer>>,
    ),
    /// Answer whether a restore could replace this wallet now: it has never
    /// received anything ([`crate::restore::check_replaceable`]), or why
    /// not. Only a first look, before a restore is prepared: the check
    /// that counts is made again once the service has stopped.
    Replaceable(oneshot::Sender<anyhow::Result<Result<(), String>>>),
}

/// What the loop gives back once it stops: the service, and the overlay's
/// feeder it was given, so the overlay can go on serving while the loop
/// starts again (to change relays, for one).
pub struct Stopped {
    pub service: Service,
    pub overlay: Option<Feeder>,
}

/// What [`Command::ApplySettings`] applies.
#[derive(Debug)]
pub struct NewSettings {
    pub settings: EndpointSettings,
    /// The default endpoint for `settings`, signed by the streamer.
    pub endpoint: Event,
    /// The name for invoice memos: `settings.name`, or the derived one.
    pub streamer: String,
}

/// [`Command::Balance`]'s answer.
#[derive(Debug)]
pub struct WalletBalance {
    pub balance: bark::Balance,
    /// The streamer's currency; `None` for bitcoin only.
    pub currency: Option<Currency>,
    /// For that currency, if the balance isn't 0 and a rate could be had:
    /// cached while not stale, else fetched.
    pub quote: Option<Quote>,
}

/// A typed read or write of a [`UserValue`], run on the loop's ledger. Only
/// [`user_value`] and [`set_user_value`] make one, so the loop gives no
/// other access to the ledger.
pub struct UserValueRequest(Box<dyn FnOnce(&mut Ledger) + Send + Sync>);

impl std::fmt::Debug for UserValueRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UserValueRequest")
    }
}

/// The value `which` names, from the running loop.
pub async fn user_value<V: UserValue>(
    commands: &mpsc::Sender<Command>,
    which: V,
) -> anyhow::Result<V::Value> {
    let (reply, answer) = oneshot::channel();
    let request = UserValueRequest(Box::new(move |ledger: &mut Ledger| {
        let _ = reply.send(ledger.user_value(which));
    }));
    ask(commands, Command::UserValue(request), answer).await
}

/// Sets the value `which` names, through the running loop.
pub async fn set_user_value<V: UserValue>(
    commands: &mpsc::Sender<Command>,
    which: V,
    value: V::Value,
) -> anyhow::Result<()> {
    let (reply, answer) = oneshot::channel();
    let request = UserValueRequest(Box::new(move |ledger: &mut Ledger| {
        let _ = reply.send(ledger.set_user_value(which, value));
    }));
    ask(commands, Command::UserValue(request), answer).await
}

async fn ask<T>(
    commands: &mpsc::Sender<Command>,
    command: Command,
    answer: oneshot::Receiver<anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let stopped = || anyhow::anyhow!("the service has stopped");
    commands.send(command).await.map_err(|_| stopped())?;
    answer.await.map_err(|_| stopped())?
}

/// What the loop did, for the log.
#[derive(Debug)]
pub enum Report {
    /// A wrap went through the pipeline. A refusal's error reply has been
    /// sent, unless a `Failed` report follows.
    Handled(Outcome),
    /// Payments credited to their requests.
    Credited(Vec<Credit>),
    Flushed(Flushed),
    /// Donations prepared and posted to the sink.
    Delivered(Delivered),
    /// Credits that entered the overlay's cheers feed, or were skipped.
    Fed(Prepared),
    Status {
        accepting: bool,
        published: Published,
    },
    /// A newer endpoint was published ([`Command::Publish`]); these relays
    /// didn't take it.
    Endpoint {
        rejected: Vec<host::Rejected>,
    },
    /// Items newly in the review queue (`cheerflow-wallet.md` §3.17). At
    /// start, everything already there.
    Review(Vec<review::Item>),
    /// Funds received out of round (`refresh`): `waiting` for a refresh, and
    /// `refreshing` in a pending round (whose inputs may still count as
    /// waiting until the server issues it).
    OutOfRound {
        waiting: u64,
        refreshing: u64,
    },
    /// A backup was taken (`backups`).
    BackedUp(Taken),
    /// A task failed; it is retried on the next occasion.
    Failed {
        task: &'static str,
        error: String,
    },
}

/// Runs until [`Command::Shutdown`], or until `commands` closes, then
/// returns the service. With `overlay`, credits also go to the overlay's
/// cheers feed, and the overlay hears whether cheers are accepted. With
/// `backups`, the ledger is backed up when due, between steps, and on
/// stopping if it changed. Starts with the pipeline's paused state, publishing
/// it at once, so a status left by a crash is replaced.
///
/// Reports go to `reports` if there is room: a slow reader loses reports
/// rather than slowing the loop. Fails if the ledger fails while handling a
/// request, or if the relays or Bark's notifications stop.
// Each argument is a separate part the caller assembles; a struct would
// only move the list.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    service: Service,
    keys: Keys,
    pipeline: Pipeline,
    rates: impl Rates,
    delivery: Delivery<impl Sink>,
    overlay: Option<Feeder>,
    pool_size: PoolSize,
    backups: Option<Backups>,
    mut commands: mpsc::Receiver<Command>,
    reports: mpsc::Sender<Report>,
) -> anyhow::Result<Stopped> {
    let relays = Relays::connect(&keys, &pipeline.relays(), Timestamp::now()).await?;
    let mut notifications = service.wallet.subscribe_notifications();
    let session = service.ledger.current_session()?;
    let mut runner = Runner {
        service,
        keys,
        pipeline,
        rates,
        delivery,
        overlay,
        pool_size,
        backups,
        relays,
        reports,
        last_status: Timestamp::from_secs(0),
        session,
        in_review: HashSet::new(),
        out_of_round: OutOfRound::default(),
        tally: Tally::default(),
        failures: Failures::default(),
        key_use: KeyUse::default(),
        levels: LevelsLog::default(),
    };
    runner.log(
        "started",
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "relays": runner.pipeline.relays().iter().map(|relay| relay.as_str()).collect::<Vec<_>>(),
            "accepting": !runner.pipeline.is_paused(),
        }),
    );
    // The levels as the service starts.
    runner.instrument().await;
    runner.publish_status().await;
    runner.flush().await;
    runner.deliver().await;

    let mut heartbeat = interval_at(Instant::now() + HEARTBEAT_INTERVAL, HEARTBEAT_INTERVAL);
    let mut maintenance = interval_at(Instant::now() + MAINTENANCE_INTERVAL, MAINTENANCE_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    maintenance.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            wrap = runner.relays.next_wrap() => match wrap {
                Some(wrap) => runner.handle(&wrap).await?,
                None => anyhow::bail!("the relay client stopped"),
            },
            // A movement, or missed ones: either way, read Bark's history.
            notification = notifications.next() => match notification {
                Some(_) => runner.reconcile().await,
                None => anyhow::bail!("Bark's notifications stopped"),
            },
            _ = heartbeat.tick() => {
                if !runner.pipeline.is_paused() {
                    runner.publish_status().await;
                }
            }
            _ = maintenance.tick() => {
                runner.maintain().await;
                runner.refresh().await;
                runner.instrument().await;
                runner.back_up_if_due();
            }
            command = commands.recv() => match command {
                Some(Command::Accept) => {
                    runner.pipeline.set_paused(false);
                    runner.log("accepting", json!({ "accepting": true }));
                    runner.publish_status().await;
                }
                Some(Command::Pause) => {
                    runner.pipeline.set_paused(true);
                    runner.log("accepting", json!({ "accepting": false }));
                    runner.publish_status().await;
                    // The end of a stream: refresh what came in out of round.
                    runner.refresh().await;
                }
                Some(Command::Publish(event, reply)) => {
                    let published = runner.publish_endpoint(&event).await;
                    match &published {
                        Ok(rejected) => runner.report(Report::Endpoint {
                            rejected: rejected.clone(),
                        }),
                        Err(error) => runner.report(Report::Failed {
                            task: "endpoint",
                            error: format!("{error:#}"),
                        }),
                    }
                    let _ = reply.send(published);
                }
                Some(Command::UserValue(UserValueRequest(run))) => {
                    run(&mut runner.service.ledger);
                }
                Some(Command::ApplySettings(new, reply)) => {
                    let _ = reply.send(runner.apply_settings(*new).await);
                }
                Some(Command::Balance(reply)) => {
                    let _ = reply.send(runner.balance().await);
                }
                Some(Command::Replaceable(reply)) => {
                    let replaceable = crate::restore::check_replaceable(&runner.service)
                        .await
                        .map(|replaceable| replaceable.map(drop));
                    let _ = reply.send(replaceable);
                }
                Some(Command::Review(action, reply)) => {
                    let answer = runner.service.ledger.review(
                        &action,
                        runner.delivery.sink.name(),
                        &runner.delivery.settings,
                        Timestamp::now(),
                    );
                    let then = answer.is_ok().then(|| action.then());
                    let _ = reply.send(answer);
                    match then {
                        // Credit it, acknowledge it and deliver it now.
                        Some(Then::Credit) => runner.reconcile().await,
                        Some(Then::Deliver) => runner.deliver().await,
                        _ => {}
                    }
                }
                Some(Command::Shutdown) | None => {
                    runner.pipeline.set_paused(true);
                    runner.publish_status().await;
                    runner.log_admission();
                    runner.back_up_on_quit();
                    runner.log("stopped", json!({}));
                    break;
                }
            },
        }
    }
    runner.relays.shutdown().await;
    Ok(Stopped {
        service: runner.service,
        overlay: runner.overlay,
    })
}

struct Runner<R, S> {
    service: Service,
    keys: Keys,
    pipeline: Pipeline,
    rates: R,
    delivery: Delivery<S>,
    overlay: Option<Feeder>,
    pool_size: PoolSize,
    backups: Option<Backups>,
    relays: Relays,
    reports: mpsc::Sender<Report>,
    /// When the last status was created. Relays keep only one status per
    /// key, and of two with the same `created_at` not necessarily the newer,
    /// so each status is created strictly after the last.
    last_status: Timestamp,
    /// The open stream session, as the overlay is told.
    session: Option<StreamSession>,
    /// The review queue as last seen, by label, to report only arrivals.
    in_review: HashSet<String>,
    /// Which VTXOs came out of round, as found so far.
    out_of_round: OutOfRound,
    /// What became of wraps since the last `admission` row.
    tally: Tally,
    failures: Failures,
    /// Which key each VTXO was paid to, for the `levels` row.
    key_use: KeyUse,
    levels: LevelsLog,
}

impl<R: Rates, S: Sink> Runner<R, S> {
    async fn handle(&mut self, wrap: &Event) -> anyhow::Result<()> {
        let now = Timestamp::now();
        let outcome = self
            .pipeline
            .handle(
                wrap,
                now,
                &mut self.service.ledger,
                &self.rates,
                &self.service.wallet,
            )
            .await?;
        let mut failure = None;
        match &outcome {
            // Reply first; the pool can wait for the viewer.
            Outcome::Invoiced(_) => {
                self.flush().await;
                self.top_up().await;
            }
            Outcome::Refused(refused) => {
                if let Err(error) = refused.send(&self.relays, &self.keys, now).await {
                    failure = Some(error);
                }
            }
            Outcome::Dropped(_) => {}
        }
        self.tally.count(&outcome, now);
        self.report(Report::Handled(outcome));
        if let Some(error) = failure {
            self.fail("error reply", error);
        }
        Ok(())
    }

    /// [`Command::ApplySettings`].
    async fn apply_settings(&mut self, new: NewSettings) -> anyhow::Result<Vec<host::Rejected>> {
        let endpoint = Endpoint::from_event(&new.endpoint)?;
        anyhow::ensure!(
            endpoint.identifier == endpoints::DEFAULT,
            "settings apply to the default endpoint"
        );
        anyhow::ensure!(
            endpoint.relays == new.settings.relays,
            "the endpoint doesn't list the settings' relays"
        );
        let rejected = self.publish_endpoint(&new.endpoint).await?;
        self.service.ledger.save_endpoint_settings(
            endpoints::DEFAULT,
            &new.settings,
            Timestamp::now(),
        )?;
        self.pipeline.set_streamer(new.streamer);
        self.delivery.settings.currency = new.settings.currency;
        if let Some(feeder) = &mut self.overlay {
            feeder.set_currency(new.settings.currency);
        }
        Ok(rejected)
    }

    /// [`Command::Balance`]. The window asks every 30 s, so a rate is
    /// fetched for it only once the last one is stale.
    async fn balance(&mut self) -> anyhow::Result<WalletBalance> {
        let balance = self.service.wallet.balance().await?;
        let now = Timestamp::now();
        let currency = self.delivery.settings.currency;
        let quote = match currency {
            Some(currency) if balance.total().to_sat() > 0 => {
                match self.rates.cached(currency, now).await {
                    Some(quote) => Some(quote),
                    None => self.rates.quotes(&[currency], now).await.remove(&currency),
                }
            }
            _ => None,
        };
        Ok(WalletBalance {
            balance,
            currency,
            quote,
        })
    }

    /// [`Command::Publish`].
    async fn publish_endpoint(&mut self, event: &Event) -> anyhow::Result<Vec<host::Rejected>> {
        let endpoint = Endpoint::from_event(event)?;
        let listening = self.pipeline.relays();
        anyhow::ensure!(
            endpoint
                .relays
                .iter()
                .all(|relay| listening.contains(relay)),
            "the endpoint lists relays the service isn't listening on: restart to change relays"
        );
        self.pipeline.add_endpoint(event)?;
        let to = PublishTo {
            listed: endpoint.relays.clone(),
            removed: self
                .service
                .ledger
                .endpoint_publish_to(&endpoint.identifier)?
                .removed,
        };
        let all: Vec<_> = to.listed.iter().chain(&to.removed).cloned().collect();
        let published = self.relays.publish(event, &all).await?;
        let (accepted, rejected) = host::sort_published(published, &to)?;
        self.service.ledger.endpoint_published(
            &endpoint.identifier,
            &accepted,
            Timestamp::now(),
        )?;
        Ok(rejected)
    }

    async fn publish_status(&mut self) {
        let now = Timestamp::now().max(Timestamp::from_secs(self.last_status.as_secs() + 1));
        self.last_status = now;
        let accepting = !self.pipeline.is_paused();
        if let Some(overlay) = &self.overlay {
            overlay.status.send_replace(OverlayStatus {
                accepting,
                session: self.session,
            });
        }
        let published = if accepting {
            self.relays.heartbeat(now).await
        } else {
            self.relays.pause(now).await
        };
        match published {
            Ok(published) => {
                self.failures.succeeded("status");
                self.report(Report::Status {
                    accepting,
                    published,
                })
            }
            Err(error) => self.fail("status", error),
        }
    }

    async fn flush(&mut self) {
        let flushed = outbox::flush(
            &mut self.service.ledger,
            &self.relays,
            &self.keys,
            Timestamp::now(),
        )
        .await;
        if flushed.is_ok() {
            self.failures.succeeded("outbox");
        }
        match flushed {
            Ok(flushed) if flushed == Flushed::default() => {}
            Ok(flushed) => self.report(Report::Flushed(flushed)),
            Err(error) => self.fail("outbox", error),
        }
    }

    async fn reconcile(&mut self) {
        let Service { wallet, ledger } = &mut self.service;
        let passed = reconcile::pass(wallet, ledger, Timestamp::now()).await;
        if passed.is_ok() {
            self.failures.succeeded("reconcile");
        }
        match passed {
            Ok(credits) if credits.is_empty() => {}
            Ok(credits) => {
                self.report(Report::Credited(credits));
                // Acknowledge and deliver them now rather than at the next
                // maintenance.
                self.flush().await;
                self.deliver().await;
            }
            Err(error) => self.fail("reconcile", error),
        }
        // Payments matched to no request appear here.
        self.notice_review();
    }

    async fn deliver(&mut self) {
        let delivered = sink::pass(
            &mut self.service.ledger,
            &self.rates,
            &self.delivery,
            Timestamp::now(),
        )
        .await;
        if delivered.is_ok() {
            self.failures.succeeded("delivery");
        }
        match delivered {
            Ok(delivered) if delivered.is_empty() => {}
            Ok(delivered) => self.report(Report::Delivered(delivered)),
            Err(error) => self.fail("delivery", error),
        }
        self.feed().await;
        self.notice_review();
    }

    /// Reports what entered the review queue since it was last looked at.
    /// An item that leaves and comes back (refused again after a retry) is
    /// reported again.
    fn notice_review(&mut self) {
        let queue = self.service.ledger.review_queue(
            self.delivery.sink.name(),
            &self.delivery.settings,
            Timestamp::now(),
        );
        let items = match queue {
            Ok(items) => items,
            Err(error) => return self.fail("review queue", error),
        };
        let labels: HashSet<String> = items.iter().map(review::Item::label).collect();
        let new: Vec<review::Item> = items
            .into_iter()
            .filter(|item| !self.in_review.contains(&item.label()))
            .collect();
        self.in_review = labels;
        if !new.is_empty() {
            self.report(Report::Review(new));
        }
    }

    /// Writes new versions of cheers to the overlay's feed, for new
    /// credits and expired invoices, and tells the overlay.
    async fn feed(&mut self) {
        let Some(overlay) = &self.overlay else {
            return;
        };
        let ledger = &mut self.service.ledger;
        let fed = async {
            // A rate only to give new payments amounts in the streamer's
            // currency.
            let now = Timestamp::now();
            let quote = match overlay.settings.currency {
                Some(currency) if ledger.has_undecided_feed()? => {
                    self.rates.quotes(&[currency], now).await.remove(&currency)
                }
                _ => None,
            };
            ledger.prepare_feed(
                &overlay.settings,
                quote.as_ref(),
                now,
                reconcile::EXPIRY_GRACE,
            )
        }
        .await;
        if fed.is_ok() {
            self.failures.succeeded("overlay feed");
        }
        match fed {
            Ok(prepared) if prepared == Prepared::default() => {}
            Ok(prepared) => {
                if let Some(&last) = prepared.versions.last() {
                    overlay.feed.send_replace(last);
                }
                self.report(Report::Fed(prepared));
            }
            Err(error) => self.fail("overlay feed", error),
        }
    }

    async fn top_up(&mut self) {
        let Service { wallet, ledger } = &mut self.service;
        match pool::top_up(wallet, ledger, self.pool_size, Timestamp::now()).await {
            Ok(_) => self.failures.succeeded("pool"),
            Err(error) => self.fail("pool", error),
        }
    }

    /// Refreshes out-of-round funds if they're due (`refresh`), unless a
    /// round is already pending (a delegated refresh's inputs count as
    /// spendable until the server issues its round), and reports what's
    /// waiting.
    async fn refresh(&mut self) {
        let wallet = &self.service.wallet;
        let found = async {
            let refreshing = wallet.pending_round_balance().await?.to_sat();
            let vtxos = self.out_of_round.vtxos(wallet).await?;
            anyhow::Ok((refreshing, vtxos))
        }
        .await;
        let (mut refreshing, vtxos) = match found {
            Ok(found) => {
                self.failures.succeeded("refresh");
                found
            }
            Err(error) => return self.fail("refresh", error),
        };
        let waiting = refresh::total(&vtxos);
        let accepting = !self.pipeline.is_paused();
        if refreshing == 0 {
            let due = Thresholds::read(&self.service.ledger)
                .map(|thresholds| thresholds.due(waiting, accepting));
            match due {
                Ok(true) => match self.service.wallet.refresh_vtxos_delegated(vtxos).await {
                    Ok(Some(_)) => refreshing = waiting,
                    Ok(None) => {}
                    Err(error) => self.fail("refresh", error),
                },
                Ok(false) => {}
                Err(error) => self.fail("refresh", error),
            }
        }
        self.report(Report::OutOfRound {
            waiting,
            refreshing,
        });
    }

    async fn maintain(&mut self) {
        self.reconcile().await;
        self.top_up().await;
        self.flush().await;
        self.deliver().await;
    }

    fn report(&self, report: Report) {
        let _ = self.reports.try_send(report);
    }

    fn fail(&self, task: &'static str, error: anyhow::Error) {
        let error = format!("{error:#}");
        if let Some(detail) = self.failures.note(task, &error, Timestamp::now()) {
            self.log("failure", detail);
        }
        self.report(Report::Failed { task, error });
    }

    /// Appends a row to the ledger's `events` (`instrument`). Best effort:
    /// the log never stops the loop.
    fn log(&self, kind: &str, detail: serde_json::Value) {
        let _ = self
            .service
            .ledger
            .log_event(kind, None, &detail, Timestamp::now());
    }

    /// Takes a backup if one is due. Called between steps, so none of the
    /// loop's own writes is half done.
    fn back_up_if_due(&mut self) {
        let now = Timestamp::now().as_secs();
        let Some(backups) = &mut self.backups else {
            return;
        };
        match backups.due(&self.service.ledger, now) {
            Ok(Some(why)) => self.back_up(why, now),
            Ok(None) => {}
            Err(error) => self.fail("backup", error),
        }
    }

    /// Takes a backup on stopping, if the ledger changed since the last.
    fn back_up_on_quit(&mut self) {
        let now = Timestamp::now().as_secs();
        let Some(backups) = &mut self.backups else {
            return;
        };
        match backups.due_on_quit(&self.service.ledger, now) {
            Ok(true) => self.back_up(BackupWhy::Quit, now),
            Ok(false) => {}
            Err(error) => self.fail("backup", error),
        }
    }

    fn back_up(&mut self, why: BackupWhy, now: u64) {
        let Some(backups) = &mut self.backups else {
            return;
        };
        match backups.take(&self.service.ledger, why, now) {
            Ok(taken) => self.report(Report::BackedUp(taken)),
            Err(error) => self.fail("backup", error),
        }
    }

    /// Writes what became of wraps since the last `admission` row.
    fn log_admission(&mut self) {
        if let Some(detail) = self.tally.take() {
            self.log("admission", detail);
        }
    }

    /// The instrumentation that runs at each maintenance
    /// (`cheerflow-wallet.md` §3.15): wraps counted, rate sources' failures,
    /// and the levels when due.
    async fn instrument(&mut self) {
        self.log_admission();
        for failure in self.rates.take_failures().await {
            self.log(
                "rate_failure",
                json!({ "source": failure.source, "at": failure.at, "error": failure.error }),
            );
        }
        let now = Timestamp::now();
        if !self.levels.due(now) {
            return;
        }
        let pool = match self.service.ledger.pool_levels() {
            Ok(pool) => json!({
                "free": pool.free,
                "assigned": pool.assigned,
                "retired": pool.retired,
                "highest_index": pool.highest_index,
            }),
            Err(error) => json!({ "error": format!("{error:#}") }),
        };
        let keys = match self.key_use.runs(&self.service.wallet).await {
            Ok(runs) => runs.to_json(),
            Err(error) => json!({ "error": format!("{error:#}") }),
        };
        let (unpaid, required) = match self.service.ledger.unpaid_invoices(now) {
            Ok(unpaid) => (
                json!(unpaid),
                json!(pipeline::required_work(unpaid, self.pipeline.cap())),
            ),
            Err(error) => (json!({ "error": format!("{error:#}") }), json!(null)),
        };
        let levels = json!({
            "pool": pool,
            "keys": keys,
            "unpaid": unpaid,
            "cap": self.pipeline.cap(),
            "required_work": required,
        });
        if self.levels.changed(&levels, now) {
            self.log("levels", levels);
        }
    }
}
