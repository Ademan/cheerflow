//! Sending a request and waiting for its reply (`cheerflow-spa.md` §3.4 to
//! §3.6): fresh payer and reply keys for each request, NIP-42 AUTH only
//! with the reply key, the subscription made before the request is
//! published, and proof of work when asked.

use std::pin::Pin;
use std::time::Duration;

use cheerflow_proto::amount::Amount;
use cheerflow_proto::endpoint::Endpoint;
use cheerflow_proto::kind;
use cheerflow_proto::receipt::Acknowledgement;
use cheerflow_proto::reply::{Reply, ReplyBody};
use cheerflow_proto::request::{MAX_CLOCK_DIFFERENCE, Request};
use cheerflow_proto::wrap::{self, Randomness, SEAL_TWEAK_SECONDS};
use futures_util::stream::{Stream, StreamExt};
use nostr::event::{Event, EventId};
use nostr::filter::Filter;
use nostr::key::Keys;
use nostr::nips::nip01::Coordinate;
use nostr::types::{RelayUrl, Timestamp};
use nostr_sdk::authenticator::SignerAuthenticator;
use nostr_sdk::client::{Client, ClientNotification};

use crate::clock::Clock;
use crate::pow::{Miner, mine_wrap};

/// How long to wait for the endpoint's relays to connect before
/// subscribing and publishing anyway.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// No reply this long after sending: "Still waiting…".
pub const STILL_WAITING: Duration = Duration::from_secs(15);

/// No reply this long after sending: give up.
pub const GIVE_UP: Duration = Duration::from_secs(45);

/// What the viewer asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
    pub amount: Amount,
    pub name: Option<String>,
    pub message: String,
    /// The live event the viewer is cheering from.
    pub live_event: Option<Coordinate>,
}

