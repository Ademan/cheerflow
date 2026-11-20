//! Running the service as `cheerflow serve` and the streamer's app both
//! do: open (or create) the wallet with the installation's keys, publish
//! the default endpoint, start the overlay and run the loop. The callers
//! keep only their own settings and how they show what happens.

use std::path::Path;

use cheerflow_proto::amount::Denomination;
use cheerflow_proto::endpoint::Endpoint;
use cheerflow_proto::method::Method;
use cheerflow_rates::{Http, Oracle};
use nostr::event::Event;
use nostr::key::Keys;
use nostr::nips::nip19::{Nip19Coordinate, ToBech32};
use nostr::prelude::SignEvent;
use nostr::types::{RelayUrl, Timestamp};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::credit::VTXO_LIMITS;
use crate::delivery::{self, ALERT_AGE};
use crate::endpoints::{self, EndpointSettings, PublishTo};
use crate::keys::{self, Derived};
use crate::overlay::Feeder;
use crate::overlay::server::{self as overlay_server, Event as OverlayEvent, Overlay};
use crate::overlay::store::Store;
use crate::pipeline::Pipeline;
use crate::pool::PoolSize;
use crate::relay::Relays;
use crate::run::{self, Command, Report};
use crate::sink::{Delivery, Sink};
use crate::startup::{self, LEDGER_FILE, Repairs, Service};
use crate::wallet::{self, Setup};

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

/// The service started on its wallet, before its endpoint is published.
pub struct Opened {
    pub service: Service,
    pub keys: Derived,
    pub pool_size: PoolSize,
    pub repairs: Repairs,
    /// Whether the wallet was created just now.
    pub created: bool,
}

/// Opens the wallet in `datadir`, creating it first if there's none and
/// `create` allows, derives the installation's keys from its seed and
/// starts the service ([`startup::start`]).
pub async fn open(datadir: &Path, setup: &Setup, create: bool) -> anyhow::Result<Opened> {
    let created = create && wallet::mnemonic(datadir).is_err();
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
    })
}

/// The default endpoint for `settings`, created at `now`. `streamlabs`:
/// whether donations go to Streamlabs, whose limits on names and messages
/// then apply.
pub fn endpoint(
    keys: &Derived,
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
        identity: keys.identity.public_key(),
        created_at: now,
        identifier: endpoints::DEFAULT.to_owned(),
        service: keys.service.public_key(),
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

/// A relay that didn't take the endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejected {
    pub relay: RelayUrl,
    pub reason: String,
    /// Whether the endpoint lists it; if not, it was sent there for old
    /// links.
    pub listed: bool,
}

/// The default endpoint, published.
pub struct Published {
    pub endpoint: Endpoint,
    pub event: Event,
    /// Its `naddr`, with its relays.
    pub naddr: String,
    pub rejected: Vec<Rejected>,
}

/// Builds the default endpoint for `settings` (as [`endpoint`]), signs it
/// with the identity key and publishes it ([`publish`]), recording where it
/// went.
pub async fn publish_endpoint(
    service: &mut Service,
    keys: &Derived,
    settings: &EndpointSettings,
    streamlabs: bool,
) -> anyhow::Result<Published> {
    let endpoint = endpoint(keys, settings, streamlabs, Timestamp::now());
    let event = keys.identity.sign_event(endpoint.to_unsigned())?;
    let to = service.ledger.endpoint_publish_to(endpoints::DEFAULT)?;
    let (accepted, rejected) = publish(&keys.service, &event, &to).await?;
    service
        .ledger
        .endpoint_published(endpoints::DEFAULT, &accepted, Timestamp::now())?;
    let naddr = Nip19Coordinate::new(endpoint.coordinate(), endpoint.relays.clone()).to_bech32()?;
    Ok(Published {
        endpoint,
        event,
        naddr,
        rejected,
    })
}

/// Publishes an endpoint to its relays before the service starts listening
/// there, so viewers can find it, and to relays it no longer lists, so old
/// links find it too. At least one listed relay must take it. Returns the
/// relays that did, and those that didn't.
pub async fn publish(
    service: &Keys,
    event: &Event,
    to: &PublishTo,
) -> anyhow::Result<(Vec<RelayUrl>, Vec<Rejected>)> {
    let all: Vec<RelayUrl> = to.listed.iter().chain(&to.removed).cloned().collect();
    let client = Relays::connect(service, &all, Timestamp::now()).await?;
    let published = client.publish(event, &all).await;
    client.shutdown().await;
    let published = published?;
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
    let (feeder, feed, status) = Feeder::new(settings, last);
    let (events, event_receiver) = mpsc::channel(32);
    let config = overlay_server::Config {
        datadir: datadir.to_owned(),
        ledger,
        port,
        alert_age: ALERT_AGE,
    };
    let overlay = Overlay::start(config, feed, status, events).await?;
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
    pub task: JoinHandle<anyhow::Result<Service>>,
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
        command_receiver,
        report_sender,
    ));
    Running {
        commands,
        reports,
        task,
    }
}
