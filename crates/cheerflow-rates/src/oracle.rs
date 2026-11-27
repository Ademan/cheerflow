//! Quotes from several sources, cached, with failing sources skipped
//! (`cheerflow-wallet.md` §3.11).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use cheerflow_proto::currency::Currency;
use cheerflow_proto::reply::Quote;
use futures_util::future::join_all;
use futures_util::lock::Mutex;
use nostr::types::Timestamp;

use crate::aggregate::aggregate;
use crate::fetch::{Fetch, FetchError};
use crate::number::{Units, to_rate};
use crate::source::Source;

/// Times in seconds (`cheerflow-wallet.md` §3.16).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    /// A rate younger than this is used as it is, without fetching.
    pub fresh: u64,
    /// A source that failed isn't asked again for this long.
    pub backoff: u64,
    /// A rate older than this is never used. Between `fresh` and this, it is
    /// used only when its source failed or is backing off, marked
    /// `(cached)`.
    pub stale: u64,
}

impl Default for Timing {
    fn default() -> Timing {
        Timing {
            fresh: 60,
            backoff: 60,
            stale: 300,
        }
    }
}

/// A source's last failure, for logs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub source: &'static str,
    pub at: u64,
    pub error: String,
}

/// What one source last said about one currency.
#[derive(Clone, Copy, Debug)]
struct Entry {
    /// When the source was last asked about it and answered, whether or not
    /// it priced it.
    checked_at: u64,
    /// The last rate it gave, and when.
    rate: Option<(Units, u64)>,
}

#[derive(Debug, Default)]
struct State {
    /// By source index and currency.
    entries: HashMap<(usize, Currency), Entry>,
    /// By source index.
    backoff_until: HashMap<usize, u64>,
    failures: Vec<Failure>,
}

/// The rate oracle: one per app. Fetches on demand, so an idle app makes no
/// calls. Callers pass the time, in seconds since the epoch.
pub struct Oracle<F> {
    fetch: F,
    sources: Vec<Source>,
    timing: Timing,
    /// Held across a fetch, so concurrent quotes wait for one fetch (at most
    /// the fetch timeout) rather than each fetching.
    state: Mutex<State>,
}

impl<F: Fetch> Oracle<F> {
    pub fn new(fetch: F, sources: Vec<Source>, timing: Timing) -> Oracle<F> {
        Oracle {
            fetch,
            sources,
            timing,
            state: Mutex::new(State::default()),
        }
    }

    /// The quote for `currency`, or `None` if no source could price it.
    pub async fn quote(&self, currency: Currency, now: u64) -> Option<Quote> {
        self.quotes(&[currency], now).await.remove(&currency)
    }

    /// Quotes for every currency in `wanted` that some source could price,
    /// all from one round of fetching.
    pub async fn quotes(&self, wanted: &[Currency], now: u64) -> BTreeMap<Currency, Quote> {
        let mut state = self.state.lock().await;
        self.refresh(&mut state, wanted, now).await;
        wanted
            .iter()
            .filter_map(|&currency| Some((currency, self.combine(&state, currency, now)?)))
            .collect()
    }

    /// The quote for `currency` from rates already fetched, if any isn't
    /// stale, without fetching.
    pub async fn cached(&self, currency: Currency, now: u64) -> Option<Quote> {
        let state = self.state.lock().await;
        self.combine(&state, currency, now)
    }

    /// Every currency a quote could be had for now without fetching: those
    /// with a rate that isn't stale.
    pub async fn currencies(&self, now: u64) -> BTreeSet<Currency> {
        let state = self.state.lock().await;
        state
            .entries
            .iter()
            .filter(|(_, entry)| self.usable(entry, now).is_some())
            .map(|((_, currency), _)| *currency)
            .collect()
    }

    /// Failures since the last call, oldest first.
    pub async fn take_failures(&self) -> Vec<Failure> {
        std::mem::take(&mut self.state.lock().await.failures)
    }

