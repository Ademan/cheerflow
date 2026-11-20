//! Resolving a cheer link (`cheerflow-spa.md` §3.1, §3.2): the newest
//! endpoint its relays have, whether the streamer seems to be accepting
//! cheers, and whether the linked stream has ended; and folding in newer
//! versions of them as they arrive (§3.2.1, `crate::watch`).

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
    /// The service's newest status, if one was found.
    pub status: Option<Status>,
    /// The linked live event, if the link names one and it was found.
    pub live: Option<LiveEvent>,
    /// The streamer's newest profile on the endpoint's relays, if one was
    /// found.
    pub profile: Option<Profile>,
}

/// The longest streamer name the page shows whole, in characters.
pub const NAME_SHOWN: usize = 60;

/// The streamer's profile (`kind:0`), as far as the page shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub created_at: Timestamp,
    /// `display_name`, else `name` (NIP-24), as plain text on one line;
    /// `None` if neither is set.
    pub name: Option<String>,
}

/// What an event did to a [`Resolved`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Nothing: not newer, not valid, or not about this link.
    None,
    /// Something shown changed.
    Changed,
    /// The endpoint now names another service key or other relays, so
    /// what is watched, and where, must follow.
    Moved,
}

impl Resolved {
    /// Whether the service's newest status is an unexpired `accepting`.
    /// Anything else means "probably not accepting"; the viewer may still
    /// try.
    pub fn accepting(&self, now: Timestamp) -> bool {
        self.status
            .as_ref()
            .is_some_and(|status| status.is_accepting(now))
    }

    /// The streamer's name to show, if their profile has one: whitespace
    /// runs (newlines included) become one space, control characters go,
    /// and a name longer than [`NAME_SHOWN`] is cut with an ellipsis.
    pub fn streamer_name(&self) -> Option<String> {
        let name = self.profile.as_ref()?.name.as_deref()?;
        let name = name
            .split_whitespace()
            .map(|word| word.chars().filter(|c| !c.is_control()).collect::<String>())
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if name.is_empty() {
            return None;
        }
        if name.chars().count() <= NAME_SHOWN {
            return Some(name);
        }
        let cut: String = name.chars().take(NAME_SHOWN - 1).collect();
        Some(format!("{}…", cut.trim_end()))
    }

    /// The linked live event's state, if it was found.
    pub fn live_state(&self) -> Option<LiveState> {
        self.live.as_ref().map(|live| live.state.clone())
    }

    /// When [`Resolved::accepting`] or the endpoint's expiry next changes
    /// with no new event: the `accepting` status's or the endpoint's
    /// expiration, whichever is next.
    pub fn next_deadline(&self, now: Timestamp) -> Option<Timestamp> {
        let status = self
            .status
            .as_ref()
            .filter(|status| status.is_accepting(now))
            .and_then(|status| status.expiration);
        let endpoint = self
            .endpoint
            .expiration
            .filter(|_| !self.endpoint.is_expired(now));
        status.into_iter().chain(endpoint).min()
    }

