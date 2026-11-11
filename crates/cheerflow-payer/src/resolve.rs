//! Resolving a cheer link (`cheerflow-spa.md` §3.1, §3.2): the newest
//! endpoint its relays have, whether the streamer seems to be accepting
//! cheers, and whether the linked stream has ended.

use std::time::Duration;

use cheerflow_proto::endpoint::Endpoint;
use cheerflow_proto::kind;
use cheerflow_proto::status::Status;
use nostr::event::{Event, Kind};
use nostr::filter::Filter;
use nostr::key::PublicKey;
use nostr::nips::nip01::Coordinate;
use nostr::types::{RelayUrl, Timestamp};
use nostr_sdk::client::Client;

use crate::link::{Link, Target};

/// How long each fetch waits for relays.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// NIP-65 relay lists.
const RELAY_LIST: Kind = Kind::from_u16(10002);

/// A link, resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub endpoint: Endpoint,
    /// The endpoint's signed event, kept with the payment history.
    pub event: Event,
    /// An unexpired `accepting` status was found. Anything else means
    /// "probably not accepting"; the viewer may still try.
    pub accepting: bool,
    /// The linked live event's state, if the link names one and it was
    /// found.
    pub live: Option<LiveState>,
}

/// A NIP-53 live event's `status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveState {
    Planned,
    Live,
    Ended,
    /// Missing or unknown.
    Unknown,
}

/// Why a link can't be resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveError {
    /// The link gives no relays to look on.
    NoRelays,
    /// No valid endpoint on the relays.
    NotFound,
    /// The newest endpoint has expired.
    Expired,
    /// The live event (`live=` with no `e=`) wasn't found or names no
    /// endpoint.
    NoLiveEndpoint,
    /// The live event names an endpoint whose author isn't one of its
    /// hosts.
    NotAHost,
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ResolveError::NoRelays => "this link doesn't say where to find the streamer",
            ResolveError::NotFound => "the streamer's cheer settings weren't found",
            ResolveError::Expired => "this cheer link has expired",
            ResolveError::NoLiveEndpoint => "this live stream doesn't take cheers here",
            ResolveError::NotAHost => "this live stream names someone else's cheer settings",
        })
    }
}

impl std::error::Error for ResolveError {}

/// The version of the endpoint at `coordinate` with the greatest
/// `created_at`, among `events` that are valid endpoints by its author.
/// Older versions may name a replaced service key.
pub fn newest_endpoint(events: &[Event], coordinate: &Coordinate) -> Option<(Endpoint, Event)> {
    events
        .iter()
        .filter_map(|event| Some((Endpoint::from_event(event).ok()?, event)))
        .filter(|(endpoint, _)| {
            endpoint.identity == coordinate.public_key
                && endpoint.identifier == coordinate.identifier
        })
        .max_by_key(|(endpoint, _)| endpoint.created_at)
        .map(|(endpoint, event)| (endpoint, event.clone()))
}

/// Whether the newest valid status by `service` among `events` is an
/// unexpired `accepting`.
pub fn is_accepting(events: &[Event], service: PublicKey, now: Timestamp) -> bool {
    events
        .iter()
        .filter_map(|event| Status::from_event(event).ok())
        .filter(|status| status.service == service)
        .max_by_key(|status| status.created_at)
        .is_some_and(|status| status.is_accepting(now))
}

/// A live event, as far as cheering needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveEvent {
    pub state: LiveState,
    /// Its `p` tags with the role `Host`.
    pub hosts: Vec<PublicKey>,
    /// The endpoint its `cheer` tag names, with a relay hint.
    pub cheer: Option<(Coordinate, Option<RelayUrl>)>,
}

/// The newest valid version of the live event at `coordinate` among
/// `events`.
pub fn newest_live_event(events: &[Event], coordinate: &Coordinate) -> Option<LiveEvent> {
    let event = events
        .iter()
        .filter(|event| {
            event.kind == kind::LIVE_EVENT
                && event.pubkey == coordinate.public_key
                && event.tags.identifier().as_deref() == Some(coordinate.identifier.as_str())
                && event.verify().is_ok()
        })
        .max_by_key(|event| event.created_at)?;
    let mut live = LiveEvent {
        state: LiveState::Unknown,
        hosts: Vec::new(),
        cheer: None,
    };
    for tag in event.tags.iter() {
        match tag.as_slice() {
            [name, status, ..] if name == "status" => {
                live.state = match status.as_str() {
                    "planned" => LiveState::Planned,
                    "live" => LiveState::Live,
                    "ended" => LiveState::Ended,
                    _ => LiveState::Unknown,
                };
            }
            [name, key, _, role, ..] if name == "p" && role.eq_ignore_ascii_case("host") => {
                if let Ok(key) = PublicKey::from_hex(key) {
                    live.hosts.push(key);
                }
            }
            [name, address, rest @ ..] if name == "cheer" && live.cheer.is_none() => {
                if let Ok(coordinate) = Coordinate::parse(address)
                    && coordinate.kind == kind::ENDPOINT
                {
                    let relay = rest.first().and_then(|url| RelayUrl::parse(url).ok());
                    live.cheer = Some((coordinate, relay));
                }
            }
            _ => {}
        }
    }
    Some(live)
}

