//! The rate sources: what each covers, what to request, and how to read the
//! answer. No I/O here; [`crate::Oracle`] does the fetching.

use std::collections::BTreeMap;

use cheerflow_proto::currency::Currency;
use serde_json::Value;

use crate::number::{Units, units_from_json};

/// Kraken's BTC trading pairs we ask for.
const KRAKEN: &[&str] = &["USD", "EUR", "GBP", "CAD", "CHF", "JPY", "AUD"];
/// Bitstamp's BTC trading pairs we ask for.
const BITSTAMP: &[&str] = &["USD", "EUR", "GBP"];
/// The currencies a mempool instance prices.
const MEMPOOL: &[&str] = &["USD", "EUR", "GBP", "CAD", "CHF", "AUD", "JPY"];

/// A source of BTC prices. All are keyless public APIs.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    /// `api.coinbase.com`: every currency in one call.
    Coinbase,
    /// `api.kraken.com`: a few traded pairs in one call.
    Kraken,
    /// `www.bitstamp.net`: one call per pair; sends no CORS headers, so
    /// native only.
    Bitstamp,
    /// `api.yadio.io`: every currency in one call; the widest coverage.
    Yadio,
    /// `blockchain.info`: about 30 currencies in one call.
    Blockchain,
    /// `api.coingecko.com`: the requested currencies in one call. Keyless
    /// use is tightly rate-limited, so browser only by default.
    CoinGecko,
    /// A mempool instance, such as the streamer's own, by its base URL (e.g.
    /// `https://mempool.space`).
    Mempool(String),
}

/// One HTTP GET and how to read its answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub url: String,
}

impl Source {
    /// The sources the streamer's app uses unless configured otherwise.
    pub fn native_defaults() -> Vec<Source> {
        vec![
            Source::Coinbase,
            Source::Kraken,
            Source::Bitstamp,
            Source::Yadio,
            Source::Blockchain,
        ]
    }

    /// The sources the SPA uses: those that allow cross-origin requests.
    pub fn browser_defaults() -> Vec<Source> {
        vec![
            Source::Coinbase,
            Source::Kraken,
            Source::Yadio,
            Source::Blockchain,
            Source::CoinGecko,
        ]
    }

