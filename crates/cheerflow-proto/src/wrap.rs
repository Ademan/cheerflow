//! Sealing and wrapping rumors (NIP-59), in the ephemeral `kind:21059` wrap
//! or, for payment acknowledgements, the stored `kind:1059` wrap with an
//! expiration, and opening them again.
//!
//! The seal and NIP-44 encryption are rust-nostr's. The wraps are built
//! here, since rust-nostr builds only `kind:1059` wraps, without an
//! expiration. Every random input is passed in ([`Randomness`]), so test
//! vectors are reproducible.

use nostr::event::{Event, EventId, UnsignedEvent};
use nostr::key::{Keys, PublicKey, SecretKey};
use nostr::nips::nip44::{self, Nonce};
use nostr::types::Timestamp;
use secp256k1::Secp256k1;

use crate::error::Error;
use crate::kind;
use crate::reply::Reply;
use crate::tags::{TagList, tag};

/// NIP-59's range for a seal's `created_at`, and a stored wrap's: up to two
/// days before now.
pub const SEAL_TWEAK_SECONDS: u64 = 2 * 24 * 60 * 60;

/// The longest wrap `content` [`open`] will decrypt, in bytes. A request or
/// reply is a few kilobytes at most; this bounds the work an attacker can
/// cause.
pub const MAX_WRAP_CONTENT: usize = 64 * 1024;

/// The random inputs to [`seal_and_wrap`].
pub struct Randomness {
    /// The wrap's one-time key.
    pub wrap_key: SecretKey,
    /// NIP-44 nonces for the seal's and the wrap's content.
    pub seal_nonce: [u8; 32],
    pub wrap_nonce: [u8; 32],
    /// How far before `now` to date the seal; less than
    /// [`SEAL_TWEAK_SECONDS`].
    pub seal_delay: u64,
    /// Auxiliary randomness for the seal's BIP-340 signature.
    pub seal_aux: [u8; 32],
    /// How far before `now` to date a stored wrap; less than
    /// [`SEAL_TWEAK_SECONDS`]. An ephemeral wrap is dated `now`.
    pub wrap_delay: u64,
}

impl Randomness {
    /// Fresh randomness from the operating system.
    pub fn generate() -> Randomness {
        let delay = || u64::from_le_bytes(random_bytes()[..8].try_into().expect("8 bytes"));
        Randomness {
            wrap_key: SecretKey::generate(),
            seal_nonce: random_bytes(),
            wrap_nonce: random_bytes(),
            seal_delay: delay() % SEAL_TWEAK_SECONDS,
            seal_aux: random_bytes(),
            wrap_delay: delay() % SEAL_TWEAK_SECONDS,
        }
    }
}

/// 32 random bytes, from the operating system through rust-nostr. A secret
/// key is uniform over all but a negligible fraction of 32-byte strings.
pub fn random_bytes() -> [u8; 32] {
    SecretKey::generate().to_secret_bytes()
}

/// A wrap ready to sign. Proof of work changes `event`'s tags and
/// `created_at` before [`UnsignedWrap::sign`].
pub struct UnsignedWrap {
    pub event: UnsignedEvent,
    keys: Keys,
}

impl UnsignedWrap {
    /// Signs with the wrap's one-time key, using `aux` as the BIP-340
    /// auxiliary randomness.
    pub fn sign(self, aux: &[u8; 32]) -> Event {
        sign(&self.keys, self.event, aux)
    }
}

/// Seals `rumor` with `author` (whose public key must be the rumor's) and
/// wraps the seal to `recipient` in an ephemeral `kind:21059`, dated `now`.
pub fn seal_and_wrap(
    author: &Keys,
    rumor: UnsignedEvent,
    recipient: PublicKey,
    now: Timestamp,
    randomness: &Randomness,
) -> Result<UnsignedWrap, Error> {
    seal_and_wrap_as(author, rumor, recipient, now, randomness, None)
}

/// As [`seal_and_wrap`], but in a stored `kind:1059` wrap, as payment
/// acknowledgements are sent: dated up to two days before `now` as NIP-59
/// describes, and expiring ([NIP-40]) at `expiration`, which is counted from
/// `now`, not from the wrap's date.
///
/// [NIP-40]: https://github.com/nostr-protocol/nips/blob/master/40.md
pub fn seal_and_store(
    author: &Keys,
    rumor: UnsignedEvent,
    recipient: PublicKey,
    now: Timestamp,
    expiration: Timestamp,
    randomness: &Randomness,
) -> Result<UnsignedWrap, Error> {
    seal_and_wrap_as(author, rumor, recipient, now, randomness, Some(expiration))
}

