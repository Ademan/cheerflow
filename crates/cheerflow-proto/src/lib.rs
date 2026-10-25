//! The Cheerflow protocol (nip-XX): event kinds, amounts, and building and
//! checking each event. No I/O; callers pass in the time.

pub mod amount;
pub mod currency;
pub mod endpoint;
pub mod error;
pub mod kind;
pub mod method;
pub mod receipt;
pub mod reply;
pub mod request;
pub mod status;
mod tags;
#[cfg(test)]
mod vectors;
pub mod wrap;

pub use error::Error;

/// Keys with secret key `n`, for tests.
#[cfg(test)]
pub(crate) fn test_keys(n: u8) -> nostr::key::Keys {
    nostr::key::Keys::parse(&format!("{n:064x}")).unwrap()
}
