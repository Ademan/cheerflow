//! The service's relays (`cheerflow-wallet.md` §3.2, §3.3): only the
//! endpoint's relays, NIP-42 AUTH with the service key, a subscription to
//! wraps addressed to it, and the status heartbeat.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cheerflow_proto::kind;
use cheerflow_proto::request::MAX_CLOCK_DIFFERENCE;
use cheerflow_proto::status::Status;
use nostr::event::{Event, EventId, Kind, SignEvent};
use nostr::filter::Filter;
use nostr::key::Keys;
use nostr::message::{MachineReadablePrefix, RelayMessage};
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

/// How long after [`Relays::send`] a relay's `OK` still counts, though
/// nostr-sdk stopped waiting for it after 10 s. relay.primal.net has
/// answered six minutes late.
const LATE_ANSWERS: Duration = Duration::from_secs(15 * 60);

/// How long a failed send waits before saying so, in case it was a refusal
/// whose `OK` is on its way through the notifications.
const REFUSAL_GRACE: Duration = Duration::from_millis(250);

/// Events [`Relays::send`] sent that a relay hasn't answered yet, by event
/// and relay, with when each was sent and its kind.
type Unanswered = Arc<Mutex<HashMap<(EventId, RelayUrl), (Instant, Kind)>>>;

pub struct Relays {
    client: Client,
    keys: Keys,
    wraps: mpsc::Receiver<Event>,
    /// Every relay's answer to what [`Relays::publish_first`] sent,
    /// including those that came after it returned, until taken.
    answers: Option<mpsc::UnboundedReceiver<Answer>>,
    answer_to: mpsc::UnboundedSender<Answer>,
    unanswered: Unanswered,
}