fn seal_and_wrap_as(
    author: &Keys,
    mut rumor: UnsignedEvent,
    recipient: PublicKey,
    now: Timestamp,
    randomness: &Randomness,
    expiration: Option<Timestamp>,
) -> Result<UnsignedWrap, Error> {
    if rumor.pubkey != author.public_key() {
        return Err(Error::Invalid("the rumor's pubkey isn't the author's"));
    }
    rumor.ensure_id();
    let sealed_rumor = encrypt(
        author.secret_key(),
        recipient,
        &rumor.as_json(),
        randomness.seal_nonce,
    )?;
    let seal_created_at = Timestamp::from_secs(now.as_secs().saturating_sub(randomness.seal_delay));
    let seal = UnsignedEvent::new(
        author.public_key(),
        seal_created_at,
        kind::SEAL,
        [],
        sealed_rumor,
    );
    let seal = sign(author, seal, &randomness.seal_aux);

    let keys = Keys::new(randomness.wrap_key.clone());
    let content = encrypt(
        keys.secret_key(),
        recipient,
        &seal.as_json(),
        randomness.wrap_nonce,
    )?;
    let mut tags = vec![tag(["p", &recipient.to_hex()])];
    let (kind, created_at) = match expiration {
        None => (kind::WRAP, now),
        Some(expiration) => {
            tags.push(tag(["expiration", &expiration.as_secs().to_string()]));
            let delay = randomness.wrap_delay;
            let created_at = Timestamp::from_secs(now.as_secs().saturating_sub(delay));
            (kind::STORED_WRAP, created_at)
        }
    };
    let event = UnsignedEvent::new(keys.public_key(), created_at, kind, tags, content);
    Ok(UnsignedWrap { event, keys })
}

pub(crate) fn encrypt(
    secret_key: &SecretKey,
    recipient: PublicKey,
    plaintext: &str,
    nonce: [u8; 32],
) -> Result<String, Error> {
    nip44::encrypt_with_nonce(secret_key, &recipient, plaintext, Nonce::V2(nonce))
        .map_err(|_| Error::Invalid("NIP-44 encryption failed"))
}

pub(crate) fn sign(keys: &Keys, mut event: UnsignedEvent, aux: &[u8; 32]) -> Event {
    let id = event.id();
    let secp = Secp256k1::signing_only();
    let sig = keys.sign_schnorr_with_aux_rand(&secp, id.as_bytes(), aux);
    event
        .add_signature(sig)
        .expect("we computed the id and signed it")
}

/// An opened wrap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opened {
    /// The seal's author, authenticated by its signature. The rumor's
    /// `pubkey` equals it.
    pub author: PublicKey,
    /// The rumor, with its `id` replaced by the one computed from it.
    pub rumor: UnsignedEvent,
    /// The seal, kept as evidence: revealing it with the conversation key
    /// between its author and the recipient proves what the author sent.
    pub seal: Event,
}

