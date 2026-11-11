//! The local payment history (`cheerflow-spa.md` §3.11): one entry per
//! request, kept in the browser and never sent anywhere. Entries keep the
//! service's messages as rumors (rebuilt from what was parsed; a receipt
//! inside an acknowledgement stays exactly as signed), read back with the
//! same parsing as when they arrived.

use cheerflow_proto::receipt::Acknowledgement;
use cheerflow_proto::reply::{Reply, ReplyBody};
use nostr::event::{EventId, UnsignedEvent};
use nostr::key::{Keys, PublicKey, SecretKey};
use nostr::types::{RelayUrl, Timestamp};
use serde::{Deserialize, Serialize};

use crate::outcome::Outcome;

/// How long a reply key is kept after its invoice expires: as long as
/// relays keep acknowledgements (`kind:1059`, about a week).
pub const KEEP_REPLY_KEY: u64 = 7 * 24 * 3600;

/// The most entries kept; the oldest go first. Browser storage is small.
pub const MAX_ENTRIES: usize = 200;

/// One request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The request id, hex.
    pub request: String,
    /// The endpoint, as an `naddr`.
    pub endpoint: String,
    /// The endpoint's description, to tell streamers apart.
    pub streamer: String,
    /// The endpoint's service key, hex: who the acknowledgements are from.
    pub service: String,
    /// The endpoint's relays: where acknowledgements are fetched.
    pub relays: Vec<String>,
    /// When it was sent, Unix seconds.
    pub sent_at: u64,
    pub name: Option<String>,
    pub message: String,
    /// The amount asked for, for the viewer (`5.00 USD`).
    pub requested: String,
    /// The invoice, as the decrypted reply rumor (JSON).
    pub invoice: Option<String>,
    /// Every acknowledgement, as decrypted rumors (JSON).
    #[serde(default)]
    pub acknowledgements: Vec<String>,
    /// The reply key, hex, until [`Entry::key_until`]. Never exported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_until: Option<u64>,
}

impl Entry {
    /// The invoice, if one came and still reads.
    pub fn reply(&self) -> Option<Reply> {
        let rumor = UnsignedEvent::from_json(self.invoice.as_ref()?).ok()?;
        Reply::from_rumor(&rumor).ok()
    }

    pub fn invoice(&self) -> Option<cheerflow_proto::reply::Invoice> {
        match self.reply()?.body {
            ReplyBody::Invoice(invoice) => Some(invoice),
            ReplyBody::Error(_) => None,
        }
    }

    /// The acknowledgements that still read.
    pub fn acknowledgements(&self) -> Vec<Acknowledgement> {
        self.acknowledgements
            .iter()
            .filter_map(|json| UnsignedEvent::from_json(json).ok())
            .filter_map(|rumor| Acknowledgement::from_rumor(&rumor).ok())
            .collect()
    }

    pub fn outcome(&self) -> Option<Outcome> {
        Outcome::of(&self.acknowledgements())
    }

    /// Records an invoice: its reply, and the reply key until a week after
    /// it expires.
    pub fn set_invoice(&mut self, reply: &Reply, reply_keys: &Keys) {
        self.invoice = Some(reply.to_rumor().as_json());
        if let ReplyBody::Invoice(invoice) = &reply.body {
            self.reply_key = Some(reply_keys.secret_key().to_secret_hex());
            self.key_until = Some(invoice.expiration.as_secs() + KEEP_REPLY_KEY);
        }
    }

    /// Adds an acknowledgement, unless it is already there. `true` if it
    /// was new.
    pub fn add_acknowledgement(&mut self, ack: &Acknowledgement) -> bool {
        let json = ack.to_rumor().as_json();
        if self.acknowledgements.contains(&json) {
            return false;
        }
        self.acknowledgements.push(json);
        true
    }

    /// The reply key, while it is kept.
    pub fn reply_keys(&self) -> Option<Keys> {
        let secret = SecretKey::from_hex(self.reply_key.as_ref()?).ok()?;
        Some(Keys::new(secret))
    }

    /// What "check for receipts" needs: the reply key, the service key, the
    /// request and the relays. `None` once the key is gone.
    pub fn lookup(&self) -> Option<Lookup> {
        Some(Lookup {
            reply_keys: self.reply_keys()?,
            service: PublicKey::from_hex(&self.service).ok()?,
            request: EventId::from_hex(&self.request).ok()?,
            relays: self
                .relays
                .iter()
                .filter_map(|relay| RelayUrl::parse(relay).ok())
                .collect(),
        })
    }

