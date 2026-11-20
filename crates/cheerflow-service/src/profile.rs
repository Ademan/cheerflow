//! The streamer's Nostr profile (`kind:0`) and its default name
//! (`cheerflow-wallet.md` §3.1.1).
//!
//! With the identity key derived from the seed, nobody else publishes a
//! profile for it, so the app does: the streamer's name, or until they set
//! one, a name derived from the identity public key. The cheer page shows it
//! ("Cheer for <name>"), and Lightning invoice memos carry it.
//!
//! A profile the identity already has keeps its other fields: only `name`
//! and `display_name` are set, so a picture or an about added elsewhere
//! survives.

use std::time::Duration;

use nostr::event::{Event, Kind, SignEvent, UnsignedEvent};
use nostr::filter::Filter;
use nostr::key::{Keys, PublicKey};
use nostr::types::{RelayUrl, Timestamp};
use nostr_sdk::client::Client;
use serde_json::{Map, Value};

use crate::relay::Published;

/// How long to wait for relays when fetching the current profile.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// The name a streamer has until they set one: two words picked by the
/// identity key's first bytes, e.g. "Amber Otter". Deterministic, so a
/// restored wallet gets the same name; 16,384 combinations, so two
/// streamers may share one, which is fine for a default they should change.
pub fn derived_name(identity: &PublicKey) -> String {
    let bytes = identity.to_bytes();
    let adjective = ADJECTIVES[bytes[0] as usize % ADJECTIVES.len()];
    let noun = NOUNS[bytes[1] as usize % NOUNS.len()];
    format!("{adjective} {noun}")
}

/// The name to show: `set` if the streamer set one, else the derived one.
pub fn effective_name(set: &str, identity: &PublicKey) -> String {
    let set = set.trim();
    if set.is_empty() {
        derived_name(identity)
    } else {
        set.to_owned()
    }
}

/// The content of a profile named `name`, keeping `current`'s other fields
/// (if it's a JSON object); `None` if `current` already has that name.
pub fn content(current: Option<&str>, name: &str) -> Option<String> {
    let mut fields = current
        .and_then(|content| serde_json::from_str::<Value>(content).ok())
        .and_then(|value| match value {
            Value::Object(fields) => Some(fields),
            _ => None,
        })
        .unwrap_or_default();
    let named = |field: &str, fields: &Map<String, Value>| {
        fields.get(field).and_then(Value::as_str) == Some(name)
    };
    if named("name", &fields) && named("display_name", &fields) {
        return None;
    }
    fields.insert("name".to_owned(), Value::from(name));
    fields.insert("display_name".to_owned(), Value::from(name));
    Some(Value::Object(fields).to_string())
}

/// The newest of `events` by `created_at`, ties to the lowest id (NIP-01).
fn newest(events: Vec<Event>) -> Option<Event> {
    events
        .into_iter()
        .max_by(|a, b| a.created_at.cmp(&b.created_at).then(b.id.cmp(&a.id)))
}

/// What [`publish`] did.
#[derive(Debug)]
pub enum Outcome {
    /// The relays already had a profile with this name.
    Current,
    Published(Published),
}

/// Makes sure `identity`'s profile on `relays` is named `name`: fetches the
/// newest profile there and, unless it's already named so, publishes one
/// that is, keeping its other fields. Fails if no relay took it.
pub async fn publish(identity: &Keys, name: &str, relays: &[RelayUrl]) -> anyhow::Result<Outcome> {
    let client = Client::default();
    for relay in relays {
        client.add_relay(relay).await?;
    }
    client.connect().and_wait(FETCH_TIMEOUT).await;
    let result = fetch_and_publish(&client, identity, name, relays).await;
    client.shutdown().await;
    result
}