/// Opens a wrap addressed to `recipient`, ephemeral or stored. Checks the
/// wrap's content size ([`MAX_WRAP_CONTENT`]), kind, signature and that one of its `p` tags is
/// `recipient` (others, such as decoys, are ignored and needn't be valid
/// keys); the seal's kind, signature and empty
/// tags; and that the rumor's `pubkey` is the seal's author. Doesn't check
/// timestamps or expiration.
pub fn open(recipient: &Keys, wrap: &Event) -> Result<Opened, Error> {
    // First, since verifying the signature also costs time in the size.
    if wrap.content.len() > MAX_WRAP_CONTENT {
        return Err(Error::Invalid("the wrap is too large"));
    }
    if wrap.kind != kind::WRAP && wrap.kind != kind::STORED_WRAP {
        return Err(Error::WrongKind(wrap.kind.as_u16()));
    }
    let recipient_hex = recipient.public_key().to_hex();
    let addressed = TagList::new(&wrap.tags)
        .all("p")
        .any(|p| p.get_optional(1) == Some(recipient_hex.as_str()));
    if !addressed {
        return Err(Error::Invalid("the wrap isn't addressed to this key"));
    }
    wrap.verify().map_err(|_| Error::BadSignature)?;

    let seal = decrypt(recipient, wrap.pubkey, &wrap.content)?;
    let seal = Event::from_json(seal).map_err(|_| Error::Invalid("the seal isn't an event"))?;
    if seal.kind != kind::SEAL {
        return Err(Error::WrongKind(seal.kind.as_u16()));
    }
    seal.verify().map_err(|_| Error::BadSignature)?;
    if !seal.tags.is_empty() {
        return Err(Error::Invalid("the seal has tags"));
    }

    let rumor = decrypt(recipient, seal.pubkey, &seal.content)?;
    let mut rumor =
        UnsignedEvent::from_json(rumor).map_err(|_| Error::Invalid("the rumor isn't an event"))?;
    if rumor.pubkey != seal.pubkey {
        return Err(Error::Invalid("the rumor's pubkey isn't the seal's author"));
    }
    rumor.id = Some(rumor.compute_id());
    Ok(Opened {
        author: seal.pubkey,
        rumor,
        seal,
    })
}

fn decrypt(recipient: &Keys, sender: PublicKey, payload: &str) -> Result<String, Error> {
    nip44::decrypt(recipient.secret_key(), &sender, payload).map_err(|_| Error::Decryption)
}

impl Opened {
    /// The rumor's id, as computed by the recipient.
    pub fn id(&self) -> EventId {
        self.rumor.id.expect("set by open")
    }