    /// Where the request stands, in a word: `accepted`, `below minimum`,
    /// `paid`, `expired`, `awaiting payment`, `no invoice`.
    pub fn state(&self, now: Timestamp) -> &'static str {
        if let Some(outcome) = self.outcome() {
            return match outcome.status {
                Some(cheerflow_proto::receipt::ReceiptStatus::Accepted) => "accepted",
                Some(cheerflow_proto::receipt::ReceiptStatus::BelowMin) => "below minimum",
                None => "paid",
            };
        }
        match self.invoice() {
            Some(invoice) if invoice.expiration < now => "expired",
            Some(_) => "awaiting payment",
            None => "no invoice",
        }
    }
}

/// Finding a request's acknowledgements again.
#[derive(Clone, Debug)]
pub struct Lookup {
    pub reply_keys: Keys,
    pub service: PublicKey,
    pub request: EventId,
    pub relays: Vec<RelayUrl>,
}

/// Fetches the request's acknowledgements from the endpoint's relays
/// ("check for receipts", §3.9): stored wraps to the reply key, opened and
/// checked as when the page was waiting. Relays that ask for AUTH get the
/// reply key.
pub async fn check_for_receipts(lookup: &Lookup) -> Vec<Acknowledgement> {
    use cheerflow_proto::kind;
    use nostr::filter::Filter;
    use nostr_sdk::authenticator::SignerAuthenticator;
    use nostr_sdk::client::Client;

    let client = Client::builder()
        .authenticator(SignerAuthenticator::new(lookup.reply_keys.clone()))
        .build();
    let filter = Filter::new()
        .kind(kind::STORED_WRAP)
        .pubkey(lookup.reply_keys.public_key());
    let events = crate::resolve::fetch(&client, &lookup.relays, vec![filter]).await;
    client.shutdown().await;
    events
        .iter()
        .filter_map(|event| cheerflow_proto::wrap::open(&lookup.reply_keys, event).ok())
        .filter(|opened| opened.rumor.kind == kind::ACKNOWLEDGEMENT)
        .filter_map(|opened| {
            opened
                .acknowledgement_for(lookup.service, lookup.request)
                .ok()
        })
        .collect()
}

/// The whole history, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct History {
    pub entries: Vec<Entry>,
}

impl History {
    /// Reads stored history. Anything unreadable gives an empty history:
    /// the page works without it.
    pub fn from_json(json: &str) -> History {
        serde_json::from_str(json).unwrap_or_default()
    }

