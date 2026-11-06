//! BTC exchange rates for Cheerflow (`cheerflow-wallet.md` §3.11): several
//! keyless sources, combined by the median and 1% rule, cached, with
//! failing sources skipped. Shared by the streamer's app and the SPA; only
//! the sources differ ([`Source::native_defaults`],
//! [`Source::browser_defaults`]).

mod aggregate;
mod fetch;
mod number;
mod oracle;
mod source;

pub use fetch::{Fetch, FetchError, Http, MaybeSend, TIMEOUT};
pub use oracle::{Failure, Oracle, Timing};
pub use source::{Request, Source};