    /// The client's checks on a reply (the NIP's Verification steps 2 and 3,
    /// step 1 being the endpoint's own signature): sealed by `service`, the
    /// key the endpoint names, of kind 2843, and for `request`.
    pub fn reply_for(&self, service: PublicKey, request: EventId) -> Result<Reply, Error> {
        if self.author != service {
            return Err(Error::Invalid("not sealed by the endpoint's service key"));
        }
        let reply = Reply::from_rumor(&self.rumor)?;
        if reply.request != request {
            return Err(Error::Invalid("a reply to another request"));
        }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reply::{ErrorCode, ErrorReply};
    use crate::request::{ReplyTarget, Request};
    use crate::test_keys;

    fn randomness(seed: u8) -> Randomness {
        Randomness {
            wrap_key: SecretKey::from_slice(&[seed; 32]).unwrap(),
            seal_nonce: [seed.wrapping_add(1); 32],
            wrap_nonce: [seed.wrapping_add(2); 32],
            seal_delay: 3600,
            seal_aux: [seed.wrapping_add(3); 32],
            wrap_delay: 7200,
        }
    }

    const NOW: Timestamp = Timestamp::from_secs(1_761_068_700);

    fn rumor(author: &Keys) -> UnsignedEvent {
        UnsignedEvent::new(
            author.public_key(),
            NOW,
            kind::REQUEST,
            [tag(["x", "y"])],
            "hello",
        )
    }

    #[test]
    fn round_trip() {
        let (author, recipient) = (test_keys(3), test_keys(2));
        let wrap = seal_and_wrap(
            &author,
            rumor(&author),
            recipient.public_key(),
            NOW,
            &randomness(9),
        )
        .unwrap()
        .sign(&[5; 32]);
        assert_eq!(wrap.kind, kind::WRAP);
        assert_eq!(wrap.created_at, NOW);
        assert_eq!(wrap.pubkey, Keys::new(randomness(9).wrap_key).public_key());
        let opened = open(&recipient, &wrap).unwrap();
        assert_eq!(opened.author, author.public_key());
        assert_eq!(opened.seal.created_at, NOW - 3600);
        assert_eq!(opened.rumor.content, "hello");
        assert_eq!(opened.id(), rumor(&author).compute_id());
        // Only the recipient can open it.
        assert_eq!(
            open(&author, &wrap),
            Err(Error::Invalid("the wrap isn't addressed to this key"))
        );
    }

    #[test]
    fn stored() {
        let (author, recipient) = (test_keys(3), test_keys(2));
        let expiration = NOW + 7 * 86_400;
        let wrap = seal_and_store(
            &author,
            rumor(&author),
            recipient.public_key(),
            NOW,
            expiration,
            &randomness(9),
        )
        .unwrap()
        .sign(&[5; 32]);
        assert_eq!(wrap.kind, kind::STORED_WRAP);
        assert_eq!(wrap.created_at, NOW - 7200);
        let tags: Vec<Vec<String>> = wrap.tags.iter().map(|t| t.as_slice().to_vec()).collect();
        assert_eq!(
            tags,
            [
                vec!["p".to_owned(), recipient.public_key().to_hex()],
                vec!["expiration".to_owned(), expiration.as_secs().to_string()],
            ]
        );
        let opened = open(&recipient, &wrap).unwrap();
        assert_eq!(opened.author, author.public_key());
        assert_eq!(opened.id(), rumor(&author).compute_id());
        assert!(Randomness::generate().wrap_delay < SEAL_TWEAK_SECONDS);
    }

    #[test]
    fn deterministic() {
        let (author, recipient) = (test_keys(3), test_keys(2));
        let make = || {
            seal_and_wrap(
                &author,
                rumor(&author),
                recipient.public_key(),
                NOW,
                &randomness(9),
            )
            .unwrap()
            .sign(&[5; 32])
        };
        assert_eq!(make(), make());
        let generated = |r: &Randomness| {
            seal_and_wrap(&author, rumor(&author), recipient.public_key(), NOW, r)
                .unwrap()
                .sign(&random_bytes())
        };
        let (a, b) = (Randomness::generate(), Randomness::generate());
        assert!(a.seal_delay < SEAL_TWEAK_SECONDS);
        assert_ne!(generated(&a).content, generated(&b).content);
    }

    #[test]
    fn rejects_tampering() {
        let (author, recipient) = (test_keys(3), test_keys(2));
        let wrap = seal_and_wrap(
            &author,
            rumor(&author),
            recipient.public_key(),
            NOW,
            &randomness(9),
        )
        .unwrap()
        .sign(&[5; 32]);

        let mut changed = wrap.clone();
        changed.created_at = changed.created_at + 1;
        assert_eq!(open(&recipient, &changed), Err(Error::BadSignature));

        // Size is checked before the signature.
        let mut changed = wrap.clone();
        changed.content = "A".repeat(MAX_WRAP_CONTENT + 1);
        assert_eq!(
            open(&recipient, &changed),
            Err(Error::Invalid("the wrap is too large"))
        );

        // A wrap re-signed around a garbled payload.
        let mut unsigned = seal_and_wrap(
            &author,
            rumor(&author),
            recipient.public_key(),
            NOW,
            &randomness(9),
        )
        .unwrap();
        unsigned.event.content.replace_range(10..14, "AAAA");
        assert_eq!(
            open(&recipient, &unsigned.sign(&[5; 32])),
            Err(Error::Decryption)
        );

        // The wrong kind, or a second `p`.
        let mut unsigned = seal_and_wrap(
            &author,
            rumor(&author),
            recipient.public_key(),
            NOW,
            &randomness(9),
        )
        .unwrap();
        unsigned.event.kind = nostr::event::Kind::TextNote;
        assert_eq!(
            open(&recipient, &unsigned.sign(&[5; 32])),
            Err(Error::WrongKind(1))
        );
        let mut unsigned = seal_and_wrap(
            &author,
            rumor(&author),
            recipient.public_key(),
            NOW,
            &randomness(9),
        )
        .unwrap();
        unsigned
            .event
            .tags
            .push(tag(["p", &author.public_key().to_hex()]));
        unsigned.event.tags.push(tag(["p", "decoy"]));
        // Other `p` tags, even ones that aren't keys, are ignored.
        assert!(open(&recipient, &unsigned.sign(&[5; 32])).is_ok());
    }

    /// Builds a wrap by hand around a seal of our choosing.
    fn wrap_seal(seal: &Event, recipient: PublicKey) -> Event {
        let r = randomness(9);
        let keys = Keys::new(r.wrap_key.clone());
        let content = encrypt(keys.secret_key(), recipient, &seal.as_json(), r.wrap_nonce).unwrap();
        let event = UnsignedEvent::new(
            keys.public_key(),
            NOW,
            kind::WRAP,
            [tag(["p", &recipient.to_hex()])],
            content,
        );
        sign(&keys, event, &[5; 32])
    }

    #[test]
    fn rejects_bad_seals() {
        let (author, recipient, impostor) = (test_keys(3), test_keys(2), test_keys(6));
        let seal_of = |rumor: &UnsignedEvent, tags: Vec<nostr::event::Tag>, kind| {
            let content = encrypt(
                author.secret_key(),
                recipient.public_key(),
                &rumor.as_json(),
                [1; 32],
            )
            .unwrap();
            sign(
                &author,
                UnsignedEvent::new(author.public_key(), NOW, kind, tags, content),
                &[2; 32],
            )
        };

        // A rumor claiming another author.
        let forged = rumor(&impostor);
        let wrap = wrap_seal(
            &seal_of(&forged, vec![], kind::SEAL),
            recipient.public_key(),
        );
        assert_eq!(
            open(&recipient, &wrap),
            Err(Error::Invalid("the rumor's pubkey isn't the seal's author"))
        );

        let good = rumor(&author);
        let wrap = wrap_seal(
            &seal_of(&good, vec![tag(["p", "x"])], kind::SEAL),
            recipient.public_key(),
        );
        assert_eq!(
            open(&recipient, &wrap),
            Err(Error::Invalid("the seal has tags"))
        );

        let wrap = wrap_seal(
            &seal_of(&good, vec![], nostr::event::Kind::TextNote),
            recipient.public_key(),
        );
        assert_eq!(open(&recipient, &wrap), Err(Error::WrongKind(1)));

        let mut bad_sig = seal_of(&good, vec![], kind::SEAL);
        bad_sig.created_at = bad_sig.created_at + 1;
        let wrap = wrap_seal(&bad_sig, recipient.public_key());
        assert_eq!(open(&recipient, &wrap), Err(Error::BadSignature));

        // A rumor carrying a wrong id: the computed one is used.
        let mut lying = rumor(&author);
        lying.id = Some(EventId::from_byte_array([0; 32]));
        let wrap = wrap_seal(&seal_of(&lying, vec![], kind::SEAL), recipient.public_key());
        assert_eq!(
            open(&recipient, &wrap).unwrap().id(),
            rumor(&author).compute_id()
        );

        // seal_and_wrap refuses a rumor that isn't the author's.
        assert!(
            seal_and_wrap(
                &author,
                rumor(&impostor),
                recipient.public_key(),
                NOW,
                &randomness(9)
            )
            .is_err()
        );
    }

    #[test]
    fn request_and_reply() {
        let (payer, service, reply_keys, identity) =
            (test_keys(3), test_keys(2), test_keys(4), test_keys(1));
        let request = Request {
            payer: payer.public_key(),
            created_at: NOW,
            service: service.public_key(),
            endpoint: nostr::nips::nip01::Coordinate::new(kind::ENDPOINT, identity.public_key()),
            reply_key: reply_keys.public_key(),
            amount: crate::amount::Amount::parse("0.00001000", "BTC").unwrap(),
            name: None,
            live_event: None,
            message: String::new(),
        };
        let rumor = request.to_rumor();
        let request_id = rumor.id.unwrap();
        let wrap = seal_and_wrap(&payer, rumor, service.public_key(), NOW, &randomness(9))
            .unwrap()
            .sign(&[5; 32]);

        // The service opens it and replies to the reply key.
        let opened = open(&service, &wrap).unwrap();
        let target = ReplyTarget::from_rumor(&opened.rumor).unwrap();
        assert_eq!(target.request, request_id);
        let reply = Reply::error(
            &target,
            NOW + 1,
            ErrorReply {
                code: ErrorCode::Busy,
                retry_after: None,
                message: String::new(),
            },
        );
        let wrap = seal_and_wrap(
            &service,
            reply.to_rumor(),
            target.reply_key,
            NOW + 1,
            &randomness(10),
        )
        .unwrap()
        .sign(&[6; 32]);

        // The client checks it.
        let opened = open(&reply_keys, &wrap).unwrap();
        assert_eq!(
            opened.reply_for(service.public_key(), request_id),
            Ok(reply)
        );
        assert_eq!(
            opened.reply_for(identity.public_key(), request_id),
            Err(Error::Invalid("not sealed by the endpoint's service key"))
        );
        assert_eq!(
            opened.reply_for(service.public_key(), EventId::from_byte_array([1; 32])),
            Err(Error::Invalid("a reply to another request"))
        );
    }
}
