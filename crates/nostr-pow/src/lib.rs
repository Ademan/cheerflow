//! NIP-13 proof of work for Nostr events.
//!
//! The nonce is written with a fixed number of digits, so the serialized event
//! keeps the same length between tries. The event is serialized once per
//! `created_at`; the SHA-256 state for the bytes before the nonce is computed
//! once, and each try only hashes the nonce digits and the bytes after them.
//!
//! [`Job`] keeps `created_at` current while it mines, for events that relays
//! reject when they are dated too far back.

use std::ops::Range;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Number of decimal digits in every nonce this crate writes.
pub const NONCE_WIDTH: usize = 16;

/// Exclusive upper bound of the nonce space (10^[`NONCE_WIDTH`]).
pub const NONCE_LIMIT: u64 = 10_000_000_000_000_000;

/// Marks the start of the nonce tag's value in the serialized event. Quotes
/// inside JSON strings are escaped, so this can only match the tag itself.
const NONCE_TAG_PREFIX: &[u8] = br#"["nonce",""#;

/// An unsigned Nostr event, in NIP-01 field layout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsignedEvent {
    /// Hex-encoded public key.
    pub pubkey: String,
    pub created_at: u64,
    pub kind: u16,
    pub tags: Vec<Vec<String>>,
    pub content: String,
}

impl UnsignedEvent {
    /// The NIP-01 event id.
    pub fn id(&self) -> [u8; 32] {
        Sha256::digest(serialize(self)).into()
    }
}

/// Number of leading zero bits of an event id (its NIP-13 difficulty).
pub fn leading_zero_bits(id: &[u8; 32]) -> u32 {
    let mut bits = 0;
    for &byte in id {
        if byte != 0 {
            return bits + byte.leading_zeros();
        }
        bits += 8;
    }
    bits
}

/// An event prepared for mining at one `created_at`.
#[derive(Clone, Debug)]
pub struct Template {
    event: UnsignedEvent,
    nonce_tag: usize,
    difficulty: u8,
    /// SHA-256 state after the bytes before the nonce digits.
    prefix: Sha256,
    /// The nonce digits followed by the rest of the serialized event.
    tail: Vec<u8>,
}

impl Template {
    /// Prepares `event` for mining to `difficulty` bits. Any existing nonce tag
    /// is replaced by `["nonce", <nonce>, <difficulty>]`, appended last.
    pub fn new(mut event: UnsignedEvent, difficulty: u8) -> Self {
        event
            .tags
            .retain(|tag| tag.first().map(String::as_str) != Some("nonce"));
        event.tags.push(vec![
            "nonce".to_owned(),
            format_nonce(0),
            difficulty.to_string(),
        ]);
        let nonce_tag = event.tags.len() - 1;

        let bytes = serialize(&event);
        let start = bytes
            .windows(NONCE_TAG_PREFIX.len())
            .position(|window| window == NONCE_TAG_PREFIX)
            .expect("serialized event contains its nonce tag")
            + NONCE_TAG_PREFIX.len();
        let mut prefix = Sha256::new();
        prefix.update(&bytes[..start]);

        Self {
            event,
            nonce_tag,
            difficulty,
            prefix,
            tail: bytes[start..].to_vec(),
        }
    }

    pub fn created_at(&self) -> u64 {
        self.event.created_at
    }

    pub fn difficulty(&self) -> u8 {
        self.difficulty
    }

    /// The event id with `nonce` in the nonce tag.
    pub fn id(&mut self, nonce: u64) -> [u8; 32] {
        write_nonce(&mut self.tail[..NONCE_WIDTH], nonce);
        let mut hasher = self.prefix.clone();
        hasher.update(&self.tail);
        hasher.finalize().into()
    }

    /// The first nonce in `nonces` whose event id meets the difficulty.
    pub fn search(&mut self, nonces: Range<u64>) -> Option<u64> {
        let difficulty = u32::from(self.difficulty);
        nonces
            .into_iter()
            .find(|&nonce| leading_zero_bits(&self.id(nonce)) >= difficulty)
    }

    /// The event with `nonce` in the nonce tag.
    pub fn event(&self, nonce: u64) -> UnsignedEvent {
        let mut event = self.event.clone();
        event.tags[self.nonce_tag][1] = format_nonce(nonce);
        event
    }
}

/// Result of [`Job::step`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// The mined event.
    Found(UnsignedEvent),
    /// No solution yet; call [`Job::step`] again.
    Continue,
    /// Every nonce in the job's range has been tried at the current
    /// `created_at`.
    Exhausted,
}

/// Mines an event over a range of nonces, keeping `created_at` current.
#[derive(Clone, Debug)]
pub struct Job {
    template: Template,
    start: u64,
    next: u64,
    end: u64,
    tries: u64,
}

impl Job {
    /// Mines `event` to `difficulty` bits, trying the nonces in `nonces`
    /// (clamped to [`NONCE_LIMIT`]). Split the nonce space to run several jobs
    /// in parallel.
    pub fn new(event: UnsignedEvent, difficulty: u8, nonces: Range<u64>) -> Self {
        Self {
            template: Template::new(event, difficulty),
            start: nonces.start,
            next: nonces.start,
            end: nonces.end.min(NONCE_LIMIT),
            tries: 0,
        }
    }

