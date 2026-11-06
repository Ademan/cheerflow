//! Fetching a URL: [`Http`] outside tests, on both targets.

use std::fmt;
use std::future::Future;
use std::time::Duration;

/// `Send` on native targets, where the service's runtime may move futures
/// between threads; nothing in the browser, where `fetch` futures aren't.
#[cfg(not(target_arch = "wasm32"))]
pub trait MaybeSend: Send {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Send> MaybeSend for T {}
#[cfg(target_arch = "wasm32")]
pub trait MaybeSend {}
#[cfg(target_arch = "wasm32")]
impl<T> MaybeSend for T {}

/// Why a fetch failed, for logs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchError(pub String);

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FetchError {}

/// An HTTP GET returning the body of a successful response.
pub trait Fetch {
    fn get(&self, url: &str) -> impl Future<Output = Result<String, FetchError>> + MaybeSend;
}

/// How long one source gets (`cheerflow-wallet.md` §3.11).
pub const TIMEOUT: Duration = Duration::from_secs(3);

/// [`Fetch`] over `reqwest`: rustls natively, the browser's `fetch` in wasm.
#[derive(Clone, Debug)]
pub struct Http {
    client: reqwest::Client,
    timeout: Duration,
}

impl Http {
    pub fn new() -> Result<Http, FetchError> {
        Http::with_timeout(TIMEOUT)
    }

    pub fn with_timeout(timeout: Duration) -> Result<Http, FetchError> {
        let builder = reqwest::Client::builder();
        // A browser sets its own User-Agent.
        #[cfg(not(target_arch = "wasm32"))]
        let builder = builder.user_agent(concat!("cheerflow/", env!("CARGO_PKG_VERSION")));
        let client = builder.build().map_err(|e| FetchError(e.to_string()))?;
        Ok(Http { client, timeout })
    }
}

impl Fetch for Http {
    async fn get(&self, url: &str) -> Result<String, FetchError> {
        let error = |e: reqwest::Error| FetchError(e.to_string());
        let response = self
            .client
            .get(url)
            .timeout(self.timeout)
            .send()
            .await
            .map_err(error)?
            .error_for_status()
            .map_err(error)?;
        response.text().await.map_err(error)
    }
}