    /// Asks each source that isn't backing off about the currencies it may
    /// cover and hasn't answered for recently, all at once.
    async fn refresh(&self, state: &mut State, wanted: &[Currency], now: u64) {
        let mut asks = Vec::new();
        for (index, source) in self.sources.iter().enumerate() {
            if state
                .backoff_until
                .get(&index)
                .is_some_and(|&until| now < until)
            {
                continue;
            }
            let due: Vec<Currency> = wanted
                .iter()
                .copied()
                .filter(|&currency| source.may_cover(currency))
                .filter(|&currency| {
                    state.entries.get(&(index, currency)).is_none_or(|entry| {
                        now.saturating_sub(entry.checked_at) >= self.timing.fresh
                    })
                })
                .collect();
            if !due.is_empty() {
                asks.push((index, due));
            }
        }
        let fetches = asks.iter().map(|(index, due)| {
            let source = &self.sources[*index];
            let requests = source.requests(due);
            async move {
                let mut rates = BTreeMap::new();
                for result in join_all(requests.iter().map(|request| async move {
                    let body = self.fetch.get(&request.url).await?;
                    source
                        .parse(request, &body)
                        .ok_or_else(|| FetchError("unexpected answer".into()))
                }))
                .await
                {
                    rates.extend(result?);
                }
                Ok::<_, FetchError>(rates)
            }
        });
        let results = join_all(fetches).await;
        for ((index, due), result) in asks.into_iter().zip(results) {
            match result {
                Ok(rates) => {
                    // Asked about and answered, priced or not.
                    for currency in due {
                        let entry = state.entries.entry((index, currency)).or_insert(Entry {
                            checked_at: now,
                            rate: None,
                        });
                        entry.checked_at = now;
                    }
                    // Everything the answer priced, asked about or not.
                    for (currency, units) in rates {
                        state.entries.insert(
                            (index, currency),
                            Entry {
                                checked_at: now,
                                rate: Some((units, now)),
                            },
                        );
                    }
                }
                Err(error) => {
                    state.backoff_until.insert(index, now + self.timing.backoff);
                    state.failures.push(Failure {
                        source: self.sources[index].name(),
                        at: now,
                        error: error.0,
                    });
                }
            }
        }
    }

    /// The rate of an entry if it isn't stale, and whether it's past fresh.
    fn usable(&self, entry: &Entry, now: u64) -> Option<(Units, u64, bool)> {
        let (units, at) = entry.rate?;
        let age = now.saturating_sub(at);
        (age < self.timing.stale).then_some((units, at, age >= self.timing.fresh))
    }

    fn combine(&self, state: &State, currency: Currency, now: u64) -> Option<Quote> {
        let rates: Vec<(usize, Units, u64, bool)> = (0..self.sources.len())
            .filter_map(|index| {
                let entry = state.entries.get(&(index, currency))?;
                let (units, at, cached) = self.usable(entry, now)?;
                Some((index, units, at, cached))
            })
            .collect();
        let units: Vec<Units> = rates.iter().map(|r| r.1).collect();
        let (result, kept) = aggregate(&units)?;
        let names: Vec<String> = kept
            .iter()
            .map(|&k| {
                let (index, _, _, cached) = rates[k];
                let name = self.sources[index].name();
                if cached {
                    format!("{name}(cached)")
                } else {
                    name.to_owned()
                }
            })
            .collect();
        let oldest = kept.iter().map(|&k| rates[k].2).min()?;
        Some(Quote {
            rate: to_rate(result)?,
            currency,
            timestamp: Timestamp::from_secs(oldest),
            sources: format!("median:{}", names.join(",")),
        })
    }
}

