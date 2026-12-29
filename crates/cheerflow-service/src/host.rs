//! Running the service as `cheerflow serve` and the streamer's app both
//! do: open (or create) the wallet with the installation's keys, publish
//! the default endpoint, start the overlay and run the loop. The callers
//! keep only their own settings and how they show what happens.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use cheerflow_proto::amount::Denomination;
use cheerflow_proto::currency::Currency;
use cheerflow_proto::endpoint::Endpoint;
use cheerflow_proto::method::Method;
use cheerflow_rates::{Http, Oracle};
use nostr::event::Event;
use nostr::key::{Keys, PublicKey};
use nostr::nips::nip19::{Nip19Coordinate, ToBech32};
use nostr::prelude::SignEvent;
use nostr::types::{RelayUrl, Timestamp};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::backups::Backups;
use crate::credit::VTXO_LIMITS;
use crate::delivery::{self, ALERT_AGE};
use crate::endpoints::{self, EndpointSettings, PublishTo};
use crate::keys::{self, Derived};
use crate::overlay::Feeder;
use crate::overlay::server::{self as overlay_server, Event as OverlayEvent, Overlay};
use crate::overlay::store::Store;
use crate::pipeline::Pipeline;
use crate::pool::PoolSize;
use crate::relay::{self, Relays};
use crate::restore;
use crate::run::{self, Command, Report};
use crate::sink::{Delivery, Sink};
use crate::startup::{self, LEDGER_FILE, Repairs, Service};
use crate::wallet::{self, Found, Setup};

/// The installation's account and its service key's rotation: always the
/// first until restores look for theirs (`cheerflow-wallet.md` §3.1).
pub const ACCOUNT: u32 = 0;
pub const ROTATION: u32 = 0;

/// How long a published endpoint is valid, in seconds (§3.16).
pub const ENDPOINT_LIFETIME: u64 = 30 * 24 * 60 * 60;

/// The message and name limits (`browser-source.md` §6.5): Streamlabs' own
/// while it is connected, longer otherwise (proposed values).
pub const STREAMLABS_MAX_LEN_MESSAGE: u32 = 255;
pub const STREAMLABS_MAX_LEN_NAME: u32 = 25;
pub const MAX_LEN_MESSAGE: u32 = 500;
pub const MAX_LEN_NAME: u32 = 50;

/// The most addresses the pool keeps free (§3.16), within half the gap
/// limit, and how many it derives at a time.
pub const POOL_TARGET: u32 = 1_000;
pub const POOL_BATCH: u32 = 10;

/// The relays an endpoint lists unless the streamer chooses others
/// (§3.2): provisional until the Phase 0 relay choice. The first three took
/// all four of Cheerflow's kinds in the 2026-11-12 probe and forwarded
/// requests and acknowledgements in Phase A (`phase-d-findings.md` D5).
/// relay.snort.social took and delivered all four in the 2026-12 probes
/// (`phase-e-findings.md` E36), and adds a third operator:
/// nostr.bitcoiner.social and offchain.pub share one.
pub const DEFAULT_RELAYS: [&str; 4] = [
    "wss://relay.primal.net",
    "wss://nostr.bitcoiner.social",
    "wss://offchain.pub",
    "wss://relay.snort.social",
];

/// The default endpoint's settings before the streamer changes any
/// (`cheerflow-wallet.md` §3.1.1): USD, no limits of the streamer's own,
/// no name yet, and `relays`.
pub fn default_settings(relays: Vec<RelayUrl>) -> EndpointSettings {
    EndpointSettings {
        currency: Currency::from_code("USD"),
        name: String::new(),
        limits: Vec::new(),
        relays,
    }
}

/// [`DEFAULT_RELAYS`], parsed.
pub fn default_relays() -> Vec<RelayUrl> {
    DEFAULT_RELAYS
        .iter()
        .map(|url| RelayUrl::parse(url).expect("DEFAULT_RELAYS are relay URLs"))
        .collect()
}

/// The service started on its wallet, before its endpoint is published.
pub struct Opened {
    pub service: Service,
    pub keys: Derived,
    pub pool_size: PoolSize,
    pub repairs: Repairs,
    /// Whether the wallet was created just now.
    pub created: bool,
    /// The live wallet's folder ([`restore::live`]): everything of this
    /// installation is there.
    pub datadir: std::path::PathBuf,
}