async fn fetch_and_publish(
    client: &Client,
    identity: &Keys,
    name: &str,
    relays: &[RelayUrl],
) -> anyhow::Result<Outcome> {
    let filter = Filter::new()
        .kind(Kind::Metadata)
        .author(identity.public_key());
    let target: Vec<(RelayUrl, Vec<Filter>)> = relays
        .iter()
        .map(|relay| (relay.clone(), vec![filter.clone()]))
        .collect();
    // A relay that doesn't answer counts as having none: what it has is
    // replaced only if it's older.
    let current = client
        .fetch_events(target)
        .timeout(FETCH_TIMEOUT)
        .await
        .map(|events| newest(events.into_iter().collect()))
        .unwrap_or_default();
    let Some(content) = content(current.as_ref().map(|event| event.content.as_str()), name) else {
        return Ok(Outcome::Current);
    };
    // Never older than what's there, whatever the clocks say.
    let created_at = match &current {
        Some(current) if current.created_at >= Timestamp::now() => {
            Timestamp::from_secs(current.created_at.as_secs() + 1)
        }
        _ => Timestamp::now(),
    };
    let unsigned = UnsignedEvent::new(
        identity.public_key(),
        created_at,
        Kind::Metadata,
        Vec::new(),
        content,
    );
    let event = identity.sign_event(unsigned)?;
    let output = client.send_event(&event).to(relays).await?;
    let published = Published {
        accepted: output.success.into_keys().collect(),
        rejected: output.failed.into_iter().collect(),
    };
    anyhow::ensure!(
        !published.accepted.is_empty(),
        "no relay took the profile: {}",
        published
            .rejected
            .iter()
            .map(|(relay, why)| format!("{relay}: {why}"))
            .collect::<Vec<_>>()
            .join("; ")
    );
    Ok(Outcome::Published(published))
}

/// 128 adjectives: plain, friendly, and safe beside any noun below.
const ADJECTIVES: [&str; 128] = [
    "Amber",
    "Ancient",
    "Arctic",
    "Autumn",
    "Azure",
    "Bold",
    "Brave",
    "Breezy",
    "Bright",
    "Brisk",
    "Bronze",
    "Calm",
    "Candid",
    "Cheery",
    "Clever",
    "Cloudy",
    "Coastal",
    "Cobalt",
    "Copper",
    "Coral",
    "Cosmic",
    "Cozy",
    "Crimson",
    "Crisp",
    "Curious",
    "Daring",
    "Dawn",
    "Desert",
    "Dusky",
    "Eager",
    "Early",
    "Electric",
    "Emerald",
    "Evening",
    "Fabled",
    "Fair",
    "Fearless",
    "Fern",
    "Fiery",
    "Frosty",
    "Gentle",
    "Gilded",
    "Glad",
    "Glowing",
    "Golden",
    "Grand",
    "Hardy",
    "Hazel",
    "Hidden",
    "Honest",
    "Humble",
    "Indigo",
    "Ivory",
    "Jade",
    "Jolly",
    "Keen",
    "Kind",
    "Lively",
    "Lucky",
    "Lunar",
    "Maple",
    "Meadow",
    "Mellow",
    "Merry",
    "Midnight",
    "Mighty",
    "Misty",
    "Modest",
    "Mossy",
    "Mountain",
    "Nimble",
    "Noble",
    "Northern",
    "Ocean",
    "Olive",
    "Onyx",
    "Opal",
    "Patient",
    "Pearl",
    "Plucky",
    "Polar",
    "Prairie",
    "Proud",
    "Quick",
    "Quiet",
    "Radiant",
    "Rainy",
    "Rapid",
    "Rocky",
    "Rosy",
    "Royal",
    "Ruby",
    "Rustic",
    "Sandy",
    "Sapphire",
    "Scarlet",
    "Serene",
    "Sunlit",
    "Silent",
    "Silver",
    "Sleek",
    "Snowy",
    "Solar",
    "Sparkling",
    "Spring",
    "Starry",
    "Steady",
    "Stormy",
    "Sunny",
    "Swift",
    "Tidal",
    "Timber",
    "Topaz",
    "Tranquil",
    "Valiant",
    "Velvet",
    "Vivid",
    "Wandering",
    "Warm",
    "Wild",
    "Windy",
    "Winter",
    "Wise",
    "Witty",
    "Woodland",
    "Young",
    "Zealous",
    "Zesty",
];