    /// Folds in `event` if it is a newer valid version of the endpoint,
    /// of its service's status, of the streamer's profile, or of the live
    /// event at `live`
    /// (`cheerflow-spa.md` §3.2.1). A new service key drops the old key's
    /// status.
    pub fn apply(&mut self, event: &Event, live: Option<&Coordinate>) -> Change {
        let events = std::slice::from_ref(event);
        if event.kind == kind::ENDPOINT {
            let Some((endpoint, event)) = newest_endpoint(events, &self.endpoint.coordinate())
            else {
                return Change::None;
            };
            if endpoint.created_at <= self.endpoint.created_at {
                return Change::None;
            }
            let new_service = endpoint.service != self.endpoint.service;
            let moved = new_service || endpoint.relays != self.endpoint.relays;
            if new_service {
                self.status = None;
            }
            self.endpoint = endpoint;
            self.event = event;
            if moved {
                Change::Moved
            } else {
                Change::Changed
            }
        } else if event.kind == kind::STATUS {
            let Some(status) = newest_status(events, self.endpoint.service) else {
                return Change::None;
            };
            if self
                .status
                .as_ref()
                .is_some_and(|current| current.created_at >= status.created_at)
            {
                return Change::None;
            }
            self.status = Some(status);
            Change::Changed
        } else if event.kind == Kind::Metadata {
            let Some(profile) = newest_profile(events, self.endpoint.identity) else {
                return Change::None;
            };
            if self
                .profile
                .as_ref()
                .is_some_and(|current| current.created_at >= profile.created_at)
            {
                return Change::None;
            }
            let changed = self.profile.as_ref().map(|current| &current.name) != Some(&profile.name);
            self.profile = Some(profile);
            if changed {
                Change::Changed
            } else {
                Change::None
            }
        } else if event.kind == kind::LIVE_EVENT {
            let Some(found) = live.and_then(|live| newest_live_event(events, live)) else {
                return Change::None;
            };
            if self
                .live
                .as_ref()
                .is_some_and(|current| current.created_at >= found.created_at)
            {
                return Change::None;
            }
            self.live = Some(found);
            Change::Changed
        } else {
            Change::None
        }
    }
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

/// The newest valid status by `service` among `events`.
pub fn newest_status(events: &[Event], service: PublicKey) -> Option<Status> {
    events
        .iter()
        .filter_map(|event| Status::from_event(event).ok())
        .filter(|status| status.service == service)
        .max_by_key(|status| status.created_at)
}

/// The newest valid profile by `identity` among `events`. A profile whose
/// content isn't a JSON object counts, with no name.
pub fn newest_profile(events: &[Event], identity: PublicKey) -> Option<Profile> {
    let event = events
        .iter()
        .filter(|event| {
            event.kind == Kind::Metadata && event.pubkey == identity && event.verify().is_ok()
        })
        .max_by_key(|event| event.created_at)?;
    let content: serde_json::Value = serde_json::from_str(&event.content).unwrap_or_default();
    let field = |name: &str| {
        content[name]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    Some(Profile {
        created_at: event.created_at,
        name: field("display_name").or_else(|| field("name")),
    })
}

/// A live event, as far as cheering needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveEvent {
    pub created_at: Timestamp,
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
        created_at: event.created_at,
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
    let profile_filter = Filter::new().kind(Kind::Metadata).author(endpoint.identity);
    let found = fetch(
        &client,
        &endpoint.relays,
        vec![status_filter, profile_filter],
    )
    .await;
    let status = newest_status(&found, endpoint.service);
    let profile = newest_profile(&found, endpoint.identity);

    let live = match (live_event, link.live_event()) {
        (Some(event), _) => Some(event),
        (None, Some(live)) => {
            let events = fetch(
                &client,
                &live_relays(&live_hints, &endpoint),
                live_filter(live),
            )
            .await;
            newest_live_event(&events, live)
        }
        (None, None) => None,
    };
    client.shutdown().await;
    Ok(Resolved {
        endpoint,
        event,
        status,
        live,
        profile,
    })
}

/// Where the live event is looked for: the link's hints for it, then the
/// endpoint's relays.
pub(crate) fn live_relays(hints: &[RelayUrl], endpoint: &Endpoint) -> Vec<RelayUrl> {
    let mut relays = hints.to_vec();
    for relay in &endpoint.relays {
        if !relays.contains(relay) {
            relays.push(relay.clone());
        }
    }
    relays
}

pub(crate) fn live_filter(live: &Coordinate) -> Vec<Filter> {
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
        let status =
            |state: &str, at: u64, expiration| status_event(&service, state, at, expiration);
        let key = service.public_key();
        let now = Timestamp::from_secs(1_000);
        let is_accepting = |events: &[Event], key| {
            newest_status(events, key).is_some_and(|status| status.is_accepting(now))
        };
        let accepting = status("accepting", 900, Some(1_800));
        assert!(is_accepting(std::slice::from_ref(&accepting), key));
        assert!(!is_accepting(&[], key));
        assert!(!is_accepting(&[status("accepting", 100, Some(999))], key));
        assert!(!is_accepting(
            &[accepting.clone(), status("paused", 950, None)],
            key
        ));
        assert!(!is_accepting(&[accepting], test_keys(3).public_key()));
    }

