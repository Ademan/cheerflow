//! Sending replies at least once (`ledger-and-recovery.md` §3, principle 4):
//! a reply is recorded in the ledger's outbox with its request (pipeline
//! step 13) and stays there until a relay accepts it. Each attempt wraps the
//! stored rumor afresh, so a resend after a crash is the same rumor with the
//! same id (crash points C and D).

use cheerflow_proto::wrap::{self, Randomness};
use nostr::event::UnsignedEvent;
use nostr::key::{Keys, PublicKey};
use nostr::types::{RelayUrl, Timestamp};

use crate::ledger::{Ledger, PendingReply};
use crate::relay::Relays;

/// Replies whose invoice has less validity left than this aren't sent: too
/// little time for the viewer to pay.
pub const RESEND_MARGIN: u64 = 2 * 60;

/// What [`flush`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Flushed {
    pub sent: u32,
    /// No relay accepted them; they stay in the outbox.
    pub failed: u32,
}

/// Sends every reply waiting in the outbox, sealed with the service key.
/// Takes the ledger mutably only so the future is `Send`: SQLite's
/// connection isn't `Sync`.
pub async fn flush(
    ledger: &mut Ledger,
    relays: &Relays,
    keys: &Keys,
    now: Timestamp,
) -> anyhow::Result<Flushed> {
    let mut flushed = Flushed::default();
    for reply in ledger.pending_replies(now, RESEND_MARGIN)? {
        match send(&reply, relays, keys, now).await {
            Ok(accepted) => {
                ledger.reply_sent(reply.id, &accepted, now)?;
                flushed.sent += 1;
            }
            Err(error) => {
                ledger.reply_failed(reply.id, &format!("{error:#}"), now)?;
                flushed.failed += 1;
            }
        }
    }
    Ok(flushed)
}

/// Wraps and publishes one reply, returning the relays that accepted it.
async fn send(
    reply: &PendingReply,
    relays: &Relays,
    keys: &Keys,
    now: Timestamp,
) -> anyhow::Result<Vec<String>> {
    let rumor = UnsignedEvent::from_json(&reply.rumor)?;
    let reply_key = PublicKey::from_hex(&reply.reply_key)?;
    let urls = reply
        .relays
        .iter()
        .map(|relay| RelayUrl::parse(relay))
        .collect::<Result<Vec<_>, _>>()?;
    send_rumor(relays, keys, rumor, reply_key, &urls, now).await
}

/// Seals `rumor` with the service key, wraps it to `reply_key` and publishes
/// it to `urls`. Returns the relays that accepted it; fails if none did.
pub async fn send_rumor(
    relays: &Relays,
    keys: &Keys,
    rumor: UnsignedEvent,
    reply_key: PublicKey,
    urls: &[RelayUrl],
    now: Timestamp,
) -> anyhow::Result<Vec<String>> {
    let wrap = wrap::seal_and_wrap(keys, rumor, reply_key, now, &Randomness::generate())?
        .sign(&wrap::random_bytes());
    let published = relays.publish(&wrap, urls).await?;
    if published.accepted.is_empty() {
        let reasons: Vec<String> = published
            .rejected
            .iter()
            .map(|(relay, reason)| format!("{relay}: {reason}"))
            .collect();
        anyhow::bail!("no relay accepted the reply: {}", reasons.join("; "));
    }
    Ok(published
        .accepted
        .iter()
        .map(|relay| relay.to_string())
        .collect())
}
