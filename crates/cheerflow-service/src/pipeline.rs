//! Handling a request (`cheerflow-wallet.md` §3.4): from a wrap addressed to
//! the service key to an invoice recorded in the ledger, an error to send, or
//! nothing at all. Admission is only the cap and the proof-of-work tiers
//! (§3.13); reserved slots come later.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;

use anyhow::Context;
use cheerflow_proto::amount::{Amount, Denomination, Sats, sats_from_fiat};
use cheerflow_proto::currency::Currency;
use cheerflow_proto::endpoint::Endpoint;
use cheerflow_proto::error::Error;
use cheerflow_proto::method::Method;
use cheerflow_proto::reply::{
    ArkDestination, Bolt11, ErrorCode, ErrorReply, Invoice, Quote, Reply,
};
use cheerflow_proto::request::{MAX_CLOCK_DIFFERENCE, ReplyTarget, Request};
use cheerflow_proto::wrap;
use nostr::event::{Event, EventId};
use nostr::key::Keys;
use nostr::nips::nip01::Coordinate;
use nostr::nips::nip13;
use nostr::types::{RelayUrl, Timestamp};

use crate::credit;
use crate::instrument::Admission;
use crate::ledger::{Ledger, NewRequest};
use crate::outbox;
use crate::relay::Relays;

/// The most request ids remembered for replay protection (step 6), about
/// 10 MB. Past this, the oldest are forgotten and the floor rises past them.
pub const MAX_SEEN: usize = 65_536;

/// The pipeline's settings (§3.16).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// How long an invoice is valid (T), in seconds.
    pub validity: u64,
    /// The most unpaid, unexpired invoices at once.
    pub cap: u32,
    /// The streamer's name, for the BOLT11 memo.
    pub streamer: String,
    /// A display label for the Ark server, on every Ark destination.
    pub ark_label: Option<String>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            validity: 10 * 60,
            cap: 200,
            streamer: String::new(),
            ark_label: None,
        }
    }
}

/// Exchange rates, from the rate oracle outside tests.
pub trait Rates {
    /// Current quotes for those of `currencies` that can be priced, fetched
    /// together if they need fetching.
    fn quotes(
        &self,
        currencies: &[Currency],
        now: Timestamp,
    ) -> impl Future<Output = HashMap<Currency, Quote>> + Send;
    /// Every currency a quote can be had for now, without fetching.
    fn currencies(&self, now: Timestamp) -> impl Future<Output = Vec<Currency>> + Send;
    /// The sources' failures since the last call, oldest first, for the
    /// log.
    fn take_failures(&self) -> impl Future<Output = Vec<cheerflow_rates::Failure>> + Send {
        async { Vec::new() }
    }
    /// The quote for `currency` from rates already fetched, if one isn't
    /// stale, without fetching.
    fn cached(
        &self,
        currency: Currency,
        now: Timestamp,
    ) -> impl Future<Output = Option<Quote>> + Send {
        let _ = (currency, now);
        async { None }
    }
}

/// The oracle fetches on demand: for requests, new payments, and the
/// balance in the streamer's currency (at most once a rate goes stale, and
/// only for a balance that isn't 0).
impl<F> Rates for cheerflow_rates::Oracle<F>
where
    F: cheerflow_rates::Fetch + Sync,
{
    async fn quotes(&self, currencies: &[Currency], now: Timestamp) -> HashMap<Currency, Quote> {
        cheerflow_rates::Oracle::quotes(self, currencies, now.as_secs())
            .await
            .into_iter()
            .collect()
    }

    async fn currencies(&self, now: Timestamp) -> Vec<Currency> {
        cheerflow_rates::Oracle::currencies(self, now.as_secs())
            .await
            .into_iter()
            .collect()
    }

    async fn take_failures(&self) -> Vec<cheerflow_rates::Failure> {
        cheerflow_rates::Oracle::take_failures(self).await
    }

    async fn cached(&self, currency: Currency, now: Timestamp) -> Option<Quote> {
        cheerflow_rates::Oracle::cached(self, currency, now.as_secs()).await
    }
}

/// Where Lightning invoices come from: Bark, outside tests.
pub trait InvoiceSource {
    /// A hold invoice for exactly `sats`, with `memo` as its description,
    /// payable for `expiry` (the request's validity).
    fn bolt11_invoice(
        &self,
        sats: Sats,
        memo: String,
        expiry: std::time::Duration,
    ) -> impl Future<Output = anyhow::Result<Bolt11>> + Send;
}

impl InvoiceSource for bark::Wallet {
    async fn bolt11_invoice(
        &self,
        sats: Sats,
        memo: String,
        expiry: std::time::Duration,
    ) -> anyhow::Result<Bolt11> {
        let build = |expiry: Option<std::time::Duration>| {
            self.bolt11_invoice_builder()
                .amount(bitcoin::Amount::from(sats))
                .description(Some(memo.clone()))
                .expiry(expiry)
                .build()
        };
        // Without its own expiry, the invoice says it's payable for the
        // server's (Second's: 48 hours) long after the request expired and
        // its receive was cancelled, so a late payment fails slowly.
        let invoice = match build(Some(expiry)).await {
            Ok(invoice) => invoice,
            // A server that predates custom expiries ignores it, and Bark
            // refuses the invoice: Lightning then still works, as before.
            Err(error) if format!("{error:#}").contains("custom invoice expiries") => {
                build(None).await?
            }
            Err(error) => return Err(error),
        };
        Bolt11::parse(&invoice.to_string()).context("Bark's invoice doesn't parse")
    }
}

/// What became of a wrap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing is sent.
    Dropped(Dropped),
    /// An error reply to send, best effort.
    Refused(Box<Refused>),
    /// Recorded with its invoice, which waits in the outbox.
    Invoiced(EventId),
}