/// Opens the live wallet of the data directory `base` ([`restore::live`]),
/// creating it first if there's none, or creating it never finished, and
/// `create` allows; derives the installation's keys from its seed and
/// starts the service ([`startup::start`]).
pub async fn open(base: &Path, setup: &Setup, create: bool) -> anyhow::Result<Opened> {
    let datadir = &restore::live(base)?;
    let found = wallet::found(datadir).await?;
    let created = create && found != Found::Wallet;
    if found == Found::Unfinished && !create {
        anyhow::bail!(
            "creating the wallet in {} never finished; run `create` again",
            datadir.display()
        );
    }
    if created {
        drop(wallet::create_with(datadir, setup).await?);
    }
    let keys = keys::derive(
        &wallet::mnemonic(datadir)?,
        setup.network,
        ACCOUNT,
        ROTATION,
    )?;
    let gap_limit = setup.config.vtxo_key_gap_limit;
    let pool_size = PoolSize::new(POOL_TARGET.min(gap_limit / 2), POOL_BATCH, gap_limit)?;
    let (service, repairs) =
        startup::start(datadir, setup, keys.service.public_key(), pool_size).await?;
    Ok(Opened {
        service,
        keys,
        pool_size,
        repairs,
        created,
        datadir: datadir.clone(),
    })
}

/// The default endpoint for `settings`, created at `now`. `streamlabs`:
/// whether donations go to Streamlabs, whose limits on names and messages
/// then apply.
pub fn endpoint(
    identity: PublicKey,
    service: PublicKey,
    settings: &EndpointSettings,
    streamlabs: bool,
    now: Timestamp,
) -> Endpoint {
    let (max_len_message, max_len_name) = if streamlabs {
        (STREAMLABS_MAX_LEN_MESSAGE, STREAMLABS_MAX_LEN_NAME)
    } else {
        (MAX_LEN_MESSAGE, MAX_LEN_NAME)
    };
    Endpoint {
        identity,
        created_at: now,
        identifier: endpoints::DEFAULT.to_owned(),
        service,
        relays: settings.relays.clone(),
        methods: vec![Method::Lightning, Method::Ark],
        limits: settings.limits.clone(),
        min_vtxo: Some(VTXO_LIMITS.min),
        max_vtxos: VTXO_LIMITS.max,
        currency: settings.currency.map(Denomination::Fiat),
        max_len_message: Some(max_len_message),
        max_len_name: Some(max_len_name),
        pow: None,
        expiration: Some(Timestamp::from_secs(now.as_secs() + ENDPOINT_LIFETIME)),
        description: String::new(),
    }
}

/// Builds and signs the default endpoint for `settings` as of a given time,
/// with the identity key derived from the seed.
pub fn signer(
    keys: &Derived,
    settings: &EndpointSettings,
    streamlabs: bool,
) -> impl Fn(Timestamp) -> anyhow::Result<Event> + Send + Sync + 'static {
    let identity = keys.identity.clone();
    let service = keys.service.public_key();
    let settings = settings.clone();
    move |now| {
        let endpoint = endpoint(identity.public_key(), service, &settings, streamlabs, now);
        Ok(identity.sign_event(endpoint.to_unsigned())?)
    }
}

/// How often renewal checks whether the endpoint is due, so a machine that
/// slept catches up within this.
pub const RENEWAL_CHECK: Duration = Duration::from_secs(60 * 60);

/// Whether an endpoint created at `created_at` is due for renewal at `now`:
/// less than half its lifetime left (`cheerflow-wallet.md` §3.1 item 3).
pub fn renewal_due(created_at: Timestamp, now: Timestamp) -> bool {
    now.as_secs() >= created_at.as_secs().saturating_add(ENDPOINT_LIFETIME / 2)
}

/// Renews the endpoint created at `created_at` while the loop runs: once
/// due, `sign` makes a new version, which goes to the loop as
/// [`Command::Publish`]. The loop reports how that went; a failure is
/// retried at the next check. Ends when the loop stops.
pub fn spawn_renewal(
    commands: mpsc::Sender<Command>,
    created_at: Timestamp,
    sign: impl Fn(Timestamp) -> anyhow::Result<Event> + Send + 'static,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut created_at = created_at;
        let mut check = tokio::time::interval(RENEWAL_CHECK);
        check.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            check.tick().await;
            let now = Timestamp::now();
            if !renewal_due(created_at, now) {
                continue;
            }
            // Signing with a local key doesn't fail; a remote signer will
            // need its failures shown.
            let Ok(event) = sign(now) else { continue };
            let (reply, answer) = oneshot::channel();
            if commands
                .send(Command::Publish(Box::new(event), reply))
                .await
                .is_err()
            {
                break;
            }
            if let Ok(Ok(_)) = answer.await {
                created_at = now;
            }
        }
    })
}

/// A relay that didn't take the endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejected {
    pub relay: RelayUrl,
    pub reason: String,
    /// Whether the endpoint lists it; if not, it was sent there for old
    /// links.
    pub listed: bool,
}

