//! Sending replies at least once (`ledger-and-recovery.md` §3, principle 4):
//! a reply is recorded in the ledger's outbox with its request (pipeline
//! step 13), or with its credit for a payment acknowledgement, and stays
//! there until relays have it. Sending happens in the background: the loop
//! starts each send and hears each relay's answer later, so a slow relay
//! holds nothing up.
//!
//! Each relay is tried until it accepts or refuses, with growing gaps
//! between tries ([`BACKOFF`]), so the viewer only needs to reach one honest
//! relay that took it.
//! - An invoice reply is done in the ledger at the first relay's
//!   acceptance; the other relays are tried, in memory only, while the
//!   invoice has [`RESEND_MARGIN`] left. A restart forgets them.
//! - An acknowledgement, whose rumor carries the signed receipt, goes in a
//!   stored wrap with an expiration, built and stored before its first send
//!   so every resend is the same event. Each relay's answer is kept in the
//!   ledger, and it's done once every relay has answered, or once it's
//!   older than [`ACKNOWLEDGEMENT_LIFETIME`].

use std::collections::HashMap;

use anyhow::Context;
use cheerflow_proto::receipt::{Acknowledgement, Receipt};
use cheerflow_proto::request::ReplyTarget;
use cheerflow_proto::wrap::{self, Randomness};
use nostr::event::{Event, EventId, SignEvent, UnsignedEvent};
use nostr::key::{Keys, PublicKey};
use nostr::types::{RelayUrl, Timestamp};

use crate::ledger::{Ledger, PendingReply, Settled, ToRelay};
use crate::relay::{Answer, Relays};

/// Replies whose invoice has less validity left than this aren't sent: too
/// little time for the viewer to pay.
pub const RESEND_MARGIN: u64 = 2 * 60;

/// How long relays are asked to keep an acknowledgement, from when it's
/// first sent; also how long after its credit one is still sent. Mainly for
/// the relays' benefit, letting them discard stale wraps.
pub const ACKNOWLEDGEMENT_LIFETIME: u64 = 7 * 24 * 60 * 60;

/// How long to wait, in seconds, before trying a relay again after its
/// first, second... failed try; the last repeats.
pub const BACKOFF: [u64; 6] = [30, 60, 2 * 60, 4 * 60, 8 * 60, 15 * 60];

/// An acknowledgement fewer relays than this took is reported: a viewer
/// may miss their receipt.
pub const WELL_DELIVERED: usize = 2;

/// What [`Outbox::flush`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Flushed {
    /// Sends started, one for each reply and relay.
    pub sent: u32,
    /// Acknowledgements given up on, too old to send, though some relay
    /// never answered.
    pub given_up: Vec<Settled>,
}

/// The replies being delivered, by outbox id, and which reply each wrap
/// carries.
#[derive(Default)]
pub struct Outbox {
    replies: HashMap<i64, Delivering>,
    wraps: HashMap<EventId, i64>,
}

struct Delivering {
    acknowledgement: bool,
    wrap: Event,
    /// Not sent after this.
    until: Timestamp,
    relays: HashMap<RelayUrl, Relay>,
    /// An invoice reply recorded as sent.
    sent: bool,
}

/// Where a reply stands with one relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Relay {
    /// Sent; tried `tries` times.
    Sending {
        tries: u32,
    },
    /// To send again at `at`; tried `tries` times.
    Due {
        at: u64,
        tries: u32,
    },
    Accepted,
    Refused,
}

impl Relay {
    fn answered(self) -> bool {
        matches!(self, Relay::Accepted | Relay::Refused)
    }
}

/// How long to wait after the `tries`th failed try.
fn backoff(tries: u32) -> u64 {
    let index = (tries.max(1) as usize - 1).min(BACKOFF.len() - 1);
    BACKOFF[index]
}