/// One relay's answer to an event, and how long it took.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub relay: RelayUrl,
    pub event: EventId,
    pub kind: Kind,
    /// `Err` with why if the relay refused it, couldn't be reached, or
    /// didn't answer within nostr-sdk's wait for `OK` (10 s).
    pub result: Result<(), String>,
    /// The relay itself refused it, an `OK` that isn't, so sending it again
    /// won't help. Only known for what [`Relays::send`] sends: otherwise a
    /// refusal looks like any other failure.
    pub refused: bool,
    pub after: Duration,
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
        let (answer_to, answers) = mpsc::unbounded_channel();
        let unanswered = Unanswered::default();
        // Before subscribing, so no wrap is missed.
        let mut notifications = client.notifications();
        let (sender, wraps) = mpsc::channel(WRAP_QUEUE);
        let (late_to, waiting) = (answer_to.clone(), unanswered.clone());
        tokio::spawn(async move {
            while let Some(notification) = notifications.next().await {
                match notification {
                    ClientNotification::Event { event, .. } if event.kind == kind::WRAP => {
                        if sender.send(*event).await.is_err() {
                            break;
                        }
                    }
                    // Every `OK`, also those nostr-sdk no longer waits for.
                    ClientNotification::Message { relay_url, message } => {
                        if let RelayMessage::Ok {
                            event_id,
                            status,
                            message,
                        } = *message
                            && let Some(answer) =
                                ok_answer(&waiting, relay_url, event_id, status, &message)
                        {
                            let _ = late_to.send(answer);
                        }
                    }
                    _ => {}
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
            answers: Some(answers),
            answer_to,
            unanswered,
        })
    }

    /// The next wrap addressed to the service key, the first time any relay
    /// delivers it. `None` once the client has shut down.
    pub async fn next_wrap(&mut self) -> Option<Event> {
        self.wraps.recv().await
    }

    /// Every relay's answer to the events [`Relays::publish_first`] and
    /// [`Relays::send`] send, the first time it's called. Never closes while `self` lives: it holds
    /// a sender. Answers wait here until read, so a caller that doesn't read
    /// them shouldn't take them.
    pub fn take_answers(&mut self) -> Option<mpsc::UnboundedReceiver<Answer>> {
        self.answers.take()
    }

    /// Publishes `event` to `relays`, adding any the client doesn't have yet,
    /// and waits for each relay's `OK`: as long as the slowest relay takes,
    /// up to nostr-sdk's 10 s. The service uses [`Relays::publish_until`]
    /// instead, so a slow relay doesn't hold it up.
    pub async fn publish(&self, event: &Event, relays: &[RelayUrl]) -> anyhow::Result<Published> {
        self.add(relays).await?;
        let output = self.client.send_event(event).to(relays).await?;
        Ok(Published {
            accepted: output.success.into_keys().collect(),
            rejected: output.failed.into_iter().collect(),
        })
    }

    /// Publishes `event` to each of `relays` at once, and returns as soon as
    /// one accepts it, or once every relay has answered if none does. The
    /// rest answer in the background, through [`Relays::take_answers`] like
    /// every relay's answer. So one slow relay doesn't hold up the service:
    /// a relay that never answers takes nostr-sdk's 10 s to time out.
    pub async fn publish_first(
        &self,
        event: &Event,
        relays: &[RelayUrl],
    ) -> anyhow::Result<Published> {
        self.publish_until(event, relays, relays).await
    }

    /// As [`Relays::publish_first`], but returns only once one of `enough`
    /// accepts it (or every relay has answered): an endpoint needs one of the
    /// relays it lists, and is also sent to relays it no longer lists.
    pub async fn publish_until(
        &self,
        event: &Event,
        relays: &[RelayUrl],
        enough: &[RelayUrl],
    ) -> anyhow::Result<Published> {
        self.add(relays).await?;
        let (sender, mut answers) = mpsc::unbounded_channel();
        for relay in relays {
            let client = self.client.clone();
            let event = event.clone();
            let relay = relay.clone();
            let sender = sender.clone();
            let answer_to = self.answer_to.clone();
            tokio::spawn(async move {
                let started = Instant::now();
                let result = match client.send_event(&event).to([&relay]).await {
                    Ok(output) => match output.failed.into_values().next() {
                        Some(why) => Err(why),
                        None if output.success.is_empty() => Err("no answer".to_owned()),
                        None => Ok(()),
                    },
                    Err(error) => Err(error.to_string()),
                };
                let answer = Answer {
                    relay,
                    event: event.id,
                    kind: event.kind,
                    result,
                    refused: false,
                    after: started.elapsed(),
                };
                let _ = sender.send(answer.clone());
                let _ = answer_to.send(answer);
            });
        }
        drop(sender);
        let mut published = Published::default();
        while let Some(answer) = answers.recv().await {
            match answer.result {
                Ok(()) => {
                    let done = enough.contains(&answer.relay);
                    published.accepted.push(answer.relay);
                    if done {
                        break;
                    }
                }
                Err(why) => published.rejected.push((answer.relay, why)),
            }
        }
        Ok(published)
    }

    /// Sends `event` to each of `relays` in the background, and returns at
    /// once. Each relay's answer comes through [`Relays::take_answers`],
    /// once: its `OK`, even one that comes after nostr-sdk stopped waiting
    /// (up to [`LATE_ANSWERS`]), or else why there was none. A relay that
    /// doesn't answer in 10 s gives a failure that isn't `refused`, and may
    /// still accept it later.
    pub fn send(&self, event: &Event, relays: &[RelayUrl]) {
        for relay in relays {
            let client = self.client.clone();
            let event = event.clone();
            let relay = relay.clone();
            let answer_to = self.answer_to.clone();
            let unanswered = self.unanswered.clone();
            tokio::spawn(async move {
                let key = (event.id, relay.clone());
                // Timed from the first send, if this is again.
                let started = {
                    let mut unanswered = unanswered.lock().expect("unanswered lock");
                    unanswered.retain(|_, (sent, _)| sent.elapsed() < LATE_ANSWERS);
                    unanswered
                        .entry(key.clone())
                        .or_insert((Instant::now(), event.kind))
                        .0
                };
                let result = match add(&client, std::slice::from_ref(&relay)).await {
                    Ok(()) => match client.send_event(&event).to([&relay]).await {
                        Ok(output) => match output.failed.into_values().next() {
                            Some(why) => Err(why),
                            None if output.success.is_empty() => Err("no answer".to_owned()),
                            None => Ok(()),
                        },
                        Err(error) => Err(error.to_string()),
                    },
                    Err(error) => Err(format!("{error:#}")),
                };
                if result.is_err() {
                    // A refusal reaches nostr-sdk's waiter just before the
                    // notifications: let the `OK` be passed on as one.
                    tokio::time::sleep(REFUSAL_GRACE).await;
                }
                let answered = {
                    let mut unanswered = unanswered.lock().expect("unanswered lock");
                    match result {
                        // Answered unless the `OK` was already passed on.
                        Ok(()) => unanswered.remove(&key).is_some(),
                        // Kept, for a late `OK`; unless a refusal was
                        // already passed on.
                        Err(_) => unanswered.contains_key(&key),
                    }
                };
                if answered {
                    let _ = answer_to.send(Answer {
                        relay,
                        event: event.id,
                        kind: event.kind,
                        result,
                        refused: false,
                        after: started.elapsed(),
                    });
                }
            });
        }
    }

    /// Adds and connects any of `relays` the client doesn't have yet.
    async fn add(&self, relays: &[RelayUrl]) -> anyhow::Result<()> {
        add(&self.client, relays).await
    }

    /// Publishes an `accepting` status, valid for [`STATUS_VALIDITY`], to
    /// every relay, returning once one takes it ([`Relays::publish_first`]).
    pub async fn heartbeat(&self, now: Timestamp) -> anyhow::Result<Published> {
        let expiration = Timestamp::from_secs(now.as_secs() + STATUS_VALIDITY);
        let status = Status::accepting(self.keys.public_key(), now, expiration);
        let event = self.keys.sign_event(status.to_unsigned())?;
        let relays: Vec<RelayUrl> = self.client.relays().await.into_keys().collect();
        self.publish_first(&event, &relays).await
    }

    /// Publishes a `paused` status, which has no expiration, to every relay,
    /// returning once one takes it.
    pub async fn pause(&self, now: Timestamp) -> anyhow::Result<Published> {
        let status = Status::paused(self.keys.public_key(), now);
        let event = self.keys.sign_event(status.to_unsigned())?;
        let relays: Vec<RelayUrl> = self.client.relays().await.into_keys().collect();
        self.publish_first(&event, &relays).await
    }

    /// Shuts the client down in the background, and returns at once. It
    /// waits for sends still waiting on a relay's `OK` (nostr-sdk holds
    /// its relays while it waits, up to 10 s), so stopping mustn't.
    pub async fn shutdown(self) {
        tokio::spawn(async move { self.client.shutdown().await });
    }
}