/// The write relays in `author`'s newest NIP-65 relay list among `events`:
/// `r` tags marked `write` or not marked.
pub fn write_relays(events: &[Event], author: PublicKey) -> Vec<RelayUrl> {
    let Some(list) = events
        .iter()
        .filter(|event| {
            event.kind == RELAY_LIST && event.pubkey == author && event.verify().is_ok()
        })
        .max_by_key(|event| event.created_at)
    else {
        return Vec::new();
    };
    list.tags
        .iter()
        .filter_map(|tag| match tag.as_slice() {
            [name, url] if name == "r" => RelayUrl::parse(url).ok(),
            [name, url, marker, ..] if name == "r" && marker == "write" => {
                RelayUrl::parse(url).ok()
            }
            _ => None,
        })
        .collect()
}

/// Resolves `link` (`cheerflow-spa.md` §3.1, §3.2): the endpoint from the
/// link's relay hints and the streamer's NIP-65 write relays, then its
/// status from the endpoint's relays, and the live event's state.
pub async fn resolve(link: &Link, now: Timestamp) -> Result<Resolved, ResolveError> {
    let client = Client::default();
    let live_hints: Vec<RelayUrl> = link
        .live
        .as_ref()
        .map(|naddr| naddr.relays.clone())
        .unwrap_or_default();

    // The live event first if it is what names the endpoint.
    let mut live_event = None;
    let (coordinate, hints) = match &link.target {
        Target::Endpoint(naddr) => (naddr.coordinate.clone(), naddr.relays.clone()),
        Target::Default { identity, relays } => (
            Coordinate::new(kind::ENDPOINT, *identity).identifier(""),
            relays.clone(),
        ),
        Target::FromLive => {
            let live = link.live_event().expect("FromLive has a live event");
            let events = fetch(&client, &live_hints, live_filter(live)).await;
            let event = newest_live_event(&events, live).ok_or(ResolveError::NoLiveEndpoint)?;
            let (coordinate, relay) = event.cheer.clone().ok_or(ResolveError::NoLiveEndpoint)?;
            if !event.hosts.contains(&coordinate.public_key) {
                return Err(ResolveError::NotAHost);
            }
            live_event = Some(event);
            let mut hints: Vec<RelayUrl> = relay.into_iter().collect();
            hints.extend(live_hints.iter().cloned());
            (coordinate, hints)
        }
    };
    if hints.is_empty() {
        return Err(ResolveError::NoRelays);
    }

    let endpoint_filter = Filter::new()
        .kind(kind::ENDPOINT)
        .author(coordinate.public_key)
        .identifier(coordinate.identifier.clone());
    let relay_list_filter = Filter::new().kind(RELAY_LIST).author(coordinate.public_key);
    let mut events = fetch(
        &client,
        &hints,
        vec![endpoint_filter.clone(), relay_list_filter],
    )
    .await;
    let more: Vec<RelayUrl> = write_relays(&events, coordinate.public_key)
        .into_iter()
        .filter(|relay| !hints.contains(relay))
        .collect();
    if !more.is_empty() {
        events.extend(fetch(&client, &more, vec![endpoint_filter]).await);
    }
    let (endpoint, event) = newest_endpoint(&events, &coordinate).ok_or(ResolveError::NotFound)?;
    if endpoint.is_expired(now) {
        return Err(ResolveError::Expired);
    }

    let status_filter = Filter::new().kind(kind::STATUS).author(endpoint.service);
    let statuses = fetch(&client, &endpoint.relays, vec![status_filter]).await;
    let accepting = is_accepting(&statuses, endpoint.service, now);

    let live = match (live_event, link.live_event()) {
        (Some(event), _) => Some(event.state),
        (None, Some(live)) => {
            let mut relays = live_hints.clone();
            relays.extend(endpoint.relays.iter().cloned());
            let events = fetch(&client, &relays, live_filter(live)).await;
            newest_live_event(&events, live).map(|event| event.state)
        }
        (None, None) => None,
    };
    client.shutdown().await;
    Ok(Resolved {
        endpoint,
        event,
        accepting,
        live,
    })
}

fn live_filter(live: &Coordinate) -> Vec<Filter> {
    vec![
        Filter::new()
            .kind(kind::LIVE_EVENT)
            .author(live.public_key)
            .identifier(live.identifier.clone()),
    ]
}