/// Why a request couldn't be sent.
#[derive(Debug)]
pub enum SendError {
    /// Building or sealing the request failed.
    Protocol(cheerflow_proto::Error),
    Pow(String),
    Relay(nostr_sdk::error::Error),
    /// No relay took the request, with each relay's reason.
    NotPublished(Vec<(RelayUrl, String)>),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendError::Protocol(error) => write!(f, "couldn't build the request: {error}"),
            SendError::Pow(error) => write!(f, "proof of work failed: {error}"),
            SendError::Relay(error) => write!(f, "relay error: {error}"),
            SendError::NotPublished(failed) => {
                f.write_str("no relay took the request")?;
                for (relay, reason) in failed {
                    write!(f, "; {relay}: {reason}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for SendError {}

/// Something received for a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Received {
    /// The request's reply: an invoice or an error. Only the first that
    /// passes the checks is given.
    Reply(Reply),
    /// A payment acknowledgement (§3.9), its receipt not yet checked.
    Acknowledgement(Acknowledgement),
}

/// A request sent, waiting for what comes back.
pub struct Pending {
    client: Client,
    notifications: Pin<Box<dyn Stream<Item = ClientNotification> + Send>>,
    reply_keys: Keys,
    endpoint: Endpoint,
    /// The request id.
    pub request: EventId,
    /// Relays that took the request.
    pub accepted: Vec<RelayUrl>,
    replied: bool,
}

/// Sends `draft` to `endpoint`'s service: a request from a fresh payer key,
/// with a fresh reply key, subscribed on the endpoint's relays before it is
/// published. Mines `pow` bits on the wrap first if given; the endpoint's
/// own `pow` is used if that is more.
pub async fn send(
    endpoint: &Endpoint,
    draft: &Draft,
    clock: Clock,
    pow: Option<u8>,
    miner: &mut impl Miner,
) -> Result<Pending, SendError> {
    let payer = Keys::generate();
    let reply_keys = Keys::generate();
    let now = clock.current();
    let request = Request {
        payer: payer.public_key(),
        created_at: now,
        service: endpoint.service,
        endpoint: endpoint.coordinate(),
        reply_key: reply_keys.public_key(),
        amount: draft.amount,
        name: draft.name.clone(),
        live_event: draft.live_event.clone(),
        message: draft.message.clone(),
    };
    let rumor = request.to_rumor();
    let request_id = rumor.compute_id();
    let mut unsigned = wrap::seal_and_wrap(
        &payer,
        rumor,
        endpoint.service,
        now,
        &Randomness::generate(),
    )
    .map_err(SendError::Protocol)?;
    let bits = pow.max(endpoint.pow).unwrap_or(0);
    if bits > 0 {
        unsigned = mine_wrap(unsigned, bits, clock, miner)
            .await
            .map_err(SendError::Pow)?;
    }
    let wrap = unsigned.sign(&wrap::random_bytes());

    // Relays that ask for AUTH get the reply key, never the payer key.
    let client = Client::builder()
        .authenticator(SignerAuthenticator::new(reply_keys.clone()))
        .build();
    for relay in &endpoint.relays {
        client.add_relay(relay).await.map_err(SendError::Relay)?;
    }
    client.connect().and_wait(CONNECT_TIMEOUT).await;
    let notifications = client.notifications();
    let replies = Filter::new()
        .kind(kind::WRAP)
        .pubkey(reply_keys.public_key())
        .since(Timestamp::from_secs(
            now.as_secs().saturating_sub(MAX_CLOCK_DIFFERENCE),
        ));
    // Acknowledgements are stored wraps, dated up to two days back.
    let acknowledgements = Filter::new()
        .kind(kind::STORED_WRAP)
        .pubkey(reply_keys.public_key())
        .since(Timestamp::from_secs(
            now.as_secs()
                .saturating_sub(SEAL_TWEAK_SECONDS + MAX_CLOCK_DIFFERENCE),
        ));
    client
        .subscribe(vec![replies, acknowledgements])
        .await
        .map_err(SendError::Relay)?;

    let output = client
        .send_event(&wrap)
        .to(endpoint.relays.clone())
        .await
        .map_err(SendError::Relay)?;
    if output.success.is_empty() {
        client.shutdown().await;
        return Err(SendError::NotPublished(output.failed.into_iter().collect()));
    }
    Ok(Pending {
        client,
        notifications,
        reply_keys,
        endpoint: endpoint.clone(),
        request: request_id,
        accepted: output.success.into_keys().collect(),
        replied: false,
    })
}

impl Pending {
    /// The next reply or acknowledgement for the request that passes the
    /// checks (§3.7 required checks, §3.9), waiting at most `wait`. Others
    /// are dropped silently. `None` if nothing came.
    pub async fn next(&mut self, wait: Duration) -> Option<Received> {
        let notifications = &mut self.notifications;
        let (keys, service, request) = (&self.reply_keys, self.endpoint.service, self.request);
        let replied = &mut self.replied;
        let found = async {
            while let Some(notification) = notifications.next().await {
                let ClientNotification::Event { event, .. } = notification else {
                    continue;
                };
                if let Some(received) = check(&event, keys, service, request, *replied) {
                    if matches!(received, Received::Reply(_)) {
                        *replied = true;
                    }
                    return Some(received);
                }
            }
            None
        };
        async_utility::time::timeout(Some(wait), found)
            .await
            .flatten()
    }

    /// The reply key, kept to fetch acknowledgements later (§3.9).
    pub fn reply_keys(&self) -> &Keys {
        &self.reply_keys
    }

    pub async fn close(self) {
        self.client.shutdown().await;
    }
}

/// `event` opened and checked as something for `request`, if it is one.
/// After the first reply, further replies are ignored.
fn check(
    event: &Event,
    keys: &Keys,
    service: nostr::key::PublicKey,
    request: EventId,
    replied: bool,
) -> Option<Received> {
    let opened = wrap::open(keys, event).ok()?;
    if opened.rumor.kind == kind::REPLY {
        if replied {
            return None;
        }
        return opened.reply_for(service, request).ok().map(Received::Reply);
    }
    if opened.rumor.kind == kind::ACKNOWLEDGEMENT {
        return opened
            .acknowledgement_for(service, request)
            .ok()
            .map(Received::Acknowledgement);
    }
    None
}

/// Whether a reply is an invoice.
pub fn is_invoice(reply: &Reply) -> bool {
    matches!(reply.body, ReplyBody::Invoice(_))
}

#[cfg(test)]
mod tests {
    use cheerflow_proto::reply::{ErrorCode, ErrorReply};
    use cheerflow_proto::request::ReplyTarget;
    use cheerflow_proto::wrap::seal_and_wrap;

    use super::*;
    use crate::test_keys;

    fn reply_wrap(from: &Keys, to: &Keys, request: EventId, kind_code: ErrorCode) -> Event {
        let target = ReplyTarget {
            request,
            payer: test_keys(3).public_key(),
            reply_key: to.public_key(),
            service: from.public_key(),
        };
        let reply = Reply::error(
            &target,
            Timestamp::now(),
            ErrorReply {
                code: kind_code,
                retry_after: None,
                message: String::new(),
            },
        );
        seal_and_wrap(
            from,
            reply.to_rumor(),
            to.public_key(),
            Timestamp::now(),
            &Randomness::generate(),
        )
        .unwrap()
        .sign(&[1; 32])
    }

    #[test]
    fn takes_only_the_services_reply_to_this_request() {
        let (service, reply_keys, other) = (test_keys(2), test_keys(4), test_keys(9));
        let request = EventId::from_byte_array([0; 32]);
        let good = reply_wrap(&service, &reply_keys, request, ErrorCode::Busy);
        let received = check(&good, &reply_keys, service.public_key(), request, false);
        assert!(matches!(received, Some(Received::Reply(_))));
        // Already replied: later replies are ignored.
        assert_eq!(
            check(&good, &reply_keys, service.public_key(), request, true),
            None
        );
        // Sealed by another key.
        let forged = reply_wrap(&other, &reply_keys, request, ErrorCode::Busy);
        assert_eq!(
            check(&forged, &reply_keys, service.public_key(), request, false),
            None
        );
        // For another request.
        let elsewhere = EventId::from_byte_array([1; 32]);
        assert_eq!(
            check(&good, &reply_keys, service.public_key(), elsewhere, false),
            None
        );
        // Not for this reply key.
        assert_eq!(
            check(&good, &other, service.public_key(), request, false),
            None
        );
    }
}