impl Outbox {
    /// Starts sending what's due: every reply in the outbox not yet being
    /// delivered, and each relay due another try. Returns at once; the
    /// relays' answers come to [`Outbox::answered`]. Takes the ledger
    /// mutably only so callers' futures are `Send`: SQLite's connection
    /// isn't `Sync`.
    pub fn flush(
        &mut self,
        ledger: &mut Ledger,
        relays: &Relays,
        keys: &Keys,
        now: Timestamp,
    ) -> anyhow::Result<Flushed> {
        let mut flushed = Flushed {
            given_up: ledger.give_up_acknowledgements(now, ACKNOWLEDGEMENT_LIFETIME)?,
            ..Flushed::default()
        };
        for settled in &flushed.given_up {
            self.forget(settled.outbox_id);
        }
        let stale: Vec<i64> = self
            .replies
            .iter()
            .filter(|(_, delivering)| delivering.until < now)
            .map(|(&id, _)| id)
            .collect();
        for id in stale {
            self.forget(id);
        }
        for reply in ledger.pending_replies(now, RESEND_MARGIN, ACKNOWLEDGEMENT_LIFETIME)? {
            if self.replies.contains_key(&reply.id) {
                continue;
            }
            let id = reply.id;
            let delivering = start(ledger, keys, reply, now)?;
            self.wraps.insert(delivering.wrap.id, id);
            self.replies.insert(id, delivering);
            // Every relay answered before a restart, but it wasn't settled.
            if self.answered_by_all(id) {
                self.settle(ledger, id, now)?;
            }
        }
        for (&id, delivering) in &mut self.replies {
            let mut due = Vec::new();
            for (relay, state) in &mut delivering.relays {
                if let Relay::Due { at, tries } = *state
                    && at <= now.as_secs()
                {
                    *state = Relay::Sending { tries: tries + 1 };
                    due.push(relay.clone());
                }
            }
            if due.is_empty() {
                continue;
            }
            if delivering.acknowledgement {
                for relay in &due {
                    ledger.relay_attempt(id, relay.as_str(), now)?;
                }
            }
            relays.send(&delivering.wrap, &due);
            flushed.sent += due.len() as u32;
        }
        Ok(flushed)
    }

    /// Takes a relay's answer to a wrap the outbox sent, recording it.
    /// Returns the acknowledgement it settled, if it was the last relay to
    /// answer one. Ignores answers to anything else.
    pub fn answered(
        &mut self,
        ledger: &mut Ledger,
        answer: &Answer,
        now: Timestamp,
    ) -> anyhow::Result<Option<Settled>> {
        let Some(&id) = self.wraps.get(&answer.event) else {
            return Ok(None);
        };
        let Some(delivering) = self.replies.get_mut(&id) else {
            return Ok(None);
        };
        let Some(state) = delivering.relays.get_mut(&answer.relay) else {
            return Ok(None);
        };
        if state.answered() {
            return Ok(None);
        }
        let relay = answer.relay.as_str();
        match &answer.result {
            Ok(()) => {
                *state = Relay::Accepted;
                if delivering.acknowledgement {
                    ledger.relay_answered(id, relay, None, now)?;
                } else if !delivering.sent {
                    ledger.reply_sent(id, &[relay.to_owned()], now)?;
                    delivering.sent = true;
                }
            }
            Err(why) if answer.refused => {
                *state = Relay::Refused;
                if delivering.acknowledgement {
                    ledger.relay_answered(id, relay, Some(why), now)?;
                }
            }
            // No answer yet: try again later. A late `OK` may still come.
            Err(_) => {
                if let Relay::Sending { tries } = *state {
                    *state = Relay::Due {
                        at: now.as_secs() + backoff(tries),
                        tries,
                    };
                }
                return Ok(None);
            }
        }
        if !self.answered_by_all(id) {
            return Ok(None);
        }
        self.settle(ledger, id, now)
    }

    fn answered_by_all(&self, id: i64) -> bool {
        self.replies
            .get(&id)
            .is_some_and(|delivering| delivering.relays.values().all(|state| state.answered()))
    }

