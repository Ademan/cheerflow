//! Sending replies at least once (`ledger-and-recovery.md` §3, principle 4):
//! a reply is recorded in the ledger's outbox with its request (pipeline
//! step 13), or with its credit for a payment acknowledgement, and stays
//! there until a relay accepts it. Each attempt wraps the stored rumor
//! afresh, so a resend after a crash is the same rumor with the same id
//! (crash points C and D). An acknowledgement's rumor, with the signed
//! receipt inside, is built and stored before its first attempt, and goes
//! in a stored wrap with an expiration rather than an ephemeral one.

use anyhow::Context;
use cheerflow_proto::receipt::{Acknowledgement, Receipt};
use cheerflow_proto::request::ReplyTarget;
use cheerflow_proto::wrap::{self, Randomness};
use nostr::event::{SignEvent, UnsignedEvent};
use nostr::key::{Keys, PublicKey};
use nostr::types::{RelayUrl, Timestamp};

use crate::ledger::{Ledger, PendingReply};
use crate::relay::Relays;

/// Replies whose invoice has less validity left than this aren't sent: too
/// little time for the viewer to pay.
pub const RESEND_MARGIN: u64 = 2 * 60;

/// How long relays are asked to keep an acknowledgement, from when it's
/// sent; also how long after its credit one is still sent. Mainly for the
/// relays' benefit, letting them discard stale wraps.
pub const ACKNOWLEDGEMENT_LIFETIME: u64 = 7 * 24 * 60 * 60;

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
    for mut reply in ledger.pending_replies(now, RESEND_MARGIN, ACKNOWLEDGEMENT_LIFETIME)? {
        if reply.rumor.is_none() {
            let credit = reply.acknowledges.context("a reply without a rumor")?;
            let rumor = acknowledgement(ledger, keys, credit)?.as_json();
            ledger.store_rumor(reply.id, &rumor)?;
            reply.rumor = Some(rumor);
        }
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

/// Wraps and publishes one reply, returning the first relay that accepted it.
async fn send(
    reply: &PendingReply,
    relays: &Relays,
    keys: &Keys,
    now: Timestamp,
) -> anyhow::Result<Vec<String>> {
    let rumor = UnsignedEvent::from_json(reply.rumor.as_ref().context("no rumor")?)?;
    let reply_key = PublicKey::from_hex(&reply.reply_key)?;
    let urls = reply
        .relays
        .iter()
        .map(|relay| RelayUrl::parse(relay))
        .collect::<Result<Vec<_>, _>>()?;
    // Acknowledgements are stored, so a viewer can fetch them later.
    let expiration = reply
        .acknowledges
        .map(|_| Timestamp::from_secs(now.as_secs() + ACKNOWLEDGEMENT_LIFETIME));
    send_rumor(relays, keys, rumor, reply_key, &urls, now, expiration).await
}

/// The payment acknowledgement for credit `credit`, carrying a receipt
/// signed with the service key.
pub fn acknowledgement(ledger: &Ledger, keys: &Keys, credit: i64) -> anyhow::Result<UnsignedEvent> {
    let parts = ledger.acknowledgement(credit)?;
    let target = ReplyTarget {
        request: parts.request,
        payer: parts.payer,
        reply_key: parts.reply_key,
        service: keys.public_key(),
    };
    let receipt = Receipt::new(&target, parts.at, &parts.payments, parts.status)
        .context("a total out of range")?;
    anyhow::ensure!(
        receipt.total == parts.total,
        "credit {credit}'s total isn't the sum of the counted payments"
    );
    let receipt = keys.sign_event(receipt.to_unsigned())?;
    let ack = Acknowledgement::with_receipt(&target, parts.at, parts.payments, &receipt);
    Ok(ack.to_rumor())
}

/// Seals `rumor` with the service key, wraps it to `reply_key` and publishes
/// it to `urls`: in an ephemeral wrap, or in a stored one expiring at
/// `expiration`. Returns once a relay accepts it, with that relay; fails if
/// none did. The others answer in the background ([`Relays::publish_first`]).
pub async fn send_rumor(
    relays: &Relays,
    keys: &Keys,
    rumor: UnsignedEvent,
    reply_key: PublicKey,
    urls: &[RelayUrl],
    now: Timestamp,
    expiration: Option<Timestamp>,
) -> anyhow::Result<Vec<String>> {
    let randomness = Randomness::generate();
    let wrap = match expiration {
        None => wrap::seal_and_wrap(keys, rumor, reply_key, now, &randomness)?,
        Some(expiration) => {
            wrap::seal_and_store(keys, rumor, reply_key, now, expiration, &randomness)?
        }
    }
    .sign(&wrap::random_bytes());
    let published = relays.publish_first(&wrap, urls).await?;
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