    fn status_event(service: &Keys, state: &str, at: u64, expiration: Option<u64>) -> Event {
        let expiration = expiration.map(|e| e.to_string());
        let mut tags: Vec<&[&str]> = Vec::new();
        let state_tag = ["state", state];
        tags.push(&state_tag);
        let expiration_tag;
        if let Some(expiration) = &expiration {
            expiration_tag = ["expiration", expiration.as_str()];
            tags.push(&expiration_tag);
        }
        signed(service, kind::STATUS, at, &tags)
    }

    fn resolved(identity: &Keys, service: &Keys, at: u64) -> Resolved {
        let event = endpoint_event(identity, service, "main", at);
        Resolved {
            endpoint: Endpoint::from_event(&event).unwrap(),
            event,
            status: None,
            live: None,
            profile: None,
        }
    }

    fn profile_event(identity: &Keys, content: &str, at: u64) -> Event {
        use nostr::event::{SignEvent, UnsignedEvent};
        let unsigned = UnsignedEvent::new(
            identity.public_key(),
            Timestamp::from_secs(at),
            Kind::Metadata,
            Vec::new(),
            content,
        );
        identity.sign_event(unsigned).unwrap()
    }

    #[test]
    fn names_the_streamer_from_their_profile() {
        let (identity, service) = (test_keys(1), test_keys(2));
        let mut current = resolved(&identity, &service, 100);
        assert_eq!(current.streamer_name(), None);

        let named = profile_event(&identity, r#"{"name":"ada","display_name":"Ada L."}"#, 200);
        assert_eq!(current.apply(&named, None), Change::Changed);
        assert_eq!(current.streamer_name().as_deref(), Some("Ada L."));
        // Older, someone else's, or the same name again: nothing to show.
        let older = profile_event(&identity, r#"{"name":"old"}"#, 150);
        assert_eq!(current.apply(&older, None), Change::None);
        let other = profile_event(&service, r#"{"name":"Mallory"}"#, 300);
        assert_eq!(current.apply(&other, None), Change::None);
        let same = profile_event(
            &identity,
            r#"{"name":"ada","display_name":"Ada L.","about":"hi"}"#,
            250,
        );
        assert_eq!(current.apply(&same, None), Change::None);

        let plain = profile_event(&identity, "{\"name\":\"  Grace\\n\\tHopper \"}", 400);
        assert_eq!(current.apply(&plain, None), Change::Changed);
        assert_eq!(current.streamer_name().as_deref(), Some("Grace Hopper"));
        let long = format!(r#"{{"name":"{}"}}"#, "x".repeat(100));
        current.apply(&profile_event(&identity, &long, 500), None);
        let shown = current.streamer_name().unwrap();
        assert_eq!(shown.chars().count(), NAME_SHOWN);
        assert!(shown.ends_with('…'));
        let nameless = profile_event(&identity, "not json", 600);
        assert_eq!(current.apply(&nameless, None), Change::Changed);
        assert_eq!(current.streamer_name(), None);
    }

    #[test]
    fn follows_the_status_as_it_changes() {
        let (identity, service) = (test_keys(1), test_keys(2));
        let mut current = resolved(&identity, &service, 100);
        let now = Timestamp::from_secs(1_000);
        assert!(!current.accepting(now));
        let accepting = status_event(&service, "accepting", 900, Some(1_800));
        assert_eq!(current.apply(&accepting, None), Change::Changed);
        assert!(current.accepting(now));
        assert_eq!(
            current.next_deadline(now),
            Some(Timestamp::from_secs(1_800))
        );
        // It lapses after its expiration with nothing new.
        assert!(current.accepting(Timestamp::from_secs(1_800)));
        assert!(!current.accepting(Timestamp::from_secs(1_801)));
        // Again, older, or another key's: nothing.
        assert_eq!(current.apply(&accepting, None), Change::None);
        let older = status_event(&service, "paused", 800, None);
        assert_eq!(current.apply(&older, None), Change::None);
        let other = status_event(&test_keys(3), "paused", 950, None);
        assert_eq!(current.apply(&other, None), Change::None);
        assert!(current.accepting(now));
        // Paused.
        let paused = status_event(&service, "paused", 950, None);
        assert_eq!(current.apply(&paused, None), Change::Changed);
        assert!(!current.accepting(now));
        assert_eq!(current.next_deadline(now), None);
    }

    #[test]
    fn follows_the_endpoint_as_it_changes() {
        let (identity, service, rotated) = (test_keys(1), test_keys(2), test_keys(3));
        let mut current = resolved(&identity, &service, 100);
        let now = Timestamp::from_secs(1_000);
        current.apply(&status_event(&service, "accepting", 900, Some(1_800)), None);
        // Same service and relays: changed, not moved.
        let mut newer = endpoint_event(&identity, &service, "main", 200);
        assert_eq!(current.apply(&newer, None), Change::Changed);
        assert_eq!(current.event, newer);
        assert!(current.accepting(now));
        // Older, another endpoint, another author, tampered: nothing.
        assert_eq!(
            current.apply(&endpoint_event(&identity, &rotated, "main", 150), None),
            Change::None
        );
        assert_eq!(
            current.apply(&endpoint_event(&identity, &rotated, "other", 300), None),
            Change::None
        );
        assert_eq!(
            current.apply(&endpoint_event(&test_keys(9), &rotated, "main", 300), None),
            Change::None
        );
        newer = endpoint_event(&identity, &rotated, "main", 300);
        newer.content = "changed".to_owned();
        assert_eq!(current.apply(&newer, None), Change::None);
        // A new service key moves the watch, and the old key's status goes.
        let rotation = endpoint_event(&identity, &rotated, "main", 300);
        assert_eq!(current.apply(&rotation, None), Change::Moved);
        assert_eq!(current.endpoint.service, rotated.public_key());
        assert!(!current.accepting(now));
        let old_key = status_event(&service, "accepting", 950, Some(1_800));
        assert_eq!(current.apply(&old_key, None), Change::None);
        let new_key = status_event(&rotated, "accepting", 950, Some(1_800));
        assert_eq!(current.apply(&new_key, None), Change::Changed);
        assert!(current.accepting(now));
    }

    #[test]
    fn an_endpoint_expiration_is_a_deadline() {
        let (identity, service) = (test_keys(1), test_keys(2));
        let mut current = resolved(&identity, &service, 100);
        let service_hex = service.public_key().to_hex();
        let expiring = signed(
            &identity,
            kind::ENDPOINT,
            200,
            &[
                &["d", "main"],
                &["p", &service_hex, "", "service"],
                &["relay", "wss://relay.example"],
                &["method", "lightning"],
                &["expiration", "1500"],
            ],
        );
        assert_eq!(current.apply(&expiring, None), Change::Changed);
        current.apply(&status_event(&service, "accepting", 900, Some(1_800)), None);
        let now = Timestamp::from_secs(1_000);
        assert_eq!(
            current.next_deadline(now),
            Some(Timestamp::from_secs(1_500))
        );
        assert!(!current.endpoint.is_expired(Timestamp::from_secs(1_500)));
        assert!(current.endpoint.is_expired(Timestamp::from_secs(1_501)));
    }

    #[test]
    fn follows_the_live_event() {
        let (identity, service, platform) = (test_keys(1), test_keys(2), test_keys(5));
        let coordinate = Coordinate::new(kind::LIVE_EVENT, platform.public_key()).identifier("s");
        let event = |at, status: &str| {
            signed(
                &platform,
                kind::LIVE_EVENT,
                at,
                &[&["d", "s"], &["status", status]],
            )
        };
        let mut current = resolved(&identity, &service, 100);
        // Not linked: ignored.
        assert_eq!(current.apply(&event(100, "live"), None), Change::None);
        assert_eq!(
            current.apply(&event(100, "live"), Some(&coordinate)),
            Change::Changed
        );
        assert_eq!(current.live_state(), Some(LiveState::Live));
        assert_eq!(
            current.apply(&event(200, "ended"), Some(&coordinate)),
            Change::Changed
        );
        assert_eq!(current.live_state(), Some(LiveState::Ended));
        assert_eq!(
            current.apply(&event(150, "live"), Some(&coordinate)),
            Change::None
        );
        let elsewhere = Coordinate::new(kind::LIVE_EVENT, platform.public_key()).identifier("t");
        assert_eq!(
            current.apply(&event(300, "live"), Some(&elsewhere)),
            Change::None
        );
        assert_eq!(current.live_state(), Some(LiveState::Ended));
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
