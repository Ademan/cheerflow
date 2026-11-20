//! The payer side of the Cheerflow protocol (nip-XX), as the cheer page
//! (`cheerflow-spa`) needs it, without any UI: reading a cheer link,
//! resolving the endpoint and status, checking the form, and sending a
//! request and waiting for its reply, checking the invoice, the pay screen,
//! what the acknowledgements add up to, the local payment history, and
//! keeping the resolved link current.
//! Builds natively, so it is tested natively, and for the browser.

pub mod clock;
pub mod form;
pub mod history;
pub mod link;
pub mod outcome;
pub mod pay;
pub mod pow;
pub mod resolve;
pub mod send;
pub mod verify;
pub mod watch;

/// Keys with secret key `n`, for tests.
#[cfg(test)]
pub(crate) fn test_keys(n: u8) -> nostr::key::Keys {
    nostr::key::Keys::parse(&format!("{n:064x}")).unwrap()
}

/// An event of `kind` by `keys` at `at`, with `tags`, for tests.
#[cfg(test)]
pub(crate) fn signed(
    keys: &nostr::key::Keys,
    kind: nostr::event::Kind,
    at: u64,
    tags: &[&[&str]],
) -> nostr::event::Event {
    use nostr::event::{SignEvent, Tag, Tags, UnsignedEvent};
    let tags = tags
        .iter()
        .map(|tag| Tag::parse(tag.to_vec()).unwrap())
        .collect();
    let unsigned = UnsignedEvent::new(
        keys.public_key(),
        nostr::types::Timestamp::from_secs(at),
        kind,
        Tags::from_list(tags),
        "",
    );
    keys.sign_event(unsigned).unwrap()
}