    /// The name in a quote's `sources`.
    pub fn name(&self) -> &'static str {
        match self {
            Source::Coinbase => "coinbase",
            Source::Kraken => "kraken",
            Source::Bitstamp => "bitstamp",
            Source::Yadio => "yadio",
            Source::Blockchain => "blockchain",
            Source::CoinGecko => "coingecko",
            Source::Mempool(_) => "mempool",
        }
    }

    /// The source's site, where a viewer can see its prices for themselves.
    pub fn homepage(&self) -> &str {
        match self {
            Source::Coinbase => "https://www.coinbase.com",
            Source::Kraken => "https://www.kraken.com",
            Source::Bitstamp => "https://www.bitstamp.net",
            Source::Yadio => "https://yadio.io",
            Source::Blockchain => "https://www.blockchain.com",
            Source::CoinGecko => "https://www.coingecko.com",
            Source::Mempool(base) => base,
        }
    }

    /// Whether it's worth asking this source about `currency`. Sources with
    /// broad coverage are asked about anything; their answer settles it.
    pub fn may_cover(&self, currency: Currency) -> bool {
        let listed = |list: &[&str]| list.contains(&currency.code());
        match self {
            Source::Kraken => listed(KRAKEN),
            Source::Bitstamp => listed(BITSTAMP),
            Source::Mempool(_) => listed(MEMPOOL),
            Source::Coinbase | Source::Yadio | Source::Blockchain | Source::CoinGecko => true,
        }
    }

    /// The requests that price `wanted`, each of which [`Source::parse`]
    /// reads. Only Bitstamp needs more than one. Currencies the source
    /// can't cover are skipped.
    pub fn requests(&self, wanted: &[Currency]) -> Vec<Request> {
        let request = |url: String| Request { url };
        let covered = || wanted.iter().filter(|c| self.may_cover(**c));
        match self {
            Source::Coinbase => {
                vec![request(
                    "https://api.coinbase.com/v2/exchange-rates?currency=BTC".into(),
                )]
            }
            Source::Kraken => {
                let pairs: Vec<String> = KRAKEN.iter().map(|code| format!("XBT{code}")).collect();
                vec![request(format!(
                    "https://api.kraken.com/0/public/Ticker?pair={}",
                    pairs.join(",")
                ))]
            }
            Source::Bitstamp => covered()
                .map(|c| {
                    request(format!(
                        "https://www.bitstamp.net/api/v2/ticker/btc{}/",
                        c.code().to_ascii_lowercase()
                    ))
                })
                .collect(),
            Source::Yadio => vec![request("https://api.yadio.io/exrates/BTC".into())],
            Source::Blockchain => vec![request("https://blockchain.info/ticker".into())],
            Source::CoinGecko => {
                let codes: Vec<String> = covered().map(|c| c.code().to_ascii_lowercase()).collect();
                if codes.is_empty() {
                    return Vec::new();
                }
                vec![request(format!(
                    "https://api.coingecko.com/api/v3/simple/price?ids=bitcoin&vs_currencies={}",
                    codes.join(",")
                ))]
            }
            Source::Mempool(base) => {
                vec![request(format!(
                    "{}/api/v1/prices",
                    base.trim_end_matches('/')
                ))]
            }
        }
    }

    /// Reads the answer to `request`: every fiat currency it prices (codes
    /// in ISO 4217, so a crypto ticker such as `ADA` isn't taken for one).
    /// `None` if the answer isn't what this source sends.
    pub fn parse(&self, request: &Request, body: &str) -> Option<BTreeMap<Currency, Units>> {
        let json: Value = serde_json::from_str(body).ok()?;
        let mut rates = BTreeMap::new();
        let mut add = |code: &str, price: &Value| {
            let currency = Currency::from_code(code).filter(|c| c.minor_units().is_some());
            if let (Some(currency), Some(units)) = (currency, units_from_json(price)) {
                rates.insert(currency, units);
            }
        };
        match self {
            Source::Coinbase => {
                let data = json.get("data")?;
                if data.get("currency")?.as_str()? != "BTC" {
                    return None;
                }
                for (code, price) in data.get("rates")?.as_object()? {
                    add(code, price);
                }
            }
            Source::Kraken => {
                if !json.get("error")?.as_array()?.is_empty() {
                    return None;
                }
                for (pair, ticker) in json.get("result")?.as_object()? {
                    // `XBTAUD`, but `XXBTZUSD` for older pairs.
                    let code = pair
                        .strip_prefix("XXBTZ")
                        .or_else(|| pair.strip_prefix("XBT"))
                        .unwrap_or_default();
                    // `c` is the last trade: [price, volume].
                    add(code, ticker.get("c")?.get(0)?);
                }
            }
            Source::Bitstamp => {
                let code = request
                    .url
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()?
                    .strip_prefix("btc")?
                    .to_ascii_uppercase();
                add(&code, json.get("last")?);
            }
            Source::Yadio => {
                for (code, price) in json.get("BTC")?.as_object()? {
                    add(code, price);
                }
            }
            Source::Blockchain => {
                for (code, ticker) in json.as_object()? {
                    add(code, ticker.get("last")?);
                }
            }
            Source::CoinGecko => {
                for (code, price) in json.get("bitcoin")?.as_object()? {
                    add(&code.to_ascii_uppercase(), price);
                }
            }
            Source::Mempool(_) => {
                for (code, price) in json.as_object()? {
                    if code != "time" {
                        add(code, price);
                    }
                }
            }
        }
        Some(rates)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn currency(code: &str) -> Currency {
        Currency::from_code(code).unwrap()
    }

    /// Parses a saved answer (`tests/responses/`, fetched 2026-11-06).
    fn parse(source: Source, wanted: &[&str], body: &str) -> BTreeMap<String, Units> {
        let wanted: Vec<Currency> = wanted.iter().map(|c| currency(c)).collect();
        let requests = source.requests(&wanted);
        assert_eq!(requests.len(), 1, "{source:?}");
        source
            .parse(&requests[0], body)
            .unwrap()
            .into_iter()
            .map(|(c, units)| (c.code().to_owned(), units))
            .collect()
    }

    const UNIT: Units = 100_000_000;

    #[test]
    fn coinbase() {
        let rates = parse(
            Source::Coinbase,
            &["USD"],
            include_str!("../tests/responses/coinbase.json"),
        );
        assert_eq!(rates["USD"], 7_559_564 * UNIT / 100);
        assert_eq!(rates["AED"], 27_758_720_613_867);
        // Crypto tickers aren't currencies, not even three-letter ones.
        assert!(!rates.contains_key("ADA") && !rates.contains_key("ETH"));
    }

    #[test]
    fn kraken() {
        let rates = parse(
            Source::Kraken,
            &["USD"],
            include_str!("../tests/responses/kraken.json"),
        );
        assert_eq!(rates.len(), 7);
        assert_eq!(rates["AUD"], 11_010_040 * UNIT / 100);
        assert!(rates.contains_key("USD") && rates.contains_key("JPY"));
    }

    #[test]
    fn kraken_errors() {
        let request = &Source::Kraken.requests(&[])[0];
        let body = r#"{"error":["EGeneral:Too many requests"]}"#;
        assert_eq!(Source::Kraken.parse(request, body), None);
    }

    #[test]
    fn bitstamp() {
        let wanted = [currency("USD"), currency("EUR"), currency("JPY")];
        let requests = Source::Bitstamp.requests(&wanted);
        assert_eq!(
            requests.iter().map(|r| r.url.as_str()).collect::<Vec<_>>(),
            [
                "https://www.bitstamp.net/api/v2/ticker/btcusd/",
                "https://www.bitstamp.net/api/v2/ticker/btceur/"
            ]
        );
        let rates = Source::Bitstamp
            .parse(
                &requests[0],
                include_str!("../tests/responses/bitstamp.json"),
            )
            .unwrap();
        assert_eq!(
            rates.into_iter().collect::<Vec<_>>(),
            [(currency("USD"), 7_558_622 * UNIT / 100)]
        );
    }

    #[test]
    fn yadio() {
        let rates = parse(
            Source::Yadio,
            &["USD"],
            include_str!("../tests/responses/yadio.json"),
        );
        assert_eq!(rates["AED"], 27_788_262 * UNIT / 100);
        assert!(!rates.contains_key("BTC"));
        assert!(rates.len() > 100);
    }

    #[test]
    fn blockchain() {
        let rates = parse(
            Source::Blockchain,
            &["USD"],
            include_str!("../tests/responses/blockchain.json"),
        );
        assert_eq!(rates["ARS"], 11_682_226_141 * UNIT / 100);
        assert_eq!(rates["AUD"], 11_007_043 * UNIT / 100);
    }

    #[test]
    fn coingecko() {
        let rates = parse(
            Source::CoinGecko,
            &["USD", "EUR", "GBP"],
            include_str!("../tests/responses/coingecko.json"),
        );
        assert_eq!(rates["USD"], 75_630 * UNIT);
        assert_eq!(rates["GBP"], 56_637 * UNIT);
        assert_eq!(
            Source::CoinGecko.requests(&[currency("USD"), currency("EUR")])[0].url,
            "https://api.coingecko.com/api/v3/simple/price?ids=bitcoin&vs_currencies=usd,eur"
        );
    }

    #[test]
    fn mempool() {
        let source = Source::Mempool("https://mempool.example/".into());
        assert_eq!(
            source.requests(&[])[0].url,
            "https://mempool.example/api/v1/prices"
        );
        let rates = parse(
            source,
            &["USD"],
            include_str!("../tests/responses/mempool.json"),
        );
        assert_eq!(rates["USD"], 75_648 * UNIT);
        assert_eq!(rates["JPY"], 12_002_978 * UNIT);
        assert_eq!(rates.len(), 7);
    }

    #[test]
    fn rejects_unexpected_answers() {
        for source in Source::native_defaults()
            .into_iter()
            .chain([Source::CoinGecko])
        {
            let request = &source.requests(&[currency("USD")])[0];
            assert_eq!(source.parse(request, "not json"), None, "{source:?}");
            assert_eq!(source.parse(request, "[]"), None, "{source:?}");
        }
    }
}