/// Events matching `filters` from `relays`, adding them to the client.
/// Relays that fail are skipped: the others may have what's needed.
pub(crate) async fn fetch(
    client: &Client,
    relays: &[RelayUrl],
    filters: Vec<Filter>,
) -> Vec<Event> {
    for relay in relays {
        let _ = client.add_relay(relay).await;
    }
    client.connect().and_wait(FETCH_TIMEOUT).await;
    let target: Vec<(RelayUrl, Vec<Filter>)> = relays
        .iter()
        .map(|relay| (relay.clone(), filters.clone()))
        .collect();
    client
        .fetch_events(target)
        .timeout(FETCH_TIMEOUT)
        .await
        .map(|events| events.into_iter().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use nostr::key::Keys;

    use super::*;
    use crate::{signed, test_keys};

    fn endpoint_event(identity: &Keys, service: &Keys, d: &str, at: u64) -> Event {
        let service = service.public_key().to_hex();
        signed(
            identity,
            kind::ENDPOINT,
            at,
            &[
                &["d", d],
                &["p", &service, "", "service"],
                &["relay", "wss://relay.example"],
                &["method", "lightning"],
            ],
        )
    }

    #[test]
    fn takes_the_newest_endpoint_by_its_author() {
        let (identity, old, new) = (test_keys(1), test_keys(2), test_keys(3));
        let coordinate = Coordinate::new(kind::ENDPOINT, identity.public_key()).identifier("main");
        let impostor = endpoint_event(&test_keys(9), &test_keys(9), "main", 300);
        let mut tampered = endpoint_event(&identity, &test_keys(8), "main", 400);
        tampered.content = "changed".to_owned();
        let events = vec![
            endpoint_event(&identity, &old, "main", 100),
            endpoint_event(&identity, &new, "main", 200),
            endpoint_event(&identity, &test_keys(7), "other", 500),
            impostor,
            tampered,
        ];
        let (endpoint, event) = newest_endpoint(&events, &coordinate).unwrap();
        assert_eq!(endpoint.service, new.public_key());
        assert_eq!(event, events[1]);
        assert_eq!(newest_endpoint(&events[2..], &coordinate), None);
    }

    #[test]
    fn only_a_current_accepting_status_counts() {
        let service = test_keys(2);
        let status = |state: &str, at: u64, expiration: Option<u64>| {
            let expiration = expiration.map(|e| e.to_string());
            let mut tags: Vec<&[&str]> = Vec::new();
            let state_tag = ["state", state];
            tags.push(&state_tag);
            let expiration_tag;
            if let Some(expiration) = &expiration {
                expiration_tag = ["expiration", expiration.as_str()];
                tags.push(&expiration_tag);
            }
            signed(&service, kind::STATUS, at, &tags)
        };
        let key = service.public_key();
        let now = Timestamp::from_secs(1_000);
        let accepting = status("accepting", 900, Some(1_800));
        assert!(is_accepting(std::slice::from_ref(&accepting), key, now));
        assert!(!is_accepting(&[], key, now));
        assert!(!is_accepting(
            &[status("accepting", 100, Some(999))],
            key,
            now
        ));
        assert!(!is_accepting(
            &[accepting.clone(), status("paused", 950, None)],
            key,
            now
        ));
        assert!(!is_accepting(&[accepting], test_keys(3).public_key(), now));
    }

    #[test]
    fn reads_a_live_event() {
        let host = test_keys(1);
        let platform = test_keys(5);
        let coordinate = Coordinate::new(kind::LIVE_EVENT, platform.public_key()).identifier("s");
        let endpoint = format!("32842:{}:main", host.public_key().to_hex());
        let host_hex = host.public_key().to_hex();
        let event = |at, status: &str| {
            signed(
                &platform,
                kind::LIVE_EVENT,
                at,
                &[
                    &["d", "s"],
                    &["status", status],
                    &["p", &host_hex, "", "Host"],
                    &["p", &test_keys(6).public_key().to_hex(), "", "Speaker"],
                    &["cheer", &endpoint, "wss://relay.example"],
                ],
            )
        };
        let live =
            newest_live_event(&[event(100, "live"), event(200, "ended")], &coordinate).unwrap();
        assert_eq!(live.state, LiveState::Ended);
        assert_eq!(live.hosts, vec![host.public_key()]);
        let (cheer, relay) = live.cheer.unwrap();
        assert_eq!(cheer.public_key, host.public_key());
        assert_eq!(cheer.identifier, "main");
        assert_eq!(relay.unwrap().as_str(), "wss://relay.example");
    }

    #[test]
    fn reads_write_relays() {
        let author = test_keys(1);
        let list = signed(
            &author,
            RELAY_LIST,
            100,
            &[
                &["r", "wss://both.example"],
                &["r", "wss://write.example", "write"],
                &["r", "wss://read.example", "read"],
            ],
        );
        let relays: Vec<String> = write_relays(&[list], author.public_key())
            .into_iter()
            .map(|relay| relay.as_str().trim_end_matches('/').to_owned())
            .collect();
        assert_eq!(relays, ["wss://both.example", "wss://write.example"]);
    }
}