    /// For storage, reply keys included.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("plain data")
    }

    /// For the viewer to download: everything but the reply keys.
    pub fn export(&self) -> String {
        let mut export = self.clone();
        for entry in &mut export.entries {
            entry.reply_key = None;
            entry.key_until = None;
        }
        serde_json::to_string_pretty(&export).expect("plain data")
    }

    /// Adds `entry` first, or replaces the entry for its request.
    pub fn put(&mut self, entry: Entry) {
        match self.entries.iter_mut().find(|e| e.request == entry.request) {
            Some(existing) => *existing = entry,
            None => {
                self.entries.insert(0, entry);
                self.entries.truncate(MAX_ENTRIES);
            }
        }
    }

    pub fn get(&self, request: &str) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.request == request)
    }

    pub fn get_mut(&mut self, request: &str) -> Option<&mut Entry> {
        self.entries
            .iter_mut()
            .find(|entry| entry.request == request)
    }

    pub fn remove(&mut self, request: &str) {
        self.entries.retain(|entry| entry.request != request);
    }

    /// Deletes reply keys kept past their time; the entries stay. `true`
    /// if any went.
    pub fn forget_old_keys(&mut self, now: Timestamp) -> bool {
        let mut changed = false;
        for entry in &mut self.entries {
            if entry.key_until.is_some_and(|until| until < now.as_secs()) {
                entry.reply_key = None;
                entry.key_until = None;
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use cheerflow_proto::receipt::{Payment, ReceiptStatus, Statement};
    use cheerflow_proto::reply::Invoice;
    use cheerflow_proto::request::ReplyTarget;

    use super::*;
    use crate::test_keys;
    use crate::verify::tests::{CREATED, checked};

    fn target() -> ReplyTarget {
        ReplyTarget {
            request: EventId::from_byte_array([7; 32]),
            payer: test_keys(3).public_key(),
            reply_key: test_keys(4).public_key(),
            service: test_keys(2).public_key(),
        }
    }

    fn invoice() -> Invoice {
        checked().invoice
    }

    fn entry() -> Entry {
        Entry {
            request: target().request.to_hex(),
            endpoint: "naddr1example".to_owned(),
            streamer: "Ada streams".to_owned(),
            service: target().service.to_hex(),
            relays: vec!["wss://relay.example".to_owned()],
            sent_at: CREATED,
            name: Some("Bo".to_owned()),
            message: "hi".to_owned(),
            requested: "2.10 USD".to_owned(),
            invoice: None,
            acknowledgements: Vec::new(),
            reply_key: None,
            key_until: None,
        }
    }

    fn acknowledgement(status: ReceiptStatus) -> Acknowledgement {
        let payment = Payment::new(
            cheerflow_proto::method::Method::Ark,
            cheerflow_proto::amount::Sats::new(2_100).unwrap(),
            format!("{}:0", "ab".repeat(32)),
            true,
        );
        Acknowledgement::new(
            &target(),
            Timestamp::from_secs(CREATED + 60),
            vec![payment],
            Statement::Status(status),
        )
    }

    #[test]
    fn an_entry_reads_back_what_it_recorded() {
        let mut entry = entry();
        assert_eq!(entry.state(Timestamp::from_secs(CREATED)), "no invoice");
        let reply = Reply::invoice(&target(), Timestamp::from_secs(CREATED), invoice());
        entry.set_invoice(&reply, &test_keys(4));
        assert_eq!(entry.invoice(), Some(invoice()));
        assert_eq!(
            entry.state(Timestamp::from_secs(CREATED)),
            "awaiting payment"
        );
        assert_eq!(entry.state(Timestamp::from_secs(CREATED + 601)), "expired");
        assert_eq!(entry.key_until, Some(CREATED + 600 + KEEP_REPLY_KEY));

        let ack = acknowledgement(ReceiptStatus::Accepted);
        assert!(entry.add_acknowledgement(&ack));
        assert!(!entry.add_acknowledgement(&ack), "kept once");
        assert_eq!(entry.acknowledgements(), [ack]);
        assert_eq!(entry.state(Timestamp::from_secs(CREATED + 601)), "accepted");

        let lookup = entry.lookup().unwrap();
        assert_eq!(lookup.reply_keys.public_key(), test_keys(4).public_key());
        assert_eq!(lookup.request, target().request);
        assert_eq!(lookup.relays.len(), 1);
    }

    #[test]
    fn stores_keys_but_never_exports_them() {
        let mut history = History::default();
        let mut entry = entry();
        let reply = Reply::invoice(&target(), Timestamp::from_secs(CREATED), invoice());
        entry.set_invoice(&reply, &test_keys(4));
        history.put(entry.clone());

        let stored = history.to_json();
        assert!(stored.contains(&test_keys(4).secret_key().to_secret_hex()));
        assert_eq!(History::from_json(&stored), history);

        let exported = history.export();
        assert!(!exported.contains(&test_keys(4).secret_key().to_secret_hex()));
        assert!(!exported.contains("reply_key"));
        assert!(exported.contains("2.10 USD"));

        // Unreadable storage is an empty history.
        assert_eq!(History::from_json("{not json"), History::default());
    }

    #[test]
    fn keeps_the_newest_and_forgets_old_keys() {
        let mut history = History::default();
        for n in 0..MAX_ENTRIES + 5 {
            let mut entry = entry();
            entry.request = format!("{n:064x}");
            history.put(entry);
        }
        assert_eq!(history.entries.len(), MAX_ENTRIES);
        assert_eq!(
            history.entries[0].request,
            format!("{:064x}", MAX_ENTRIES + 4)
        );

        let mut entry = entry();
        let reply = Reply::invoice(&target(), Timestamp::from_secs(CREATED), invoice());
        entry.set_invoice(&reply, &test_keys(4));
        let until = entry.key_until.unwrap();
        history.put(entry.clone());
        // Replacing keeps its place and count.
        history.put(entry.clone());
        assert_eq!(history.entries.len(), MAX_ENTRIES);
        assert!(!history.forget_old_keys(Timestamp::from_secs(until)));
        assert!(history.forget_old_keys(Timestamp::from_secs(until + 1)));
        let kept = history.get(&entry.request).unwrap();
        assert_eq!(
            (kept.reply_key.as_ref(), kept.lookup().is_none()),
            (None, true)
        );
        assert!(kept.invoice().is_some(), "the entry stays");

        history.remove(&entry.request);
        assert!(history.get(&entry.request).is_none());
    }
}