/// Adds and connects any of `relays` `client` doesn't have yet.
async fn add(client: &Client, relays: &[RelayUrl]) -> anyhow::Result<()> {
    for relay in relays {
        if client.add_relay(relay).await? {
            client.connect_relay(relay).await?;
        }
    }
    Ok(())
}

/// The answer a relay's `OK` gives to an event [`Relays::send`] sent, if
/// it's still waiting for one and this is it. A refusal that may pass on
/// another try (`auth-required`, which nostr-sdk answers and sends again;
/// `rate-limited`; `error`) isn't an answer: nostr-sdk's own result, or a
/// later `OK`, is.
fn ok_answer(
    unanswered: &Unanswered,
    relay: RelayUrl,
    event: EventId,
    accepted: bool,
    message: &str,
) -> Option<Answer> {
    if !accepted
        && matches!(
            MachineReadablePrefix::parse(message),
            Some(
                MachineReadablePrefix::AuthRequired
                    | MachineReadablePrefix::RateLimited
                    | MachineReadablePrefix::Error
            )
        )
    {
        return None;
    }
    let key = (event, relay);
    let (sent, kind) = unanswered.lock().expect("unanswered lock").remove(&key)?;
    let (event, relay) = key;
    Some(Answer {
        relay,
        event,
        kind,
        result: if accepted {
            Ok(())
        } else {
            Err(message.to_owned())
        },
        refused: !accepted,
        after: sent.elapsed(),
    })
}