/// A relay's answer to an endpoint that came after publishing it returned,
/// once one listed relay took it ([`Relays::publish_until`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LateAnswer {
    /// The endpoint's identifier (its `d` tag).
    pub identifier: String,
    pub relay: RelayUrl,
    /// Whether the endpoint lists the relay.
    pub listed: bool,
    pub result: Result<(), String>,
}

/// The default endpoint, published.
pub struct Published {
    pub endpoint: Endpoint,
    pub event: Event,
    /// Its `naddr`, with its relays.
    pub naddr: String,
    pub rejected: Vec<Rejected>,
    /// The slower relays' answers, as they come: give them to the loop with
    /// [`forward_late`] once it runs.
    pub late: mpsc::UnboundedReceiver<LateAnswer>,
}

/// Builds the default endpoint for `settings` (as [`endpoint`]), signs it
/// with the identity key and publishes it ([`publish`]), recording where it
/// went.
pub async fn publish_endpoint(
    service: &mut Service,
    keys: &Derived,
    settings: &EndpointSettings,
    streamlabs: bool,
    after: Option<Timestamp>,
) -> anyhow::Result<Published> {
    let sign = signer(keys, settings, streamlabs);
    let event = sign(next_created_at(after, Timestamp::now()))?;
    let endpoint = Endpoint::from_event(&event)?;
    let to = service.ledger.endpoint_publish_to(endpoints::DEFAULT)?;
    let (accepted, rejected, late) =
        publish(&keys.service, &event, endpoints::DEFAULT, &to).await?;
    service
        .ledger
        .endpoint_published(endpoints::DEFAULT, &accepted, Timestamp::now())?;
    let naddr = Nip19Coordinate::new(endpoint.coordinate(), endpoint.relays.clone()).to_bech32()?;
    Ok(Published {
        endpoint,
        event,
        naddr,
        rejected,
        late,
    })
}

/// When a new version of an endpoint is created: now, but always after
/// `after`, the version it replaces (if known). Relays keep only the newest
/// version of a replaceable event, and refuse one no newer than theirs, so
/// two versions in the same second would lose the second.
pub fn next_created_at(after: Option<Timestamp>, now: Timestamp) -> Timestamp {
    match after {
        Some(after) if now <= after => Timestamp::from_secs(after.as_secs() + 1),
        _ => now,
    }
}

/// How long [`publish`] keeps its client for the slower relays' answers.
/// Each relay answers or times out within nostr-sdk's 10 s; this is a bound
/// in case one somehow doesn't.
const LATE_ANSWERS: Duration = Duration::from_secs(60);

/// Publishes endpoint `identifier` to its relays before the service starts
/// listening there, so viewers can find it, and to relays it no longer
/// lists, so old links find it too. Returns once a listed relay takes it,
/// failing if none does, with the relays that answered by then: those that
/// took it and those that didn't. The rest answer through the receiver, its
/// client kept open in the background until they have.
pub async fn publish(
    service: &Keys,
    event: &Event,
    identifier: &str,
    to: &PublishTo,
) -> anyhow::Result<(
    Vec<RelayUrl>,
    Vec<Rejected>,
    mpsc::UnboundedReceiver<LateAnswer>,
)> {
    let all: Vec<RelayUrl> = to.listed.iter().chain(&to.removed).cloned().collect();
    let mut client = Relays::connect(service, &all, Timestamp::now()).await?;
    let mut answers = client
        .take_answers()
        .context("the relays' answers were taken")?;
    let published = match client.publish_until(event, &all, &to.listed).await {
        Ok(published) => published,
        Err(error) => {
            client.shutdown().await;
            return Err(error);
        }
    };
    let mut answered: HashSet<RelayUrl> = published
        .accepted
        .iter()
        .chain(published.rejected.iter().map(|(relay, _)| relay))
        .cloned()
        .collect();
    let (late_to, late) = mpsc::unbounded_channel();
    let identifier = identifier.to_owned();
    let event_id = event.id;
    let removed = to.removed.clone();
    tokio::spawn(async move {
        let _ = tokio::time::timeout(LATE_ANSWERS, async {
            while answered.len() < all.len() {
                let Some(answer) = answers.recv().await else {
                    break;
                };
                if answer.event != event_id || !answered.insert(answer.relay.clone()) {
                    continue;
                }
                let _ = late_to.send(LateAnswer {
                    identifier: identifier.clone(),
                    listed: !removed.contains(&answer.relay),
                    relay: answer.relay,
                    result: answer.result,
                });
            }
        })
        .await;
        client.shutdown().await;
    });
    let (accepted, rejected) = sort_published(published, to)?;
    Ok((accepted, rejected, late))
}