/// The service runs quotes on a multi-threaded runtime.
#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
fn quotes_are_send(oracle: &Oracle<crate::fetch::Http>, currency: Currency) {
    fn send<T: Send>(_: T) {}
    send(oracle.quotes(&[currency], 0));
    send(oracle.currencies(0));
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use super::*;

    /// Answers by URL; records every URL asked for.
    #[derive(Default)]
    struct Fake {
        answers: StdMutex<HashMap<String, Result<String, FetchError>>>,
        asked: StdMutex<Vec<String>>,
    }

    impl Fake {
        fn answer(&self, url: &str, body: &str) {
            self.answers
                .lock()
                .unwrap()
                .insert(url.into(), Ok(body.into()));
        }

        fn fail(&self, url: &str) {
            let error = Err(FetchError("timed out".into()));
            self.answers.lock().unwrap().insert(url.into(), error);
        }

        fn asked(&self) -> Vec<String> {
            std::mem::take(&mut self.asked.lock().unwrap())
        }
    }

    impl Fetch for &Fake {
        async fn get(&self, url: &str) -> Result<String, FetchError> {
            self.asked.lock().unwrap().push(url.into());
            self.answers
                .lock()
                .unwrap()
                .get(url)
                .cloned()
                .unwrap_or_else(|| Err(FetchError("no answer".into())))
        }
    }

    const COINBASE: &str = "https://api.coinbase.com/v2/exchange-rates?currency=BTC";
    const BITSTAMP_USD: &str = "https://www.bitstamp.net/api/v2/ticker/btcusd/";
    const YADIO: &str = "https://api.yadio.io/exrates/BTC";

    fn coinbase(usd: &str) -> String {
        format!(
            r#"{{"data":{{"currency":"BTC","rates":{{"USD":"{usd}","EUR":"60000","ETH":"30"}}}}}}"#
        )
    }

    fn bitstamp(last: &str) -> String {
        format!(r#"{{"last":"{last}"}}"#)
    }

    fn yadio(usd: &str) -> String {
        format!(r#"{{"BTC":{{"USD":{usd},"VES":"5000000"}}}}"#)
    }

    fn usd() -> Currency {
        Currency::from_code("USD").unwrap()
    }

    fn oracle(fake: &Fake) -> Oracle<&Fake> {
        let sources = vec![Source::Coinbase, Source::Bitstamp, Source::Yadio];
        Oracle::new(fake, sources, Timing::default())
    }

    #[tokio::test]
    async fn quotes_the_mean_of_agreeing_sources() {
        let fake = Fake::default();
        fake.answer(COINBASE, &coinbase("70000"));
        fake.answer(BITSTAMP_USD, &bitstamp("70100.5"));
        fake.answer(YADIO, &yadio("80000"));
        let oracle = oracle(&fake);
        let quote = oracle.quote(usd(), 1_000).await.unwrap();
        assert_eq!(quote.rate.to_value_string(), "70050.25");
        assert_eq!(quote.sources, "median:coinbase,bitstamp");
        assert_eq!(quote.timestamp, Timestamp::from_secs(1_000));
        assert_eq!(fake.asked().len(), 3);
    }

    #[tokio::test]
    async fn caches_for_a_minute() {
        let fake = Fake::default();
        fake.answer(COINBASE, &coinbase("70000"));
        fake.answer(BITSTAMP_USD, &bitstamp("70000"));
        fake.answer(YADIO, &yadio("70000"));
        let oracle = oracle(&fake);
        oracle.quote(usd(), 1_000).await.unwrap();
        fake.asked();
        // Within a minute: no fetching, and no `(cached)` mark.
        let quote = oracle.quote(usd(), 1_059).await.unwrap();
        assert!(fake.asked().is_empty());
        assert_eq!(quote.sources, "median:coinbase,bitstamp,yadio");
        oracle.quote(usd(), 1_060).await.unwrap();
        assert_eq!(fake.asked().len(), 3);
    }

    #[tokio::test]
    async fn reads_the_cache_without_fetching() {
        let fake = Fake::default();
        fake.answer(COINBASE, &coinbase("70000"));
        fake.answer(BITSTAMP_USD, &bitstamp("70000"));
        fake.answer(YADIO, &yadio("70000"));
        let oracle = oracle(&fake);
        assert_eq!(oracle.cached(usd(), 1_000).await, None);
        assert!(fake.asked().is_empty());
        oracle.quote(usd(), 1_000).await.unwrap();
        fake.asked();
        // Past fresh, still not fetched; marked as cached.
        let quote = oracle.cached(usd(), 1_299).await.unwrap();
        assert!(fake.asked().is_empty());
        assert_eq!(quote.rate.to_value_string(), "70000");
        assert_eq!(
            quote.sources,
            "median:coinbase(cached),bitstamp(cached),yadio(cached)"
        );
        // Stale: nothing.
        assert_eq!(oracle.cached(usd(), 1_300).await, None);
        assert!(fake.asked().is_empty());
    }

    #[tokio::test]
    async fn an_idle_oracle_fetches_nothing() {
        let fake = Fake::default();
        let oracle = oracle(&fake);
        assert!(oracle.currencies(1_000).await.is_empty());
        assert!(oracle.quotes(&[], 1_000).await.is_empty());
        assert!(fake.asked().is_empty());
    }

    #[tokio::test]
    async fn a_failing_source_backs_off_and_its_rate_is_used_while_recent() {
        let fake = Fake::default();
        fake.answer(COINBASE, &coinbase("70000"));
        fake.answer(BITSTAMP_USD, &bitstamp("70000"));
        fake.answer(YADIO, &yadio("70000"));
        let oracle = oracle(&fake);
        oracle.quote(usd(), 1_000).await.unwrap();
        fake.asked();

        fake.fail(BITSTAMP_USD);
        fake.answer(COINBASE, &coinbase("70100"));
        let quote = oracle.quote(usd(), 1_100).await.unwrap();
        assert_eq!(quote.sources, "median:coinbase,bitstamp(cached),yadio");
        assert_eq!(quote.rate.to_value_string(), "70033.33333333");
        assert_eq!(quote.timestamp, Timestamp::from_secs(1_000));
        assert_eq!(fake.asked().len(), 3);
        let failures = oracle.take_failures().await;
        assert_eq!(failures.len(), 1);
        assert_eq!((failures[0].source, failures[0].at), ("bitstamp", 1_100));

        // Backing off: Bitstamp isn't asked again until 1,160.
        oracle.quote(usd(), 1_159).await.unwrap();
        assert!(fake.asked().is_empty());
        let quote = oracle.quote(usd(), 1_160).await.unwrap();
        assert_eq!(fake.asked(), [COINBASE, BITSTAMP_USD, YADIO]);
        assert_eq!(quote.sources, "median:coinbase,bitstamp(cached),yadio");

        // Five minutes after its last rate, Bitstamp is left out.
        let quote = oracle.quote(usd(), 1_300).await.unwrap();
        assert_eq!(fake.asked(), [COINBASE, BITSTAMP_USD, YADIO]);
        assert_eq!(quote.sources, "median:coinbase,yadio");
    }

    #[tokio::test]
    async fn a_single_source_is_enough() {
        let fake = Fake::default();
        fake.answer(YADIO, &yadio("70000"));
        let oracle = oracle(&fake);
        let quote = oracle.quote(usd(), 1_000).await.unwrap();
        assert_eq!(quote.sources, "median:yadio");
        assert_eq!(oracle.take_failures().await.len(), 2);
    }

    #[tokio::test]
    async fn every_source_failing_gives_no_quote_and_no_currencies() {
        let fake = Fake::default();
        let oracle = oracle(&fake);
        assert_eq!(oracle.quote(usd(), 1_000).await, None);
        assert!(oracle.currencies(1_000).await.is_empty());
    }

    #[tokio::test]
    async fn a_currency_only_one_source_has() {
        let fake = Fake::default();
        fake.answer(COINBASE, &coinbase("70000"));
        fake.answer(YADIO, &yadio("70000"));
        let oracle = oracle(&fake);
        let ves = Currency::from_code("VES").unwrap();
        let quote = oracle.quote(ves, 1_000).await.unwrap();
        assert_eq!(quote.sources, "median:yadio");
        // Bitstamp isn't asked about VES; Coinbase is, and its answer
        // (without VES) holds for a minute.
        assert_eq!(fake.asked(), [COINBASE, YADIO]);
        oracle.quote(ves, 1_030).await.unwrap();
        assert!(fake.asked().is_empty());
        // What the sources priced on the way is available too.
        let codes: Vec<String> = oracle
            .currencies(1_030)
            .await
            .iter()
            .map(|c| c.code().to_owned())
            .collect();
        assert_eq!(codes, ["EUR", "USD", "VES"]);
    }

    #[tokio::test]
    async fn an_unexpected_answer_counts_as_a_failure() {
        let fake = Fake::default();
        fake.answer(COINBASE, "<html>maintenance</html>");
        fake.answer(BITSTAMP_USD, &bitstamp("70000"));
        let oracle = oracle(&fake);
        let quote = oracle.quote(usd(), 1_000).await.unwrap();
        assert_eq!(quote.sources, "median:bitstamp");
        let failures = oracle.take_failures().await;
        let sources: Vec<_> = failures.iter().map(|f| f.source).collect();
        assert_eq!(sources, ["coinbase", "yadio"]);
    }
}
