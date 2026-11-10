//! Where donations go (`cheerflow-wallet.md` §3.10.2): a [`Sink`], such as
//! Streamlabs, and the pass that prepares donations from credits and posts
//! them, recording the intent before each post and looking for a donation
//! whose post may have succeeded before trying it again
//! (`ledger-and-recovery.md` §5.1).

use std::future::Future;
use std::sync::Mutex;

use cheerflow_proto::currency::Currency;
use nostr::types::Timestamp;

use crate::delivery::Settings;
use crate::delivery::streamlabs::{self, Decision};
use crate::ledger::{Ledger, OpenPost, PostOutcome};
use crate::pipeline::Rates;
use crate::reconcile::EXPIRY_GRACE;

/// A donation as sent to a sink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Post {
    pub name: String,
    pub message: String,
    pub identifier: String,
    /// As Streamlabs takes it, e.g. `"5.00"`.
    pub amount: String,
    pub currency: Currency,
    /// Distinct among this app's posts, to find it again.
    pub created_at: Timestamp,
    /// Show an alert; otherwise only credit it (`skip_alert`).
    pub alert: bool,
}

/// Why a post didn't certainly succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostError {
    /// Certainly not created, and may succeed later: not sent (no token, no
    /// connection), or refused for now (rate limited).
    Unavailable(String),
    /// Refused for good, e.g. a value the sink won't take.
    Rejected(String),
    /// Refused because the token is expired or revoked (401, 403): not
    /// created, and worth retrying once the streamer reconnects.
    Unauthorized(String),
    /// Sent, but whether it was created is unknown (a timeout, a dropped
    /// connection, a server error).
    Unknown(String),
}

/// A place donations are posted to.
pub trait Sink {
    /// The name deliveries to it are recorded under.
    fn name(&self) -> &'static str;

    /// Creates the donation; returns the sink's id for it.
    fn post(&self, post: &Post) -> impl Future<Output = Result<String, PostError>> + Send;

    /// Looks for a donation posted earlier, by its `created_at` and
    /// contents. `Ok(None)`: it isn't there.
    fn find(&self, post: &Post) -> impl Future<Output = Result<Option<String>, PostError>> + Send;
}

/// A shared sink, so its owner can still look at it.
impl<S: Sink + Send + Sync> Sink for std::sync::Arc<S> {
    fn name(&self) -> &'static str {
        S::name(self)
    }

    fn post(&self, post: &Post) -> impl Future<Output = Result<String, PostError>> + Send {
        S::post(self, post)
    }

    fn find(&self, post: &Post) -> impl Future<Output = Result<Option<String>, PostError>> + Send {
        S::find(self, post)
    }
}

/// A sink and the settings that shape what goes to it.
pub struct Delivery<S> {
    pub sink: S,
    pub settings: Settings,
}

/// How long after an uncertain post to look for the donation, and post it
/// again if it isn't there (`cheerflow-wallet.md` §3.10.2).
pub const RECHECK_AFTER: u64 = 60;

/// A donation not posted this long after it was prepared is stuck: it goes
/// to the review queue (§3.17), while retries continue.
pub const STUCK_AFTER: u64 = 60 * 60;

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Delivered {
    /// Credits decided: donations prepared, and credits skipped.
    pub prepared: u32,
    pub skipped: u32,
    /// Donations now on the sink.
    pub posted: u32,
    /// Donations left to try again.
    pub retry: u32,
    /// Refused by the sink: for the review queue.
    pub failed: u32,
    /// Newly stuck: for the review queue.
    pub stuck: u32,
    /// The sink refused the token: the streamer must reconnect it.
    pub reconnect: bool,
}

/// Prepares a donation for each newly decidable credit, then posts every
/// open donation. One whose earlier post may have succeeded is looked for
/// [`RECHECK_AFTER`] that post, and posted again if it isn't there. A
/// donation alerts only if its request is still recent when posted. Errors
/// from the sink are recorded per donation; only the ledger failing fails
/// the pass.
pub async fn pass<S: Sink>(
    ledger: &mut Ledger,
    rates: &impl Rates,
    delivery: &Delivery<S>,
    now: Timestamp,
) -> anyhow::Result<Delivered> {
    let sink = delivery.sink.name();
    let mut delivered = Delivered::default();

    // A rate only if something may need converting.
    let quote = if ledger.has_undelivered(sink)? {
        let currency = streamlabs::fallback_currency(&delivery.settings);
        rates.quotes(&[currency], now).await.remove(&currency)
    } else {
        None
    };
    let decisions =
        ledger.prepare_deliveries(sink, &delivery.settings, quote.as_ref(), now, EXPIRY_GRACE)?;
    for (_, decision) in &decisions {
        match decision {
            Decision::Post(_) => delivered.prepared += 1,
            Decision::Skip(_) => delivered.skipped += 1,
            Decision::Wait(_) => {}
        }
    }

    for open in ledger.open_posts(sink)? {
        let fresh = now
            .as_secs()
            .saturating_sub(open.request_received_at.as_secs())
            < delivery.settings.alert_age;
        let outcome = match (open.posting, open.sent_created_at) {
            (true, Some(created_at)) => {
                let since = open.last_attempt.map_or(0, |at| at.as_secs());
                if now.as_secs().saturating_sub(since) < RECHECK_AFTER {
                    continue;
                }
                match delivery
                    .sink
                    .find(&to_post(&open, created_at, open.alert))
                    .await
                {
                    Ok(Some(id)) => PostOutcome::Posted(id),
                    // Not there: post it again, with the same created_at.
                    Ok(None) => {
                        post(ledger, &delivery.sink, &open, fresh, now, &mut delivered).await?
                    }
                    Err(error) => {
                        delivered.reconnect |= matches!(error, PostError::Unauthorized(_));
                        PostOutcome::Unknown(format!("looking for it: {}", message(&error)))
                    }
                }
            }
            _ => post(ledger, &delivery.sink, &open, fresh, now, &mut delivered).await?,
        };
        match &outcome {
            PostOutcome::Posted(_) => delivered.posted += 1,
            PostOutcome::Retry(_) | PostOutcome::Unknown(_) => delivered.retry += 1,
            PostOutcome::Failed(_) => delivered.failed += 1,
        }
        ledger.end_post(open.id, &outcome, now)?;
    }
    delivered.stuck = ledger.flag_stuck(sink, now, STUCK_AFTER)?;
    Ok(delivered)
}