/// 128 nouns: animals, birds and things in nature.
const NOUNS: [&str; 128] = [
    "Albatross",
    "Antelope",
    "Badger",
    "Beacon",
    "Bear",
    "Kiwi",
    "Birch",
    "Bison",
    "Bluebird",
    "Boulder",
    "Brook",
    "Buffalo",
    "Canyon",
    "Cardinal",
    "Caribou",
    "Cedar",
    "Cheetah",
    "Comet",
    "Condor",
    "Bobcat",
    "Coyote",
    "Crane",
    "Creek",
    "Cricket",
    "Dolphin",
    "Dove",
    "Dragonfly",
    "Eagle",
    "Elk",
    "Falcon",
    "Ferret",
    "Finch",
    "Firefly",
    "Fjord",
    "Flamingo",
    "Fox",
    "Gazelle",
    "Gecko",
    "Glacier",
    "Gull",
    "Hare",
    "Harbor",
    "Hawk",
    "Hedgehog",
    "Heron",
    "Hummingbird",
    "Ibis",
    "Island",
    "Jaguar",
    "Jay",
    "Kestrel",
    "Kingfisher",
    "Koala",
    "Lagoon",
    "Lark",
    "Lemur",
    "Leopard",
    "Lynx",
    "Magpie",
    "Mantis",
    "Marmot",
    "Marten",
    "Meadowlark",
    "Meerkat",
    "Mesa",
    "Moose",
    "Nebula",
    "Newt",
    "Nightingale",
    "Ocelot",
    "Orca",
    "Oriole",
    "Osprey",
    "Otter",
    "Owl",
    "Panda",
    "Panther",
    "Parrot",
    "Pebble",
    "Pelican",
    "Penguin",
    "Pine",
    "Plover",
    "Puffin",
    "Quail",
    "Rabbit",
    "Raccoon",
    "Raven",
    "Reef",
    "Ridge",
    "River",
    "Robin",
    "Salmon",
    "Sandpiper",
    "Seal",
    "Sequoia",
    "Sparrow",
    "Squirrel",
    "Stag",
    "Starling",
    "Stork",
    "Summit",
    "Pika",
    "Swan",
    "Tapir",
    "Tern",
    "Thrush",
    "Tiger",
    "Toucan",
    "Trout",
    "Tundra",
    "Turtle",
    "Valley",
    "Walrus",
    "Warbler",
    "Waterfall",
    "Weasel",
    "Whale",
    "Willow",
    "Wolf",
    "Wombat",
    "Wren",
    "Yak",
    "Zebra",
    "Aurora",
    "Breeze",
    "Canary",
    "Dune",
];

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    /// Against the regtest stack's relay (`contrib/regtest/regtest up`).
    #[tokio::test]
    #[ignore = "needs the regtest stack"]
    async fn publishes_only_what_changed() {
        let env = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/regtest/env");
        let stack = crate::wallet::RegtestStack::read(std::path::Path::new(env))
            .expect("the regtest stack is up");
        let relays = vec![RelayUrl::parse(&stack.relay).unwrap()];
        let keys = Keys::generate();
        let name = derived_name(&keys.public_key());
        let outcome = publish(&keys, &name, &relays).await.unwrap();
        assert!(matches!(outcome, Outcome::Published(_)), "{outcome:?}");
        let outcome = publish(&keys, &name, &relays).await.unwrap();
        assert!(matches!(outcome, Outcome::Current), "{outcome:?}");
        let outcome = publish(&keys, "Ada", &relays).await.unwrap();
        assert!(matches!(outcome, Outcome::Published(_)), "{outcome:?}");
        let outcome = publish(&keys, "Ada", &relays).await.unwrap();
        assert!(matches!(outcome, Outcome::Current), "{outcome:?}");
    }

    #[test]
    fn words_are_distinct() {
        let adjectives: HashSet<_> = ADJECTIVES.iter().collect();
        let nouns: HashSet<_> = NOUNS.iter().collect();
        assert_eq!(adjectives.len(), ADJECTIVES.len());
        assert_eq!(nouns.len(), NOUNS.len());
    }

    #[test]
    fn derives_a_stable_name() {
        let keys = Keys::parse("0000000000000000000000000000000000000000000000000000000000000001")
            .unwrap();
        let name = derived_name(&keys.public_key());
        assert_eq!(name, derived_name(&keys.public_key()));
        assert_eq!(name.split(' ').count(), 2, "{name}");
        assert_eq!(effective_name("  ", &keys.public_key()), name);
        assert_eq!(effective_name(" Ada ", &keys.public_key()), "Ada");
    }

    #[test]
    fn sets_the_name_and_keeps_the_rest() {
        let fresh: Value = serde_json::from_str(&content(None, "Ada").unwrap()).unwrap();
        assert_eq!(
            fresh,
            serde_json::json!({"name": "Ada", "display_name": "Ada"})
        );

        let current = r#"{"name":"Amber Otter","display_name":"Amber Otter","picture":"https://example.com/a.png"}"#;
        let renamed: Value = serde_json::from_str(&content(Some(current), "Ada").unwrap()).unwrap();
        assert_eq!(renamed["name"], "Ada");
        assert_eq!(renamed["picture"], "https://example.com/a.png");

        let named = r#"{"name":"Ada","display_name":"Ada","about":"hi"}"#;
        assert_eq!(content(Some(named), "Ada"), None);
        // Not JSON: replaced.
        assert!(content(Some("garbage"), "Ada").is_some());
    }
}