/// Passes the slower relays' answers to an endpoint ([`Published::late`])
/// on to the loop, which records them.
pub fn forward_late(
    mut late: mpsc::UnboundedReceiver<LateAnswer>,
    commands: mpsc::Sender<Command>,
) {
    tokio::spawn(async move {
        while let Some(answer) = late.recv().await {
            if commands
                .send(Command::EndpointAnswered(answer))
                .await
                .is_err()
            {
                break;
            }
        }
    });
}

/// Where an endpoint went, as [`publish`] returns it: fails unless a relay
/// it lists took it.
pub fn sort_published(
    published: relay::Published,
    to: &PublishTo,
) -> anyhow::Result<(Vec<RelayUrl>, Vec<Rejected>)> {
    if !published
        .accepted
        .iter()
        .any(|relay| to.listed.contains(relay))
    {
        anyhow::bail!("none of the endpoint's relays took it");
    }
    let rejected = published
        .rejected
        .into_iter()
        .map(|(relay, reason)| Rejected {
            listed: !to.removed.contains(&relay),
            relay,
            reason,
        })
        .collect();
    Ok((published.accepted.into_iter().collect(), rejected))
}

/// The link viewers open: the page at `base` with the endpoint's naddr.
pub fn cheer_link(base: &str, naddr: &str) -> String {
    let separator = if base.contains('?') { '&' } else { '?' };
    format!("{base}{separator}e={naddr}")
}

/// The overlay, serving OBS browser sources.
pub struct Overlays {
    /// Feeds it credits; goes to [`spawn`].
    pub feeder: Feeder,
    pub overlay: Overlay,
    /// What it reports: OBS streaming, alerts not started in time.
    pub events: mpsc::Receiver<OverlayEvent>,
}

/// Starts the overlay on `port`, its cheers feed continuing from the
/// ledger in `datadir`.
pub async fn start_overlay(
    datadir: &Path,
    port: u16,
    settings: delivery::Settings,
) -> anyhow::Result<Overlays> {
    let ledger = datadir.join(LEDGER_FILE);
    let last = Store::open(&ledger)?.last_seq()?;
    let (feeder, receivers) = Feeder::new(settings, last);
    let (events, event_receiver) = mpsc::channel(32);
    let config = overlay_server::Config {
        datadir: datadir.to_owned(),
        ledger,
        port,
        alert_age: ALERT_AGE,
    };
    let overlay = Overlay::start(
        config,
        receivers.feed,
        receivers.status,
        receivers.streamer,
        events,
    )
    .await?;
    Ok(Overlays {
        feeder,
        overlay,
        events: event_receiver,
    })
}

/// The loop, running.
pub struct Running {
    pub commands: mpsc::Sender<Command>,
    pub reports: mpsc::Receiver<Report>,
    /// Ends with the service once the loop stops.
    pub task: JoinHandle<anyhow::Result<run::Stopped>>,
}

/// Spawns the loop ([`run::run`]) on the current runtime.
// Each argument is a separate part the caller assembles, as for `run::run`.
#[allow(clippy::too_many_arguments)]
pub fn spawn<S: Sink + Send + Sync + 'static>(
    service: Service,
    keys: Keys,
    pipeline: Pipeline,
    rates: Oracle<Http>,
    delivery: Delivery<S>,
    feeder: Option<Feeder>,
    pool_size: PoolSize,
    backups: Option<Backups>,
) -> Running {
    let (commands, command_receiver) = mpsc::channel(8);
    let (report_sender, reports) = mpsc::channel(256);
    let task = tokio::spawn(run::run(
        service,
        keys,
        pipeline,
        rates,
        delivery,
        feeder,
        pool_size,
        backups,
        command_receiver,
        report_sender,
    ));
    Running {
        commands,
        reports,
        task,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_parse() {
        assert_eq!(default_relays().len(), DEFAULT_RELAYS.len());
        assert_eq!(default_settings(Vec::new()).currency.unwrap().code(), "USD");
    }

    #[test]
    fn versions_are_always_newer() {
        let (then, now) = (Timestamp::from_secs(100), Timestamp::from_secs(150));
        assert_eq!(next_created_at(None, now), now);
        assert_eq!(next_created_at(Some(then), now), now);
        assert_eq!(next_created_at(Some(now), now).as_secs(), 151);
        assert_eq!(next_created_at(Some(now), then).as_secs(), 151);
    }

    #[test]
    fn renews_at_half_the_lifetime() {
        let created = Timestamp::from_secs(1_000_000);
        let half = 1_000_000 + ENDPOINT_LIFETIME / 2;
        assert!(!renewal_due(created, Timestamp::from_secs(half - 1)));
        assert!(renewal_due(created, Timestamp::from_secs(half)));
    }
}
