//! Why an event isn't valid.

use std::fmt;

use crate::amount::ParseError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The event isn't of the expected kind; holds the kind found.
    WrongKind(u16),
    /// The event's id or signature doesn't verify.
    BadSignature,
    /// NIP-44 decryption failed: not for this key, or corrupted.
    Decryption,
    /// A required tag is missing.
    MissingTag(&'static str),
    /// A tag that may appear only once appears more than once.
    DuplicateTag(&'static str),
    /// A tag's values don't have the required form.
    MalformedTag(&'static str),
    /// A tag's amount is well formed but out of range, or a request's
    /// amount is zero. On a request, a service replies
    /// `amount_out_of_range`.
    AmountOutOfRange(&'static str),
    /// Breaks some other rule, described.
    Invalid(&'static str),
}

impl Error {
    /// The error for a tag whose amount didn't parse.
    pub(crate) fn amount(tag: &'static str, error: ParseError) -> Error {
        match error {
            ParseError::OutOfRange => Error::AmountOutOfRange(tag),
            ParseError::Malformed => Error::MalformedTag(tag),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::WrongKind(kind) => write!(f, "unexpected kind {kind}"),
            Error::BadSignature => f.write_str("bad id or signature"),
            Error::Decryption => f.write_str("can't decrypt"),
            Error::MissingTag(tag) => write!(f, "missing `{tag}` tag"),
            Error::DuplicateTag(tag) => write!(f, "more than one `{tag}` tag"),
            Error::MalformedTag(tag) => write!(f, "malformed `{tag}` tag"),
            Error::AmountOutOfRange(tag) => write!(f, "`{tag}` amount out of range"),
            Error::Invalid(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for Error {}