/// An error reply, where it goes and why: `busy` doesn't say why, so only
/// the log does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub reply: Reply,
    pub target: ReplyTarget,
    pub relays: Vec<RelayUrl>,
    pub reason: String,
}

impl Refused {
    /// Sends the error reply, sealed with the service key, to each relay in
    /// the background, and returns at once. It's sent once: the relays'
    /// answers are only logged.
    pub fn send(&self, relays: &Relays, keys: &Keys, now: Timestamp) -> anyhow::Result<()> {
        let rumor = self.reply.to_rumor();
        let wrap = outbox::wrap_rumor(keys, rumor, self.target.reply_key, now, None)?;
        relays.send(&wrap, &self.relays);
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dropped {
    /// The wrap didn't open (step 2).
    Unopened(Error),
    Paused,
    /// Not a request for this service key with a valid `reply` tag (step 4).
    NotForUs,
    /// `created_at` too far from the local clock (step 5).
    Untimely,
    /// Seen before, or created no later than the replay floor (step 6).
    Replayed,
}

/// The service's side of the protocol, short of Bark and the relays.
pub struct Pipeline {
    keys: Keys,
    settings: Settings,
    endpoints: HashMap<Coordinate, Endpoint>,
    paused: bool,
    seen: Seen,
}

impl Pipeline {
    /// A pipeline for the service key `keys`, paused, with no endpoints.
    /// Requests created at or before `started` are dropped as replays: ids
    /// seen before a restart aren't remembered.
    pub fn new(keys: Keys, settings: Settings, started: Timestamp) -> Pipeline {
        Pipeline {
            keys,
            settings,
            endpoints: HashMap::new(),
            paused: true,
            seen: Seen::new(started),
        }
    }

    /// Adds a signed endpoint, or replaces an older version of it. Fails if
    /// it doesn't verify or doesn't name this service key; an older version
    /// than the one held is ignored.
    pub fn add_endpoint(&mut self, event: &Event) -> anyhow::Result<()> {
        let endpoint = Endpoint::from_event(event)?;
        if endpoint.service != self.keys.public_key() {
            anyhow::bail!("the endpoint names another service key");
        }
        let held = self.endpoints.get(&endpoint.coordinate());
        if held.is_none_or(|held| held.created_at < endpoint.created_at) {
            self.endpoints.insert(endpoint.coordinate(), endpoint);
        }
        Ok(())
    }

    /// Every endpoint's relays: where the service listens and publishes.
    pub fn relays(&self) -> Vec<RelayUrl> {
        let mut relays: Vec<RelayUrl> = Vec::new();
        for relay in self
            .endpoints
            .values()
            .flat_map(|endpoint| &endpoint.relays)
        {
            if !relays.contains(relay) {
                relays.push(relay.clone());
            }
        }
        relays
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    /// The streamer's name for invoice memos, from now on.
    pub fn set_streamer(&mut self, name: String) {
        self.settings.streamer = name;
    }

    /// The most unpaid, unexpired invoices at once.
    pub fn cap(&self) -> u32 {
        self.settings.cap
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Runs a wrap through steps 1 to 13. A reply to send is in the
    /// outcome, or in the outbox for an invoice. Fails only if the ledger
    /// does.
    pub async fn handle(
        &mut self,
        wrap: &Event,
        now: Timestamp,
        ledger: &mut Ledger,
        rates: &impl Rates,
        invoices: &impl InvoiceSource,
    ) -> anyhow::Result<Outcome> {
        // 1. Proof of work, from the wrap's id, before decrypting.
        let work = work(wrap);

        // 2. Unwrap.
        let opened = match wrap::open(&self.keys, wrap) {
            Ok(opened) => opened,
            Err(error) => return Ok(Outcome::Dropped(Dropped::Unopened(error))),
        };

        // 3. Paused.
        if self.paused {
            return Ok(Outcome::Dropped(Dropped::Paused));
        }

        // 4. For this service key, with somewhere to reply.
        let target = match ReplyTarget::from_rumor(&opened.rumor) {
            Ok(target) if target.service == self.keys.public_key() => target,
            _ => return Ok(Outcome::Dropped(Dropped::NotForUs)),
        };

        // 5. Freshness.
        let created_at = opened.rumor.created_at;
        if created_at.as_secs().abs_diff(now.as_secs()) > MAX_CLOCK_DIFFERENCE {
            return Ok(Outcome::Dropped(Dropped::Untimely));
        }

        // 6. Replay: never two answers to one request id.
        if !self.seen.insert(target.request, created_at, now)
            || ledger.is_answered(&target.request)?
        {
            return Ok(Outcome::Dropped(Dropped::Replayed));
        }

        let refuse = Refusal {
            target,
            now,
            relays: self.relays(),
        };

        // 7. The endpoint, read before the rest of the request.
        let endpoint = Request::endpoint_of(&opened.rumor)
            .ok()
            .and_then(|coordinate| self.endpoints.get(&coordinate));
        let Some(endpoint) = endpoint else {
            return Ok(refuse.with(ErrorCode::Invalid, "no such endpoint"));
        };
        let refuse = Refusal {
            relays: endpoint.relays.clone(),
            ..refuse
        };
        if endpoint.is_expired(now) {
            return Ok(refuse.with(ErrorCode::Invalid, "the endpoint has expired"));
        }

        // 8. Format. The name and message are kept as sent: what to show is
        // each consumer's choice.
        let received = match Request::from_rumor(&opened.rumor) {
            Ok(received) => received,
            Err(Error::AmountOutOfRange(_)) => {
                let reason = "the amount is out of range";
                return Ok(refuse.with(ErrorCode::AmountOutOfRange, reason));
            }
            Err(error) => return Ok(refuse.with(ErrorCode::Invalid, &error.to_string())),
        };
        let request = &received.request;
        if let Err(error) = request.check_endpoint(endpoint) {
            return Ok(refuse.with(ErrorCode::Invalid, &error.to_string()));
        }

        // 9. Admission: the cap and the proof-of-work tiers.
        let unpaid = ledger.unpaid_invoices(now)?;
        let admission = match required_work(unpaid, self.settings.cap) {
            None => {
                let reason = format!("{unpaid} unpaid invoices, at the cap");
                return Ok(refuse.with(ErrorCode::Busy, &reason));
            }
            Some(required) if work < required => {
                let reason = format!("{unpaid} unpaid invoices need {required} bits, not {work}");
                return Ok(refuse.with(ErrorCode::PowRequired(Some(required)), &reason));
            }
            Some(required) => Admission {
                unpaid,
                work,
                required,
            },
        };

        // 10. Price.
        let quotes = Quotes::fetch(rates, request, endpoint, now).await;
        let sats = match &request.amount {
            Amount::Btc(sats) => *sats,
            Amount::Fiat(fiat) => {
                let Some(quote) = quotes.get(fiat.currency()) else {
                    let mut accepted = vec![Denomination::Btc];
                    accepted.extend(
                        rates
                            .currencies(now)
                            .await
                            .into_iter()
                            .map(Denomination::Fiat),
                    );
                    return Ok(refuse.with(
                        ErrorCode::UnsupportedCurrency(accepted),
                        "no rate for the currency",
                    ));
                };
                match sats_from_fiat(fiat, quote.rate) {
                    Some(sats) if sats != Sats::ZERO => sats,
                    _ => {
                        return Ok(refuse.with(ErrorCode::AmountOutOfRange, "not a whole sat"));
                    }
                }
            }
        };

        // 11. Limits: drop the methods whose limits fail.
        let methods: Vec<Method> = endpoint
            .methods
            .iter()
            .copied()
            .filter(|&method| {
                endpoint.passes_limits(method, &request.amount, sats, |currency| {
                    quotes.get(currency).map(|quote| quote.rate)
                }) == Some(true)
            })
            .collect();
        if methods.is_empty() {
            return Ok(refuse.with(ErrorCode::AmountOutOfRange, "outside every method's limits"));
        }

        // 12. Destinations: Ark first, so a `busy` reply doesn't take a
        // Lightning key index.
        let mut shortages = Vec::new();
        let ark = if methods.contains(&Method::Ark) {
            match ledger.free_address()? {
                Some(address) => vec![ArkDestination {
                    address: address.address,
                    label: self.settings.ark_label.clone(),
                }],
                None => {
                    shortages.push("no free Ark address".to_owned());
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let bolt11 = if methods.contains(&Method::Lightning) {
            let memo = format!(
                "Cheer for {} #{}",
                self.settings.streamer,
                code(&target.request)
            );
            let expiry = std::time::Duration::from_secs(self.settings.validity);
            match invoices.bolt11_invoice(sats, memo, expiry).await {
                Ok(bolt11) => Some(bolt11),
                Err(error) => {
                    shortages.push(format!("no Lightning invoice: {error:#}"));
                    None
                }
            }
        } else {
            None
        };
        if ark.is_empty() && bolt11.is_none() {
            return Ok(refuse.with(ErrorCode::Busy, &shortages.join("; ")));
        }

        // 13. Record, before replying.
        let invoice = Invoice {
            amount: sats,
            bolt11,
            ark,
            quotes: quotes.for_invoice(request, endpoint),
            expiration: Timestamp::from_secs(now.as_secs() + self.settings.validity),
        };
        let reply = Reply::invoice(&target, now, invoice);
        // Crediting checks payments against `min` with the same quotes.
        let min_sats: Vec<(Method, Sats)> = methods
            .iter()
            .map(|&method| {
                let min = credit::min_sats(endpoint, method, |currency| {
                    quotes.get(currency).map(|quote| quote.rate)
                });
                (method, min)
            })
            .collect();
        ledger.record_request(&NewRequest {
            received: &received,
            rumor: &opened.rumor.as_json(),
            received_at: now,
            reply: &reply,
            relays: &endpoint.relays,
            min_sats: &min_sats,
            vtxo_limits: endpoint.vtxo_limits(),
            admission,
        })?;
        Ok(Outcome::Invoiced(received.id))
    }
}

/// What an error reply needs, short of the error.
struct Refusal {
    target: ReplyTarget,
    now: Timestamp,
    relays: Vec<RelayUrl>,
}

impl Refusal {
    fn with(self, code: ErrorCode, reason: &str) -> Outcome {
        let error = ErrorReply {
            code,
            retry_after: None,
            message: String::new(),
        };
        Outcome::Refused(Box::new(Refused {
            reply: Reply::error(&self.target, self.now, error),
            target: self.target,
            relays: self.relays,
            reason: reason.to_owned(),
        }))
    }
}

/// The quotes a request is priced and checked with, each fetched once so
/// every comparison uses the same rate.
struct Quotes(HashMap<Currency, Quote>);

impl Quotes {
    /// Quotes for the request's currency, the endpoint's and every fiat
    /// limit's.
    async fn fetch(
        rates: &impl Rates,
        request: &Request,
        endpoint: &Endpoint,
        now: Timestamp,
    ) -> Quotes {
        let mut currencies = HashSet::new();
        let mut add = |amount: &Amount| {
            if let Amount::Fiat(fiat) = amount {
                currencies.insert(fiat.currency());
            }
        };
        add(&request.amount);
        for limit in &endpoint.limits {
            add(&limit.amount);
        }
        if let Some(Denomination::Fiat(currency)) = endpoint.currency {
            currencies.insert(currency);
        }
        let currencies: Vec<Currency> = currencies.into_iter().collect();
        Quotes(rates.quotes(&currencies, now).await)
    }

    fn get(&self, currency: Currency) -> Option<&Quote> {
        self.0.get(&currency)
    }

    /// The request's currency's quote, which priced it, and the endpoint's,
    /// for display.
    fn for_invoice(&self, request: &Request, endpoint: &Endpoint) -> Vec<Quote> {
        let mut quotes: Vec<Quote> = Vec::new();
        let requested = match request.amount.denomination() {
            Denomination::Fiat(currency) => Some(currency),
            Denomination::Btc => None,
        };
        let display = match endpoint.currency {
            Some(Denomination::Fiat(currency)) => Some(currency),
            _ => None,
        };
        for currency in [requested, display].into_iter().flatten() {
            if let Some(quote) = self.get(currency)
                && !quotes.contains(quote)
            {
                quotes.push(quote.clone());
            }
        }
        quotes
    }
}

/// Request ids recently seen, and a floor: a request created at or before
/// the floor is treated as seen. Ids leave once the freshness window would
/// refuse them anyway; if more than [`MAX_SEEN`] remain, the oldest leave and
/// the floor rises to them, so memory stays bounded without letting a replay
/// through.
struct Seen {
    floor: Timestamp,
    ids: HashSet<EventId>,
    by_created_at: BTreeSet<(Timestamp, EventId)>,
}

impl Seen {
    fn new(floor: Timestamp) -> Seen {
        Seen {
            floor,
            ids: HashSet::new(),
            by_created_at: BTreeSet::new(),
        }
    }

    /// Remembers a request created at `created_at`, returning whether it is
    /// new.
    fn insert(&mut self, id: EventId, created_at: Timestamp, now: Timestamp) -> bool {
        while let Some(&(at, old)) = self.by_created_at.first() {
            if at.as_secs() + MAX_CLOCK_DIFFERENCE >= now.as_secs() {
                break;
            }
            self.ids.remove(&old);
            self.by_created_at.pop_first();
        }
        if created_at <= self.floor || !self.ids.insert(id) {
            return false;
        }
        self.by_created_at.insert((created_at, id));
        if self.ids.len() > MAX_SEEN
            && let Some((at, old)) = self.by_created_at.pop_first()
        {
            self.ids.remove(&old);
            self.floor = self.floor.max(at);
        }
        true
    }
}

/// The wrap's NIP-13 proof of work: the leading zero bits of its id, up to
/// the target its `nonce` tag commits to. No `nonce` tag, no work.
fn work(wrap: &Event) -> u8 {
    let committed = wrap
        .tags
        .iter()
        .find(|tag| tag.kind() == "nonce")
        .and_then(|tag| tag.as_slice().get(2)?.parse::<u8>().ok());
    committed.map_or(0, |target| {
        nip13::get_leading_zero_bits(wrap.id.as_bytes()).min(target)
    })
}

/// The work required with `unpaid` invoices out of `cap` (§3.13): none under
/// half, 20 bits up to 80%, 24 bits over that, and `None` (busy) at the cap.
pub fn required_work(unpaid: u32, cap: u32) -> Option<u8> {
    let (unpaid, cap) = (u64::from(unpaid), u64::from(cap));
    if unpaid >= cap {
        None
    } else if 2 * unpaid < cap {
        Some(0)
    } else if 5 * unpaid <= 4 * cap {
        Some(20)
    } else {
        Some(24)
    }
}

/// The memo's code: the request id's first 25 bits in Crockford base32, so
/// the viewer can match the invoice to the request.
fn code(request: &EventId) -> String {
    const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let bytes = request.as_bytes();
    let bits = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    (0..5)
        .map(|i| char::from(ALPHABET[(bits >> (27 - 5 * i)) as usize & 31]))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::str::FromStr;
    use std::sync::Mutex;
    use std::time::Duration;

    use bitcoin::Network;
    use bitcoin::bip32::Fingerprint;
    use bitcoin::hashes::{Hash, sha256};
    use bitcoin::secp256k1::{Secp256k1, SecretKey};
    use cheerflow_proto::amount::{FiatAmount, Limit, LimitKind, Rate};
    use cheerflow_proto::reply::ReplyBody;
    use cheerflow_proto::wrap::Randomness;
    use lightning_invoice::{Currency as LnNetwork, InvoiceBuilder, PaymentSecret};
    use nostr::event::{SignEvent, Tag};

    use super::*;
    use crate::ledger::Identity;

    const NOW: Timestamp = Timestamp::from_secs(1_761_068_702);

    fn keys(n: u8) -> Keys {
        Keys::parse(&format!("{n:064x}")).unwrap()
    }

    fn usd() -> Currency {
        Currency::from_code("USD").unwrap()
    }

    struct FixedRates;

    impl Rates for FixedRates {
        async fn quotes(&self, currencies: &[Currency], _: Timestamp) -> HashMap<Currency, Quote> {
            currencies
                .iter()
                .filter(|&&currency| currency == usd())
                .map(|&currency| {
                    let quote = Quote {
                        rate: Rate::parse("100000.00").unwrap(),
                        currency,
                        timestamp: NOW,
                        sources: "fixed".to_owned(),
                    };
                    (currency, quote)
                })
                .collect()
        }

        async fn currencies(&self, _: Timestamp) -> Vec<Currency> {
            vec![usd()]
        }
    }

    /// Hands out invoices, or fails, and counts the calls.
    struct FakeInvoices {
        fail: bool,
        calls: Mutex<Vec<(u64, String, u64)>>,
    }

    impl FakeInvoices {
        fn new() -> FakeInvoices {
            FakeInvoices {
                fail: false,
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl InvoiceSource for FakeInvoices {
        fn bolt11_invoice(
            &self,
            sats: Sats,
            memo: String,
            expiry: Duration,
        ) -> impl Future<Output = anyhow::Result<Bolt11>> + Send {
            let mut calls = self.calls.lock().unwrap();
            calls.push((sats.get(), memo.clone(), expiry.as_secs()));
            let seed = calls.len() as u8;
            let fail = self.fail;
            async move {
                if fail {
                    anyhow::bail!("no route");
                }
                Ok(bolt11(sats.get(), seed, &memo))
            }
        }
    }

    fn bolt11(sats: u64, seed: u8, memo: &str) -> Bolt11 {
        let secp = Secp256k1::new();
        let node_key = SecretKey::from_slice(&[0x11; 32]).unwrap();
        let text = InvoiceBuilder::new(LnNetwork::Regtest)
            .description(memo.to_owned())
            .payment_hash(sha256::Hash::hash(&[seed; 32]))
            .payment_secret(PaymentSecret([seed ^ 0xff; 32]))
            .duration_since_epoch(Duration::from_secs(NOW.as_secs()))
            .min_final_cltv_expiry_delta(144)
            .amount_milli_satoshis(sats * 1000)
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &node_key))
            .unwrap()
            .to_string();
        Bolt11::parse(&text).unwrap()
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir()
                .join(format!("cheerflow-pipeline-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The service, identity and payer keys, a ledger with two pool
    /// addresses, and a pipeline accepting on one endpoint.
    struct Fixture {
        _dir: TempDir,
        service: Keys,
        identity: Keys,
        ledger: Ledger,
        pipeline: Pipeline,
    }

    impl Fixture {
        fn new(name: &str) -> Fixture {
            let dir = TempDir::new(name);
            let service = keys(1);
            let identity = keys(2);
            let ledger = Ledger::open(
                &dir.0.join("cheerflow.sqlite3"),
                &Identity {
                    network: Network::Regtest,
                    bark_fingerprint: Fingerprint::from_str("0a1b2c3d").unwrap(),
                    service_pubkey: service.public_key(),
                },
            )
            .unwrap();
            ledger.add_to_pool(3, "tark1three", NOW).unwrap();
            ledger.add_to_pool(5, "tark1five", NOW).unwrap();
            let settings = Settings {
                streamer: "Ada".to_owned(),
                cap: 4,
                ..Settings::default()
            };
            let started = Timestamp::from_secs(NOW.as_secs() - 600);
            let mut pipeline = Pipeline::new(service.clone(), settings, started);
            pipeline
                .add_endpoint(&endpoint(&identity, &service, NOW))
                .unwrap();
            pipeline.set_paused(false);
            Fixture {
                _dir: dir,
                service,
                identity,
                ledger,
                pipeline,
            }
        }

        fn request(&self, amount: Amount) -> Request {
            Request {
                payer: keys(3).public_key(),
                created_at: NOW,
                service: self.service.public_key(),
                endpoint: Coordinate::new(
                    cheerflow_proto::kind::ENDPOINT,
                    self.identity.public_key(),
                )
                .identifier(""),
                reply_key: keys(4).public_key(),
                amount,
                name: Some("viewer".to_owned()),
                live_event: None,
                message: "hello".to_owned(),
            }
        }

        async fn handle(&mut self, wrap: &Event, invoices: &FakeInvoices) -> Outcome {
            self.pipeline
                .handle(wrap, NOW, &mut self.ledger, &FixedRates, invoices)
                .await
                .unwrap()
        }
    }

    /// A USD endpoint taking both methods, from $1 to $100.
    fn endpoint(identity: &Keys, service: &Keys, created_at: Timestamp) -> Event {
        let limit = |kind, value| Limit {
            kind,
            amount: Amount::Fiat(FiatAmount::parse(value, usd()).unwrap()),
            method: None,
        };
        let endpoint = Endpoint {
            identity: identity.public_key(),
            created_at,
            identifier: String::new(),
            service: service.public_key(),
            relays: vec![RelayUrl::parse("wss://relay.example").unwrap()],
            methods: vec![Method::Lightning, Method::Ark],
            limits: vec![
                limit(LimitKind::Min, "1.00"),
                limit(LimitKind::Max, "100.00"),
            ],
            min_vtxo: Some(credit::VTXO_LIMITS.min),
            max_vtxos: credit::VTXO_LIMITS.max,
            currency: Some(Denomination::Fiat(usd())),
            max_len_message: Some(255),
            max_len_name: Some(25),
            pow: None,
            expiration: None,
            description: String::new(),
        };
        identity.sign_event(endpoint.to_unsigned()).unwrap()
    }

    fn btc(sats: u64) -> Amount {
        Amount::Btc(Sats::new(sats).unwrap())
    }

    fn dollars(value: &str) -> Amount {
        Amount::Fiat(FiatAmount::parse(value, usd()).unwrap())
    }

    /// Wraps a request rumor from the payer to the service.
    fn wrap_rumor(rumor: nostr::event::UnsignedEvent, service: &Keys) -> Event {
        wrap::seal_and_wrap(
            &keys(3),
            rumor,
            service.public_key(),
            NOW,
            &Randomness::generate(),
        )
        .unwrap()
        .sign(&wrap::random_bytes())
    }

    fn wrap_request(request: &Request, service: &Keys) -> Event {
        wrap_rumor(request.to_rumor(), service)
    }

    fn refusal(outcome: &Outcome) -> &ErrorCode {
        match outcome {
            Outcome::Refused(refused) => match &refused.reply.body {
                ReplyBody::Error(error) => &error.code,
                ReplyBody::Invoice(_) => panic!("an invoice"),
            },
            other => panic!("not refused: {other:?}"),
        }
    }

    #[tokio::test]
    async fn invoices_a_fiat_request_with_both_methods() {
        let mut fixture = Fixture::new("fiat");
        let invoices = FakeInvoices::new();
        let request = fixture.request(dollars("5.00"));
        let wrap = wrap_request(&request, &fixture.service);

        let outcome = fixture.handle(&wrap, &invoices).await;
        let id = request.to_rumor().compute_id();
        assert_eq!(outcome, Outcome::Invoiced(id));
        assert!(fixture.ledger.is_answered(&id).unwrap());
        // $5 at $100,000 is 5,000 sats.
        let calls = invoices.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        // Payable for as long as the request, not the server's default.
        assert_eq!(
            calls[0],
            (5_000, format!("Cheer for Ada #{}", code(&id)), 600)
        );
        // The lowest free address went to the request.
        assert_eq!(fixture.ledger.free_address().unwrap().unwrap().key_index, 5);
        assert_eq!(fixture.ledger.unpaid_invoices(NOW).unwrap(), 1);

        let pending = fixture.ledger.pending_replies(NOW, 0, 3600).unwrap();
        assert_eq!(pending.len(), 1);
        let rumor =
            nostr::event::UnsignedEvent::from_json(pending[0].rumor.as_ref().unwrap()).unwrap();
        let reply = Reply::from_rumor(&rumor).unwrap();
        let ReplyBody::Invoice(invoice) = reply.body else {
            panic!("not an invoice");
        };
        assert_eq!(invoice.amount.get(), 5_000);
        assert_eq!(invoice.ark[0].address, "tark1three");
        assert_eq!(invoice.quotes.len(), 1);
        assert_eq!(invoice.expiration.as_secs(), NOW.as_secs() + 600);
        assert!(
            invoice
                .problems(NOW, &request.amount, Network::Regtest)
                .is_empty()
        );
    }

    #[tokio::test]
    async fn answers_a_request_once() {
        let mut fixture = Fixture::new("replay");
        let invoices = FakeInvoices::new();
        let request = fixture.request(btc(5_000));
        let wrap = wrap_request(&request, &fixture.service);
        assert!(matches!(
            fixture.handle(&wrap, &invoices).await,
            Outcome::Invoiced(_)
        ));

        // The same wrap, and the same request in a new wrap.
        assert_eq!(
            fixture.handle(&wrap, &invoices).await,
            Outcome::Dropped(Dropped::Replayed)
        );
        let rewrapped = wrap_request(&request, &fixture.service);
        assert_eq!(
            fixture.handle(&rewrapped, &invoices).await,
            Outcome::Dropped(Dropped::Replayed)
        );

        // After a restart, the ledger remembers, even below the floor.
        fixture.pipeline.seen = Seen::new(Timestamp::from_secs(NOW.as_secs() - 600));
        assert_eq!(
            fixture.handle(&rewrapped, &invoices).await,
            Outcome::Dropped(Dropped::Replayed)
        );
        assert_eq!(invoices.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn drops_silently() {
        let mut fixture = Fixture::new("drops");
        let invoices = FakeInvoices::new();
        let request = fixture.request(btc(5_000));

        // Not for this key.
        let other = keys(9);
        assert!(matches!(
            fixture
                .handle(&wrap_request(&request, &other), &invoices)
                .await,
            Outcome::Dropped(Dropped::Unopened(_))
        ));

        // Addressed to us, but the request names another service key.
        let elsewhere = Request {
            service: other.public_key(),
            ..request.clone()
        };
        assert_eq!(
            fixture
                .handle(&wrap_request(&elsewhere, &fixture.service), &invoices)
                .await,
            Outcome::Dropped(Dropped::NotForUs)
        );

        // Too old.
        let stale = Request {
            created_at: Timestamp::from_secs(NOW.as_secs() - 301),
            ..request.clone()
        };
        assert_eq!(
            fixture
                .handle(&wrap_request(&stale, &fixture.service), &invoices)
                .await,
            Outcome::Dropped(Dropped::Untimely)
        );

        // Paused.
        fixture.pipeline.set_paused(true);
        let paused = fixture
            .handle(&wrap_request(&request, &fixture.service), &invoices)
            .await;
        assert_eq!(paused, Outcome::Dropped(Dropped::Paused));
        assert!(invoices.calls.lock().unwrap().is_empty());

        let mut tally = crate::instrument::Tally::default();
        tally.count(&paused, NOW);
        tally.count(&paused, NOW);
        tally.count(&Outcome::Dropped(Dropped::Replayed), NOW);
        assert_eq!(
            tally.take().unwrap()["counts"],
            serde_json::json!({ "dropped:paused": 2, "dropped:replayed": 1 })
        );
    }

    #[tokio::test]
    async fn refuses_invalid_requests() {
        let mut fixture = Fixture::new("invalid");
        let invoices = FakeInvoices::new();

        let unknown = Request {
            endpoint: Coordinate::new(cheerflow_proto::kind::ENDPOINT, keys(7).public_key())
                .identifier(""),
            ..fixture.request(btc(5_000))
        };
        let long = Request {
            name: Some("x".repeat(26)),
            ..fixture.request(btc(5_001))
        };
        // The endpoint is checked before the amount.
        let unknown_and_zero = Request {
            amount: btc(0),
            ..unknown.clone()
        };
        for request in [unknown, long, unknown_and_zero] {
            let outcome = fixture
                .handle(&wrap_request(&request, &fixture.service), &invoices)
                .await;
            assert_eq!(refusal(&outcome), &ErrorCode::Invalid, "{request:?}");
        }

        let zero = fixture.request(btc(0));
        let outcome = fixture
            .handle(&wrap_request(&zero, &fixture.service), &invoices)
            .await;
        assert_eq!(refusal(&outcome), &ErrorCode::AmountOutOfRange);

        // A malformed amount, which only the reply target survives.
        let mut rumor = fixture.request(btc(5_000)).to_rumor();
        rumor.tags = rumor
            .tags
            .into_iter()
            .map(|tag| {
                if tag.kind() == "amount" {
                    Tag::parse(["amount", "05.00", "USD"]).unwrap()
                } else {
                    tag
                }
            })
            .collect();
        rumor.id = None;
        rumor.ensure_id();
        let outcome = fixture
            .handle(&wrap_rumor(rumor, &fixture.service), &invoices)
            .await;
        assert_eq!(refusal(&outcome), &ErrorCode::Invalid);
        assert!(invoices.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn refuses_by_price_and_limits() {
        let mut fixture = Fixture::new("limits");
        let invoices = FakeInvoices::new();

        let euros =
            Amount::Fiat(FiatAmount::parse("5.00", Currency::from_code("EUR").unwrap()).unwrap());
        let outcome = fixture
            .handle(
                &wrap_request(&fixture.request(euros), &fixture.service),
                &invoices,
            )
            .await;
        assert_eq!(
            refusal(&outcome),
            &ErrorCode::UnsupportedCurrency(vec![Denomination::Btc, Denomination::Fiat(usd())])
        );

        // Under $1, and over $100 in sats at the quoted rate.
        for amount in [dollars("0.99"), btc(100_001)] {
            let outcome = fixture
                .handle(
                    &wrap_request(&fixture.request(amount), &fixture.service),
                    &invoices,
                )
                .await;
            assert_eq!(refusal(&outcome), &ErrorCode::AmountOutOfRange);
        }
        assert!(invoices.calls.lock().unwrap().is_empty());
    }

    /// Every rate source down.
    struct Unreachable;

    impl cheerflow_rates::Fetch for Unreachable {
        async fn get(&self, _: &str) -> Result<String, cheerflow_rates::FetchError> {
            Err(cheerflow_rates::FetchError("timed out".to_owned()))
        }
    }

    #[tokio::test]
    async fn without_any_rate_a_fiat_request_may_only_switch_to_btc() {
        let mut fixture = Fixture::new("no-rates");
        let invoices = FakeInvoices::new();
        let oracle = cheerflow_rates::Oracle::new(
            Unreachable,
            cheerflow_rates::Source::native_defaults(),
            cheerflow_rates::Timing::default(),
        );
        let wrap = wrap_request(&fixture.request(dollars("5.00")), &fixture.service);
        let outcome = fixture
            .pipeline
            .handle(&wrap, NOW, &mut fixture.ledger, &oracle, &invoices)
            .await
            .unwrap();
        assert_eq!(
            refusal(&outcome),
            &ErrorCode::UnsupportedCurrency(vec![Denomination::Btc])
        );
        assert_eq!(oracle.take_failures().await.len(), 5);
        assert!(invoices.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn requires_work_then_refuses_at_the_cap() {
        let mut fixture = Fixture::new("admission");
        for n in 0..10 {
            fixture
                .ledger
                .add_to_pool(10 + n, &format!("tark1x{n}"), NOW)
                .unwrap();
        }
        let invoices = FakeInvoices::new();
        let mut codes = Vec::new();
        let mut tally = crate::instrument::Tally::default();
        // The cap is 4: two answered freely, then work is needed.
        for sats in 5_000..5_004 {
            let wrap = wrap_request(&fixture.request(btc(sats)), &fixture.service);
            let outcome = fixture.handle(&wrap, &invoices).await;
            tally.count(&outcome, NOW);
            match outcome {
                Outcome::Invoiced(_) => codes.push(None),
                outcome => codes.push(Some(refusal(&outcome).clone())),
            }
        }
        // The log: the second was admitted with one unpaid, needing no
        // work; the refusals are counted, with the latest reason.
        let admission: String = fixture
            .ledger
            .conn
            .query_row(
                "SELECT detail FROM events WHERE kind = 'invoiced' ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let admission: serde_json::Value = serde_json::from_str(&admission).unwrap();
        assert_eq!(
            admission["admission"],
            serde_json::json!({ "unpaid": 1, "work": 0, "required": 0 })
        );
        let counted = tally.take().unwrap();
        assert_eq!(counted["since"], NOW.as_secs());
        assert_eq!(
            counted["counts"],
            serde_json::json!({ "invoiced": 2, "refused:pow_required": 2 })
        );
        assert_eq!(
            counted["reasons"]["refused:pow_required"],
            "2 unpaid invoices need 20 bits, not 0"
        );
        assert!(tally.take().is_none());
        assert_eq!(
            codes,
            [
                None,
                None,
                Some(ErrorCode::PowRequired(Some(20))),
                Some(ErrorCode::PowRequired(Some(20)))
            ]
        );
        assert_eq!(required_work(3, 4), Some(20));
        assert_eq!(required_work(4, 5), Some(20));
        assert_eq!(required_work(5, 6), Some(24));
        assert_eq!(required_work(4, 4), None);
    }

    #[tokio::test]
    async fn busy_without_destinations() {
        let mut fixture = Fixture::new("busy");
        fixture.pipeline.settings.cap = 200;
        let invoices = FakeInvoices {
            fail: true,
            ..FakeInvoices::new()
        };
        // Lightning fails, so Ark alone: two addresses, then busy.
        for sats in 5_000..5_002 {
            let wrap = wrap_request(&fixture.request(btc(sats)), &fixture.service);
            assert!(matches!(
                fixture.handle(&wrap, &invoices).await,
                Outcome::Invoiced(_)
            ));
        }
        let wrap = wrap_request(&fixture.request(btc(5_002)), &fixture.service);
        let outcome = fixture.handle(&wrap, &invoices).await;
        assert_eq!(refusal(&outcome), &ErrorCode::Busy);
    }

    #[tokio::test]
    async fn an_ark_only_request_takes_no_lightning_key() {
        let mut fixture = Fixture::new("ark-only");
        let mut endpoint =
            Endpoint::from_event(&endpoint(&fixture.identity, &fixture.service, NOW)).unwrap();
        endpoint.methods = vec![Method::Ark];
        endpoint.created_at = Timestamp::from_secs(NOW.as_secs() + 1);
        let event = fixture.identity.sign_event(endpoint.to_unsigned()).unwrap();
        fixture.pipeline.add_endpoint(&event).unwrap();
        fixture.ledger.add_to_pool(7, "tark1seven", NOW).unwrap();
        fixture.pipeline.settings.cap = 200;
        let invoices = FakeInvoices::new();
        for sats in 5_000..5_004 {
            let wrap = wrap_request(&fixture.request(btc(sats)), &fixture.service);
            let _ = fixture.handle(&wrap, &invoices).await;
        }
        assert_eq!(fixture.ledger.free_count().unwrap(), 0);
        assert!(invoices.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn leaves_out_ark_below_min_vtxo() {
        let mut fixture = Fixture::new("min-vtxo");
        let mut endpoint =
            Endpoint::from_event(&endpoint(&fixture.identity, &fixture.service, NOW)).unwrap();
        endpoint.min_vtxo = Sats::new(2_000);
        endpoint.created_at = Timestamp::from_secs(NOW.as_secs() + 1);
        let event = fixture.identity.sign_event(endpoint.to_unsigned()).unwrap();
        fixture.pipeline.add_endpoint(&event).unwrap();
        let invoices = FakeInvoices::new();

        let request = fixture.request(btc(1_999));
        let outcome = fixture
            .handle(&wrap_request(&request, &fixture.service), &invoices)
            .await;
        assert_eq!(outcome, Outcome::Invoiced(request.to_rumor().compute_id()));
        let pending = fixture.ledger.pending_replies(NOW, 0, 3600).unwrap();
        let rumor =
            nostr::event::UnsignedEvent::from_json(pending[0].rumor.as_ref().unwrap()).unwrap();
        let ReplyBody::Invoice(invoice) = Reply::from_rumor(&rumor).unwrap().body else {
            panic!("not an invoice");
        };
        assert!(invoice.ark.is_empty(), "Lightning only");
        assert!(invoice.bolt11.is_some());
        assert_eq!(fixture.ledger.free_count().unwrap(), 2, "no address taken");

        // Ark alone: nothing left to offer.
        endpoint.methods = vec![Method::Ark];
        endpoint.created_at = Timestamp::from_secs(NOW.as_secs() + 2);
        let event = fixture.identity.sign_event(endpoint.to_unsigned()).unwrap();
        fixture.pipeline.add_endpoint(&event).unwrap();
        let outcome = fixture
            .handle(
                &wrap_request(&fixture.request(btc(1_998)), &fixture.service),
                &invoices,
            )
            .await;
        assert_eq!(refusal(&outcome), &ErrorCode::AmountOutOfRange);
    }

    /// A wrap whose id has at least `bits` leading zero bits, its `nonce`
    /// tag committing to `target`.
    fn mined(bits: u8, target: u8) -> Event {
        (0u64..)
            .map(|nonce| {
                let tags =
                    vec![Tag::parse(["nonce", &nonce.to_string(), &target.to_string()]).unwrap()];
                let unsigned = nostr::event::UnsignedEvent::new(
                    keys(5).public_key(),
                    NOW,
                    cheerflow_proto::kind::WRAP,
                    tags,
                    "",
                );
                keys(5).sign_event(unsigned).unwrap()
            })
            .find(|wrap| nip13::get_leading_zero_bits(wrap.id.as_bytes()) >= bits)
            .unwrap()
    }

    #[test]
    fn work_counts_up_to_the_committed_target() {
        let rumor = nostr::event::UnsignedEvent::new(
            keys(3).public_key(),
            NOW,
            cheerflow_proto::kind::REQUEST,
            Vec::new(),
            "",
        );
        assert_eq!(work(&wrap_rumor(rumor, &keys(1))), 0);
        assert!(work(&mined(8, 8)) >= 8);
        assert_eq!(work(&mined(8, 4)), 4);
    }

    fn at(secs: u64) -> Timestamp {
        Timestamp::from_secs(NOW.as_secs() + secs)
    }

    fn id(n: u32) -> EventId {
        let mut bytes = [0; 32];
        bytes[..4].copy_from_slice(&n.to_be_bytes());
        EventId::from_slice(&bytes).unwrap()
    }

    #[test]
    fn remembers_ids_while_they_are_fresh() {
        let mut seen = Seen::new(at(0));
        // At or before the floor.
        assert!(!seen.insert(id(1), at(0), at(1)));
        assert!(seen.insert(id(1), at(1), at(1)));
        assert!(!seen.insert(id(1), at(1), at(1 + MAX_CLOCK_DIFFERENCE)));
        // Freshness refuses it from here, so it is forgotten.
        assert!(seen.insert(id(1), at(1), at(2 + MAX_CLOCK_DIFFERENCE)));
    }

    #[test]
    fn a_full_set_raises_the_floor() {
        let mut seen = Seen::new(at(0));
        let count = MAX_SEEN as u32 + 1;
        for n in 0..count {
            // Two requests a second, the newest first.
            assert!(seen.insert(id(n), at(u64::from(count - n) / 2 + 1), at(0)));
        }
        assert_eq!(seen.ids.len(), MAX_SEEN);
        // The oldest was forgotten, and the floor keeps it out.
        let oldest = count - 1;
        assert!(!seen.insert(id(oldest), at(1), at(0)));
        assert_eq!(seen.floor, at(1));
    }

    #[test]
    fn codes_are_five_crockford_characters() {
        let id = EventId::from_hex(&format!("{:0<64}", "ffffffff")).unwrap();
        assert_eq!(code(&id), "ZZZZZ");
        assert_eq!(code(&EventId::from_slice(&[0; 32]).unwrap()), "00000");
    }
}