    /// Done with reply `id`, every relay having answered: an
    /// acknowledgement is settled; an invoice reply no relay took is
    /// recorded as refused.
    fn settle(
        &mut self,
        ledger: &mut Ledger,
        id: i64,
        now: Timestamp,
    ) -> anyhow::Result<Option<Settled>> {
        let Some(delivering) = self.replies.get(&id) else {
            return Ok(None);
        };
        let settled = if delivering.acknowledgement {
            Some(ledger.acknowledgement_done(id, now)?)
        } else {
            if !delivering.sent {
                let refused: Vec<String> = delivering
                    .relays
                    .keys()
                    .map(|relay| relay.to_string())
                    .collect();
                ledger.reply_refused(id, &refused, now)?;
            }
            None
        };
        self.forget(id);
        Ok(settled)
    }

    fn forget(&mut self, id: i64) {
        if let Some(delivering) = self.replies.remove(&id) {
            self.wraps.remove(&delivering.wrap.id);
        }
    }
}

/// Begins delivering `reply`: its wrap, built and for an acknowledgement
/// stored, and each relay due now unless it already answered.
fn start(
    ledger: &mut Ledger,
    keys: &Keys,
    reply: PendingReply,
    now: Timestamp,
) -> anyhow::Result<Delivering> {
    let reply_key = PublicKey::from_hex(&reply.reply_key)?;
    let due = |tries| Relay::Due {
        at: now.as_secs(),
        tries,
    };
    let (wrap, relays) = match reply.acknowledges {
        Some(credit) => {
            let wrap = match &reply.wrap {
                Some(wrap) => Event::from_json(wrap)?,
                None => {
                    let rumor = match reply.rumor {
                        Some(rumor) => rumor,
                        None => {
                            let rumor = acknowledgement(ledger, keys, credit)?.as_json();
                            ledger.store_rumor(reply.id, &rumor)?;
                            rumor
                        }
                    };
                    let expiration = Timestamp::from_secs(now.as_secs() + ACKNOWLEDGEMENT_LIFETIME);
                    let wrap = wrap_rumor(
                        keys,
                        UnsignedEvent::from_json(&rumor)?,
                        reply_key,
                        now,
                        Some(expiration),
                    )?;
                    ledger.store_wrap(reply.id, &wrap.as_json())?;
                    wrap
                }
            };
            let relays = ledger
                .acknowledgement_relays(reply.id, &reply.relays)?
                .into_iter()
                .map(|delivery| {
                    let state = match delivery.state {
                        ToRelay::Waiting => due(delivery.attempts),
                        ToRelay::Accepted => Relay::Accepted,
                        ToRelay::Refused(_) => Relay::Refused,
                    };
                    Ok((RelayUrl::parse(&delivery.url)?, state))
                })
                .collect::<anyhow::Result<_>>()?;
            (wrap, relays)
        }
        None => {
            let rumor = UnsignedEvent::from_json(reply.rumor.as_ref().context("no rumor")?)?;
            let wrap = wrap_rumor(keys, rumor, reply_key, now, None)?;
            let relays = reply
                .relays
                .iter()
                .map(|relay| Ok((RelayUrl::parse(relay)?, due(0))))
                .collect::<anyhow::Result<_>>()?;
            (wrap, relays)
        }
    };
    Ok(Delivering {
        acknowledgement: reply.acknowledges.is_some(),
        wrap,
        until: reply.until,
        relays,
        sent: false,
    })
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

/// Seals `rumor` with the service key and wraps it to `reply_key`: in an
/// ephemeral wrap, or in a stored one expiring at `expiration`.
pub fn wrap_rumor(
    keys: &Keys,
    rumor: UnsignedEvent,
    reply_key: PublicKey,
    now: Timestamp,
    expiration: Option<Timestamp>,
) -> anyhow::Result<Event> {
    let randomness = Randomness::generate();
    let wrap = match expiration {
        None => wrap::seal_and_wrap(keys, rumor, reply_key, now, &randomness)?,
        Some(expiration) => {
            wrap::seal_and_store(keys, rumor, reply_key, now, expiration, &randomness)?
        }
    };
    Ok(wrap.sign(&wrap::random_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The gap grows with each failed try, then stays at the longest.
    #[test]
    fn tries_back_off() {
        let gaps: Vec<u64> = (1..=8).map(backoff).collect();
        assert_eq!(gaps, [30, 60, 120, 240, 480, 900, 900, 900]);
    }
}
