//! The service's relays (`cheerflow-wallet.md` §3.2, §3.3): only the
//! endpoint's relays, NIP-42 AUTH with the service key, a subscription to
//! wraps addressed to it, and the status heartbeat.

use std::time::Duration;

use cheerflow_proto::kind;
use cheerflow_proto::request::MAX_CLOCK_DIFFERENCE;
use cheerflow_proto::status::Status;
use nostr::event::{Event, SignEvent};
use nostr::filter::Filter;
use nostr::key::Keys;
use nostr::types::{RelayUrl, Timestamp};
use nostr_sdk::authenticator::SignerAuthenticator;
use nostr_sdk::client::{Client, ClientNotification};
use nostr_sdk::prelude::StreamExt;
use tokio::sync::mpsc;

/// Wraps received but not yet taken by [`Relays::next_wrap`]. When full,
/// the oldest wait and relays' messages queue in nostr-sdk.
const WRAP_QUEUE: usize = 1024;

/// How long [`Relays::connect`] waits for relays before subscribing anyway;
/// relays that aren't up yet are retried in the background.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long an `accepting` status stays valid, and how often it is
/// republished (§3.3).
pub const STATUS_VALIDITY: u64 = 15 * 60;
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5 * 60);

pub struct Relays {
    client: Client,
    keys: Keys,
    wraps: mpsc::Receiver<Event>,
}

/// Which relays took an event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Published {
    pub accepted: Vec<RelayUrl>,
    /// Relays that refused or couldn't be reached, with why.
    pub rejected: Vec<(RelayUrl, String)>,
}

impl Relays {
    /// Connects to `relays`, answering NIP-42 AUTH challenges with the
    /// service key, and subscribes to wraps addressed to it from
    /// [`MAX_CLOCK_DIFFERENCE`] before `now`. Wraps are ephemeral, so relays
    /// don't keep them; the window only matters for one that does.
    pub async fn connect(
        keys: &Keys,
        relays: &[RelayUrl],
        now: Timestamp,
    ) -> anyhow::Result<Relays> {
        let client = Client::builder()
            .authenticator(SignerAuthenticator::new(keys.clone()))
            .build();
        for relay in relays {
            client.add_relay(relay).await?;
        }
        client.connect().and_wait(CONNECT_TIMEOUT).await;
        // Before subscribing, so no wrap is missed.
        let mut notifications = client.notifications();
        let (sender, wraps) = mpsc::channel(WRAP_QUEUE);
        tokio::spawn(async move {
            while let Some(notification) = notifications.next().await {
                if let ClientNotification::Event { event, .. } = notification
                    && event.kind == kind::WRAP
                    && sender.send(*event).await.is_err()
                {
                    break;
                }
            }
        });
        let since = Timestamp::from_secs(now.as_secs().saturating_sub(MAX_CLOCK_DIFFERENCE));
        let filter = Filter::new()
            .kind(kind::WRAP)
            .pubkey(keys.public_key())
            .since(since);
        client.subscribe(filter).await?;
        Ok(Relays {
            client,
            keys: keys.clone(),
            wraps,
        })
    }

    /// The next wrap addressed to the service key, the first time any relay
    /// delivers it. `None` once the client has shut down.
    pub async fn next_wrap(&mut self) -> Option<Event> {
        self.wraps.recv().await
    }

    /// Publishes `event` to `relays`, adding any the client doesn't have yet,
    /// and waits for each relay's `OK`.
    pub async fn publish(&self, event: &Event, relays: &[RelayUrl]) -> anyhow::Result<Published> {
        for relay in relays {
            if self.client.add_relay(relay).await? {
                self.client.connect_relay(relay).await?;
            }
        }
        let output = self.client.send_event(event).to(relays).await?;
        Ok(Published {
            accepted: output.success.into_keys().collect(),
            rejected: output.failed.into_iter().collect(),
        })
    }

    /// Publishes an `accepting` status, valid for [`STATUS_VALIDITY`], to
    /// every relay. Live-event `a` tags aren't added yet.
    pub async fn heartbeat(&self, now: Timestamp) -> anyhow::Result<Published> {
        let expiration = Timestamp::from_secs(now.as_secs() + STATUS_VALIDITY);
        let status = Status::accepting(self.keys.public_key(), now, expiration);
        let event = self.keys.sign_event(status.to_unsigned())?;
        let relays: Vec<RelayUrl> = self.client.relays().await.into_keys().collect();
        self.publish(&event, &relays).await
    }

    /// Publishes a `paused` status, which has no expiration, to every relay.
    pub async fn pause(&self, now: Timestamp) -> anyhow::Result<Published> {
        let status = Status::paused(self.keys.public_key(), now);
        let event = self.keys.sign_event(status.to_unsigned())?;
        let relays: Vec<RelayUrl> = self.client.relays().await.into_keys().collect();
        self.publish(&event, &relays).await
    }

    pub async fn shutdown(self) {
        self.client.shutdown().await;
    }
}