/// Posts `open`, recording the intent first.
async fn post(
    ledger: &mut Ledger,
    sink: &impl Sink,
    open: &OpenPost,
    fresh: bool,
    now: Timestamp,
    delivered: &mut Delivered,
) -> anyhow::Result<PostOutcome> {
    let alert = open.alert && fresh;
    let created_at = ledger.start_post(sink.name(), open.id, alert, now)?;
    Ok(match sink.post(&to_post(open, created_at, alert)).await {
        Ok(id) => PostOutcome::Posted(id),
        Err(PostError::Unavailable(error)) => PostOutcome::Retry(error),
        Err(PostError::Unauthorized(error)) => {
            delivered.reconnect = true;
            PostOutcome::Retry(error)
        }
        Err(PostError::Rejected(error)) => PostOutcome::Failed(error),
        Err(PostError::Unknown(error)) => PostOutcome::Unknown(error),
    })
}

fn message(error: &PostError) -> &str {
    match error {
        PostError::Unavailable(m)
        | PostError::Rejected(m)
        | PostError::Unauthorized(m)
        | PostError::Unknown(m) => m,
    }
}

fn to_post(open: &OpenPost, created_at: Timestamp, alert: bool) -> Post {
    Post {
        name: open.name.clone(),
        message: open.message.clone(),
        identifier: open.identifier.clone(),
        amount: open.amount.clone(),
        currency: open.currency,
        created_at,
        alert,
    }
}

/// A sink in memory, for tests and for running without Streamlabs. Failures
/// can be queued for the next posts.
#[derive(Debug, Default)]
pub struct MockSink {
    state: Mutex<MockState>,
}

#[derive(Debug, Default)]
struct MockState {
    posted: Vec<(String, Post)>,
    failures: Vec<MockFailure>,
}

/// How the mock fails a post.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockFailure {
    Unavailable,
    Rejected,
    Unauthorized,
    /// Creates the donation, then reports the outcome unknown, as a lost
    /// response would.
    LostResponse,
    /// Doesn't create it, and reports the outcome unknown.
    Timeout,
}

impl MockSink {
    pub fn new() -> MockSink {
        MockSink::default()
    }

    /// Fails the next post this way (failures queue in order).
    pub fn fail_next(&self, failure: MockFailure) {
        self.state.lock().unwrap().failures.push(failure);
    }

    /// Every donation created, with its id.
    pub fn posted(&self) -> Vec<(String, Post)> {
        self.state.lock().unwrap().posted.clone()
    }
}

impl Sink for MockSink {
    fn name(&self) -> &'static str {
        "mock"
    }

    async fn post(&self, post: &Post) -> Result<String, PostError> {
        let mut state = self.state.lock().unwrap();
        let failure = (!state.failures.is_empty()).then(|| state.failures.remove(0));
        let create = |state: &mut MockState| {
            let id = (state.posted.len() + 1).to_string();
            state.posted.push((id.clone(), post.clone()));
            id
        };
        match failure {
            None => Ok(create(&mut state)),
            Some(MockFailure::Unavailable) => Err(PostError::Unavailable("no token".into())),
            Some(MockFailure::Rejected) => Err(PostError::Rejected("invalid amount".into())),
            Some(MockFailure::Unauthorized) => Err(PostError::Unauthorized("token expired".into())),
            Some(MockFailure::LostResponse) => {
                create(&mut state);
                Err(PostError::Unknown("connection reset".into()))
            }
            Some(MockFailure::Timeout) => Err(PostError::Unknown("timed out".into())),
        }
    }

    async fn find(&self, post: &Post) -> Result<Option<String>, PostError> {
        let state = self.state.lock().unwrap();
        Ok(state
            .posted
            .iter()
            .find(|(_, posted)| {
                posted.created_at == post.created_at
                    && posted.amount == post.amount
                    && posted.currency == post.currency
                    && posted.name == post.name
            })
            .map(|(id, _)| id.clone()))
    }
}

/// Checks that `pass` can run on the service's multi-threaded runtime.
#[allow(dead_code)]
fn pass_is_send(
    ledger: &mut Ledger,
    rates: &cheerflow_rates::Oracle<cheerflow_rates::Http>,
    delivery: &Delivery<MockSink>,
) {
    fn send<T: Send>(_: T) {}
    send(pass(ledger, rates, delivery, Timestamp::from_secs(0)));
}

impl Delivered {
    /// Whether the pass did anything worth reporting.
    pub fn is_empty(&self) -> bool {
        *self == Delivered::default()
    }
}
