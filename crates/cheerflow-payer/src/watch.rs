//! Keeping a resolved link current while the page is open
//! (`cheerflow-spa.md` §3.2.1): one subscription on the endpoint's relays
//! for the endpoint, its service's status, the streamer's profile and the
//! live event, folded into the [`Resolved`] as newer versions arrive, and
//! moved when the endpoint names another service key or other relays.
//!
//! Relays that drop are reconnected by the client, which sends the
//! subscription again, so a change missed meanwhile still arrives (each
//! kind is replaceable, so a relay answers with its current version).

use std::pin::Pin;
use std::time::Duration;

use cheerflow_proto::kind;
use futures_util::stream::{Stream, StreamExt};
use nostr::filter::Filter;
use nostr::nips::nip01::Coordinate;
use nostr::types::RelayUrl;
use nostr_sdk::client::{Client, ClientNotification};

use crate::clock::Clock;
use crate::link::Link;
use crate::resolve::{Change, FETCH_TIMEOUT, Resolved, live_filter, live_relays};

/// How long to wait before subscribing again if the client's
/// notifications ever end.
const RETRY: Duration = Duration::from_secs(5);

/// A resolved link, kept current.
pub struct Watch {
    client: Client,
    notifications: Pin<Box<dyn Stream<Item = ClientNotification> + Send>>,
    /// The live event's coordinate, if the link names one.
    live: Option<Coordinate>,
    /// The link's relay hints for the live event.
    live_hints: Vec<RelayUrl>,
    resolved: Resolved,
}

impl Watch {
    /// Starts watching what `resolved` (from `link`) shows.
    pub async fn start(link: &Link, resolved: Resolved) -> Watch {
        let live = link.live_event().cloned();
        let live_hints = link
            .live
            .as_ref()
            .map(|naddr| naddr.relays.clone())
            .unwrap_or_default();
        let (client, notifications) = subscribe(&resolved, live.as_ref(), &live_hints).await;
        Watch {
            client,
            notifications,
            live,
            live_hints,
            resolved,
        }
    }

    /// What the link resolves to now.
    pub fn current(&self) -> &Resolved {
        &self.resolved
    }

    /// Waits until what [`Watch::current`] shows may have changed: a newer
    /// version of something watched arrived, or the status or the endpoint
    /// reached its expiration (on `clock`).
    pub async fn changed(&mut self, clock: Clock) -> &Resolved {
        loop {
            let now = clock.current();
            let wait = self
                .resolved
                .next_deadline(now)
                .map(|at| Duration::from_secs(at.as_secs().saturating_sub(now.as_secs()) + 1));
            match async_utility::time::timeout(wait, self.notifications.next()).await {
                // The deadline passed.
                None => return &self.resolved,
                Some(None) => {
                    async_utility::time::sleep(RETRY).await;
                    self.resubscribe().await;
                }
                Some(Some(ClientNotification::Event { event, .. })) => {
                    match self.resolved.apply(&event, self.live.as_ref()) {
                        Change::None => {}
                        Change::Changed => return &self.resolved,
                        Change::Moved => {
                            self.resubscribe().await;
                            return &self.resolved;
                        }
                    }
                }
                Some(Some(_)) => {}
            }
        }
    }

    /// Subscribes afresh for what is watched now, on the relays it is on
    /// now.
    async fn resubscribe(&mut self) {
        let (client, notifications) =
            subscribe(&self.resolved, self.live.as_ref(), &self.live_hints).await;
        let old = std::mem::replace(&mut self.client, client);
        self.notifications = notifications;
        old.shutdown().await;
    }

    pub async fn close(self) {
        self.client.shutdown().await;
    }
}

/// A client subscribed, on `resolved`'s endpoint relays, to its endpoint
/// and its service's status, and, on those and `live_hints`, to the live
/// event at `live`.
async fn subscribe(
    resolved: &Resolved,
    live: Option<&Coordinate>,
    live_hints: &[RelayUrl],
) -> (
    Client,
    Pin<Box<dyn Stream<Item = ClientNotification> + Send>>,
) {
    let endpoint = &resolved.endpoint;
    let watched = vec![
        Filter::new()
            .kind(kind::ENDPOINT)
            .author(endpoint.identity)
            .identifier(endpoint.identifier.clone()),
        Filter::new().kind(kind::STATUS).author(endpoint.service),
        Filter::new()
            .kind(nostr::event::Kind::Metadata)
            .author(endpoint.identity),
    ];
    let mut targets: Vec<(RelayUrl, Vec<Filter>)> = endpoint
        .relays
        .iter()
        .map(|relay| (relay.clone(), watched.clone()))
        .collect();
    if let Some(live) = live {
        for relay in live_relays(live_hints, endpoint) {
            match targets.iter_mut().find(|(url, _)| *url == relay) {
                Some((_, filters)) => filters.extend(live_filter(live)),
                None => targets.push((relay, live_filter(live))),
            }
        }
    }

    let client = Client::default();
    for (relay, _) in &targets {
        let _ = client.add_relay(relay).await;
    }
    client.connect().and_wait(FETCH_TIMEOUT).await;
    let notifications = client.notifications();
    // Relays that fail now are tried again as the client reconnects.
    let _ = client.subscribe(targets).await;
    (client, notifications)
}