    /// Tries up to `max_tries` nonces with `created_at` set to `now`.
    ///
    /// When `now` changes, the search restarts from the start of the range,
    /// since every nonce is new again at a different `created_at`.
    pub fn step(&mut self, now: u64, max_tries: u64) -> Step {
        if now != self.template.created_at() {
            let mut event = self.template.event.clone();
            event.created_at = now;
            self.template = Template::new(event, self.template.difficulty);
            self.next = self.start;
        }
        if self.next >= self.end {
            return Step::Exhausted;
        }

        let batch_end = self.next.saturating_add(max_tries).min(self.end);
        let found = self.template.search(self.next..batch_end);
        let tried = found.map_or(batch_end, |nonce| nonce + 1) - self.next;
        self.tries += tried;
        self.next += tried;

        match found {
            Some(nonce) => Step::Found(self.template.event(nonce)),
            None => Step::Continue,
        }
    }

    /// Total nonces tried so far, across every `created_at`.
    pub fn tries(&self) -> u64 {
        self.tries
    }
}

fn serialize(event: &UnsignedEvent) -> Vec<u8> {
    serde_json::to_vec(&(
        0u8,
        &event.pubkey,
        event.created_at,
        event.kind,
        &event.tags,
        &event.content,
    ))
    .expect("serializing strings and integers cannot fail")
}

fn format_nonce(nonce: u64) -> String {
    format!("{nonce:0width$}", width = NONCE_WIDTH)
}

fn write_nonce(digits: &mut [u8], mut nonce: u64) {
    for digit in digits.iter_mut().rev() {
        *digit = b'0' + (nonce % 10) as u8;
        nonce /= 10;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PUBKEY: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

    fn event(content: &str) -> UnsignedEvent {
        UnsignedEvent {
            pubkey: PUBKEY.to_owned(),
            created_at: 1_761_300_000,
            kind: 21059,
            tags: vec![vec!["p".to_owned(), PUBKEY.to_owned()]],
            content: content.to_owned(),
        }
    }

    fn nostr_id(event: &UnsignedEvent) -> [u8; 32] {
        let json = serde_json::json!({
            "pubkey": event.pubkey,
            "created_at": event.created_at,
            "kind": event.kind,
            "tags": event.tags,
            "content": event.content,
        });
        let unsigned = nostr::prelude::UnsignedEvent::from_json(json.to_string()).unwrap();
        unsigned.compute_id().to_bytes()
    }

    #[test]
    fn leading_zero_bits_nip13_example() {
        let id: [u8; 32] = nostr::prelude::EventId::from_hex(
            "000000000e9d97a1ab09fc381030b346cdd7a142ad57e6df0b46dc9bef6c7e2d",
        )
        .unwrap()
        .to_bytes();
        assert_eq!(leading_zero_bits(&id), 36);
        assert_eq!(leading_zero_bits(&[0; 32]), 256);
    }

    #[test]
    fn ids_match_rust_nostr() {
        let content = "quote \" backslash \\ newline \n tab \t control \u{1} unicode é 🎉 [\"nonce\",\"";
        let mut template = Template::new(event(content), 0);
        for nonce in [0, 1, 42, NONCE_LIMIT - 1] {
            let mined = template.event(nonce);
            assert_eq!(template.id(nonce), nostr_id(&mined));
            assert_eq!(mined.id(), nostr_id(&mined));
        }
    }

    #[test]
    fn replaces_existing_nonce_tag() {
        let mut input = event("hi");
        input
            .tags
            .insert(0, vec!["nonce".to_owned(), "7".to_owned(), "3".to_owned()]);
        let mined = Template::new(input, 12).event(5);
        let nonces: Vec<_> = mined.tags.iter().filter(|t| t[0] == "nonce").collect();
        assert_eq!(nonces, [&vec!["nonce".to_owned(), "0000000000000005".to_owned(), "12".to_owned()]]);
    }

    #[test]
    fn job_finds_and_keeps_created_at_current() {
        let mut job = Job::new(event("hello"), 10, 0..NONCE_LIMIT);
        let now = 1_761_300_123;
        let mined = loop {
            match job.step(now, 1_000) {
                Step::Found(event) => break event,
                Step::Continue => {}
                Step::Exhausted => panic!("exhausted"),
            }
        };
        assert_eq!(mined.created_at, now);
        assert!(leading_zero_bits(&nostr_id(&mined)) >= 10);
        assert!(job.tries() > 0);
    }

    #[test]
    fn job_reports_exhausted_range() {
        let mut job = Job::new(event("hello"), 255, 0..10);
        assert_eq!(job.step(1, 100), Step::Continue);
        assert_eq!(job.step(1, 100), Step::Exhausted);
        assert_eq!(job.tries(), 10);
        // A new `created_at` makes the whole range new again.
        assert_eq!(job.step(2, 100), Step::Continue);
        assert_eq!(job.tries(), 20);
    }
}
