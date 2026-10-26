//! The cheer invoice or error (`kind:2843`): a rumor from the service key to
//! the request's reply key.

use std::str::FromStr;

use lightning_invoice::Bolt11Invoice;
use nostr::event::{EventId, Tag, UnsignedEvent};
use nostr::key::PublicKey;
use nostr::types::Timestamp;

use crate::amount::{Amount, Denomination, ParseError, Rate, Sats, sats_from_fiat};
use crate::currency::Currency;
use crate::error::Error;
use crate::kind;
use crate::request::ReplyTarget;
use crate::tags::{TagList, Values, tag};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    /// The service key: the seal's author.
    pub service: PublicKey,
    pub created_at: Timestamp,
    /// The request id (`e`).
    pub request: EventId,
    /// The payer key (`p`).
    pub payer: PublicKey,
    pub body: ReplyBody,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplyBody {
    Invoice(Invoice),
    Error(ErrorReply),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invoice {
    pub amount: Sats,
    pub bolt11: Option<Bolt11>,
    pub ark: Vec<ArkDestination>,
    /// The quote, if there is one in a currency this crate knows.
    pub quote: Option<Quote>,
    pub expiration: Timestamp,
}

/// A BOLT11 invoice that parses and whose signature verifies, kept as the
/// service wrote it.
#[derive(Clone, Debug)]
pub struct Bolt11 {
    text: String,
    invoice: Box<Bolt11Invoice>,
}

impl Bolt11 {
    pub fn parse(text: &str) -> Option<Bolt11> {
        let invoice = Box::new(Bolt11Invoice::from_str(text).ok()?);
        Some(Bolt11 {
            text: text.to_owned(),
            invoice,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn invoice(&self) -> &Bolt11Invoice {
        &self.invoice
    }
}

impl PartialEq for Bolt11 {
    fn eq(&self, other: &Bolt11) -> bool {
        self.text == other.text
    }
}

impl Eq for Bolt11 {}

/// An Ark address, never parsed: whether it can be paid is for the payer's
/// wallet to decide.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArkDestination {
    pub address: String,
    /// A display label for the Ark server.
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quote {
    /// The price of 1 BTC in `currency`.
    pub rate: Rate,
    pub currency: Currency,
    pub timestamp: Timestamp,
    /// Free text; not to be interpreted.
    pub sources: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorReply {
    pub code: ErrorCode,
    /// Seconds.
    pub retry_after: Option<u64>,
    /// `content`: a human-readable message.
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    Busy,
    /// With the difficulty required, in bits.
    PowRequired(u8),
    AmountOutOfRange,
    /// With the accepted denominations this crate knows.
    UnsupportedCurrency(Vec<Denomination>),
    Invalid,
    /// A code this crate doesn't know: a failure of the request.
    Unknown(String),
}

impl ErrorCode {
    pub fn name(&self) -> &str {
        match self {
            ErrorCode::Busy => "busy",
            ErrorCode::PowRequired(_) => "pow_required",
            ErrorCode::AmountOutOfRange => "amount_out_of_range",
            ErrorCode::UnsupportedCurrency(_) => "unsupported_currency",
            ErrorCode::Invalid => "invalid",
            ErrorCode::Unknown(code) => code,
        }
    }
}

/// Something a client may warn about or reject an invoice for. None of these
/// make the reply invalid; see the NIP's client policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Problem {
    /// The `bolt11` isn't for exactly `amount` (`sats × 1000` msat), or has
    /// no amount.
    Bolt11Amount,
    /// A `BTC` request was invoiced for a different amount.
    NotRequestedAmount,
    /// A fiat request has no quote in its currency.
    MissingQuote,
    /// `amount` doesn't follow "Sats from fiat" with the quote.
    SatsMismatch,
    /// The destinations are for different networks, as far as their formats
    /// show.
    NetworkMismatch,
    /// Some destination is for a test network.
    NotMainnet,
    /// `expiration − created_at` is outside 5 to 60 minutes.
    ValidityPeriod,
}

impl Reply {
    pub fn invoice(target: &ReplyTarget, created_at: Timestamp, invoice: Invoice) -> Reply {
        Reply::new(target, created_at, ReplyBody::Invoice(invoice))
    }

    pub fn error(target: &ReplyTarget, created_at: Timestamp, error: ErrorReply) -> Reply {
        Reply::new(target, created_at, ReplyBody::Error(error))
    }

    fn new(target: &ReplyTarget, created_at: Timestamp, body: ReplyBody) -> Reply {
        Reply {
            service: target.service,
            created_at,
            request: target.request,
            payer: target.payer,
            body,
        }
    }

    /// Parses a reply rumor whose `pubkey` is the seal's author; see
    /// [`crate::wrap`]. A reply with an `error` tag is an error, whatever
    /// else it carries.
    pub fn from_rumor(rumor: &UnsignedEvent) -> Result<Reply, Error> {
        if rumor.kind != kind::REPLY {
            return Err(Error::WrongKind(rumor.kind.as_u16()));
        }
        let tags = TagList::new(&rumor.tags);
        let request = tags.one("e")?.event_id(1)?;
        let payer = tags.one("p")?.public_key(1)?;
        let body = match tags.optional("error")? {
            Some(error) => ReplyBody::Error(parse_error(tags, error, &rumor.content)?),
            None => ReplyBody::Invoice(parse_invoice(tags)?),
        };
        Ok(Reply {
            service: rumor.pubkey,
            created_at: rumor.created_at,
            request,
            payer,
            body,
        })
    }

    /// The rumor to seal with the service key.
    pub fn to_rumor(&self) -> UnsignedEvent {
        let mut tags = vec![
            tag(["e", &self.request.to_hex()]),
            tag(["p", &self.payer.to_hex()]),
        ];
        let content = match &self.body {
            ReplyBody::Invoice(invoice) => {
                invoice_tags(invoice, &mut tags);
                ""
            }
            ReplyBody::Error(error) => {
                error_tags(error, &mut tags);
                error.message.as_str()
            }
        };
        let mut rumor =
            UnsignedEvent::new(self.service, self.created_at, kind::REPLY, tags, content);
        rumor.ensure_id();
        rumor
    }
}

fn parse_invoice(tags: TagList<'_>) -> Result<Invoice, Error> {
    let amount = tags.one("amount")?;
    if amount.get(2)? != "BTC" {
        return Err(amount.malformed());
    }
    let amount = match amount.amount(1)? {
        Amount::Btc(sats) if sats != Sats::ZERO => sats,
        Amount::Btc(_) => return Err(Error::Invalid("the amount is zero")),
        Amount::Fiat(_) => unreachable!("checked for BTC"),
    };

    let bolt11 = match tags.optional("bolt11")? {
        Some(values) => Some(Bolt11::parse(values.get(1)?).ok_or(values.malformed())?),
        None => None,
    };
    let mut ark: Vec<ArkDestination> = Vec::new();
    for values in tags.all("ark") {
        let address = values.get(1)?;
        if address.is_empty() {
            return Err(values.malformed());
        }
        if ark.iter().any(|destination| destination.address == address) {
            return Err(Error::Invalid("an ark address is listed twice"));
        }
        ark.push(ArkDestination {
            address: address.to_owned(),
            label: values.get_optional(2).map(str::to_owned),
        });
    }
    if bolt11.is_none() && ark.is_empty() {
        return Err(Error::Invalid("no payment destination"));
    }

    let quote = tags
        .optional("quote")?
        .map(parse_quote)
        .transpose()?
        .flatten();
    let expiration = tags.one("expiration")?.timestamp(1)?;
    Ok(Invoice {
        amount,
        bolt11,
        ark,
        quote,
        expiration,
    })
}

/// `None` for a quote in a currency this crate doesn't know.
fn parse_quote(values: Values<'_>) -> Result<Option<Quote>, Error> {
    let rate = Rate::parse(values.get(1)?).map_err(|_| values.malformed())?;
    let currency = match Denomination::parse(values.get(2)?) {
        Ok(Denomination::Fiat(currency)) => currency,
        Err(ParseError::UnknownCurrency) => return Ok(None),
        Ok(Denomination::Btc) | Err(_) => return Err(values.malformed()),
    };
    Ok(Some(Quote {
        rate,
        currency,
        timestamp: values.timestamp(3)?,
        sources: values.get(4)?.to_owned(),
    }))
}

fn parse_error(tags: TagList<'_>, error: Values<'_>, content: &str) -> Result<ErrorReply, Error> {
    let code = match error.get(1)? {
        "busy" => ErrorCode::Busy,
        "pow_required" => ErrorCode::PowRequired(tags.one("pow")?.uint(1)?),
        "amount_out_of_range" => ErrorCode::AmountOutOfRange,
        "unsupported_currency" => {
            let mut accepted = Vec::new();
            for values in tags.all("currency") {
                match Denomination::parse(values.get(1)?) {
                    Ok(denomination) => accepted.push(denomination),
                    Err(ParseError::UnknownCurrency) => {}
                    Err(_) => return Err(values.malformed()),
                }
            }
            if tags.all("currency").next().is_none() {
                return Err(Error::MissingTag("currency"));
            }
            ErrorCode::UnsupportedCurrency(accepted)
        }
        "invalid" => ErrorCode::Invalid,
        other => ErrorCode::Unknown(other.to_owned()),
    };
    let retry_after = tags
        .optional("retry_after")?
        .map(|retry_after| retry_after.uint(1))
        .transpose()?;
    Ok(ErrorReply {
        code,
        retry_after,
        message: content.to_owned(),
    })
}

fn invoice_tags(invoice: &Invoice, tags: &mut Vec<Tag>) {
    tags.push(tag(["amount", &invoice.amount.to_btc_string(), "BTC"]));
    if let Some(bolt11) = &invoice.bolt11 {
        tags.push(tag(["bolt11", bolt11.as_str()]));
    }
    for destination in &invoice.ark {
        match &destination.label {
            Some(label) => tags.push(tag(["ark", destination.address.as_str(), label.as_str()])),
            None => tags.push(tag(["ark", destination.address.as_str()])),
        }
    }
    if let Some(quote) = &invoice.quote {
        tags.push(tag([
            "quote",
            &quote.rate.to_value_string(),
            quote.currency.code(),
            &quote.timestamp.as_secs().to_string(),
            &quote.sources,
        ]));
    }
    tags.push(tag([
        "expiration",
        &invoice.expiration.as_secs().to_string(),
    ]));
}

fn error_tags(error: &ErrorReply, tags: &mut Vec<Tag>) {
    tags.push(tag(["error", error.code.name()]));
    match &error.code {
        ErrorCode::PowRequired(bits) => tags.push(tag(["pow", &bits.to_string()])),
        ErrorCode::UnsupportedCurrency(accepted) => {
            tags.extend(accepted.iter().map(|d| tag(["currency", d.code()])));
        }
        _ => {}
    }
    if let Some(retry_after) = error.retry_after {
        tags.push(tag(["retry_after", &retry_after.to_string()]));
    }
}

impl Invoice {
    /// The NIP's suggested client checks, for an invoice created at
    /// `created_at` in reply to a request for `requested`.
    pub fn problems(&self, created_at: Timestamp, requested: &Amount) -> Vec<Problem> {
        let mut problems = Vec::new();
        if let Some(bolt11) = &self.bolt11 {
            let msat = self.amount.get().checked_mul(1000);
            if bolt11.invoice.amount_milli_satoshis() != msat {
                problems.push(Problem::Bolt11Amount);
            }
        }
        match requested {
            Amount::Btc(sats) if *sats != self.amount => problems.push(Problem::NotRequestedAmount),
            Amount::Btc(_) => {}
            Amount::Fiat(fiat) => match &self.quote {
                Some(quote) if quote.currency == fiat.currency() => {
                    if sats_from_fiat(fiat, quote.rate) != Some(self.amount) {
                        problems.push(Problem::SatsMismatch);
                    }
                }
                _ => problems.push(Problem::MissingQuote),
            },
        }
        let mainnet = self.destination_networks();
        if mainnet.contains(&true) && mainnet.contains(&false) {
            problems.push(Problem::NetworkMismatch);
        }
        if mainnet.contains(&false) {
            problems.push(Problem::NotMainnet);
        }
        let validity = self.expiration.as_secs().checked_sub(created_at.as_secs());
        if !validity.is_some_and(|seconds| (5 * 60..=60 * 60).contains(&seconds)) {
            problems.push(Problem::ValidityPeriod);
        }
        problems
    }

    /// For each destination whose format shows it, whether it is for mainnet.
    /// Ark addresses show only mainnet (`ark1`) or a test network (`tark1`).
    fn destination_networks(&self) -> Vec<bool> {
        let bolt11 = self
            .bolt11
            .iter()
            .map(|bolt11| bolt11.invoice.currency() == lightning_invoice::Currency::Bitcoin);
        let ark = self.ark.iter().filter_map(|destination| {
            let address = destination.address.to_ascii_lowercase();
            if address.starts_with("ark1") {
                Some(true)
            } else if address.starts_with("tark1") {
                Some(false)
            } else {
                None
            }
        });
        bolt11.chain(ark).collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use bitcoin::hashes::{Hash, sha256};
    use bitcoin::secp256k1::{Secp256k1, SecretKey};
    use lightning_invoice::{Currency as Network, InvoiceBuilder, PaymentSecret};
    use nostr::event::Tags;

    use super::*;
    use crate::amount::FiatAmount;
    use crate::test_keys;

    /// A signed BOLT11 invoice for `sats` (or no amount), made reproducibly
    /// from `seed`.
    pub(crate) fn bolt11(network: Network, sats: Option<u64>, seed: u8) -> String {
        let secp = Secp256k1::new();
        let node_key = SecretKey::from_slice(&[0x11; 32]).unwrap();
        let preimage = [seed; 32];
        let mut builder = InvoiceBuilder::new(network)
            .description("cheer".to_owned())
            .payment_hash(sha256::Hash::hash(&preimage))
            .payment_secret(PaymentSecret([seed ^ 0xff; 32]))
            .duration_since_epoch(Duration::from_secs(1_761_068_702))
            .min_final_cltv_expiry_delta(144);
        if let Some(sats) = sats {
            builder = builder.amount_milli_satoshis(sats * 1000);
        }
        builder
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &node_key))
            .unwrap()
            .to_string()
    }

    fn target() -> ReplyTarget {
        ReplyTarget {
            request: EventId::from_byte_array([7; 32]),
            payer: test_keys(3).public_key(),
            reply_key: test_keys(4).public_key(),
            service: test_keys(2).public_key(),
        }
    }

    fn sample_invoice() -> Invoice {
        Invoice {
            amount: Sats::new(4762).unwrap(),
            bolt11: Some(Bolt11::parse(&bolt11(Network::Bitcoin, Some(4762), 1)).unwrap()),
            ark: vec![ArkDestination {
                address: "ark1qexample".to_owned(),
                label: Some("Second".to_owned()),
            }],
            quote: Some(Quote {
                rate: Rate::parse("105000").unwrap(),
                currency: Currency::from_code("USD").unwrap(),
                timestamp: Timestamp::from_secs(1_761_068_690),
                sources: "median:coinbase,kraken,bitstamp".to_owned(),
            }),
            expiration: Timestamp::from_secs(1_761_069_302),
        }
    }

    const CREATED: Timestamp = Timestamp::from_secs(1_761_068_702);

    fn parse_with(tags: Vec<Vec<String>>, content: &str) -> Result<Reply, Error> {
        let mut rumor = Reply::invoice(&target(), CREATED, sample_invoice()).to_rumor();
        rumor.tags = Tags::from_list(tags.into_iter().map(tag).collect());
        rumor.content = content.to_owned();
        Reply::from_rumor(&rumor)
    }

    fn header() -> Vec<Vec<String>> {
        let target = target();
        vec![
            vec!["e".into(), target.request.to_hex()],
            vec!["p".into(), target.payer.to_hex()],
        ]
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn round_trips() {
        let replies = [
            Reply::invoice(&target(), CREATED, sample_invoice()),
            Reply::invoice(
                &target(),
                CREATED,
                Invoice {
                    bolt11: None,
                    quote: None,
                    ..sample_invoice()
                },
            ),
            Reply::error(
                &target(),
                CREATED,
                ErrorReply {
                    code: ErrorCode::UnsupportedCurrency(vec![
                        Denomination::Btc,
                        Denomination::parse("USD").unwrap(),
                    ]),
                    retry_after: None,
                    message: "Sorry, I can't price that currency.".to_owned(),
                },
            ),
            Reply::error(
                &target(),
                CREATED,
                ErrorReply {
                    code: ErrorCode::PowRequired(20),
                    retry_after: Some(30),
                    message: String::new(),
                },
            ),
            Reply::error(
                &target(),
                CREATED,
                ErrorReply {
                    code: ErrorCode::Busy,
                    retry_after: None,
                    message: String::new(),
                },
            ),
        ];
        for reply in replies {
            let rumor = reply.to_rumor();
            assert_eq!(Reply::from_rumor(&rumor), Ok(reply));
        }
    }

    #[test]
    fn invoice_rules() {
        let mut ok = header();
        ok.push(strings(&["amount", "0.00004762", "BTC"]));
        ok.push(strings(&["ark", "tark1qexample"]));
        ok.push(strings(&["expiration", "1761069302"]));
        assert!(parse_with(ok.clone(), "ignored").is_ok());

        let replace = |index: usize, values: &[&str]| {
            let mut tags = ok.clone();
            tags[index] = strings(values);
            tags
        };
        let without = |index: usize| {
            let mut tags = ok.clone();
            tags.remove(index);
            tags
        };
        assert_eq!(parse_with(without(0), ""), Err(Error::MissingTag("e")));
        assert_eq!(parse_with(without(1), ""), Err(Error::MissingTag("p")));
        assert_eq!(parse_with(without(2), ""), Err(Error::MissingTag("amount")));
        assert_eq!(
            parse_with(without(3), ""),
            Err(Error::Invalid("no payment destination"))
        );
        assert_eq!(
            parse_with(without(4), ""),
            Err(Error::MissingTag("expiration"))
        );
        assert_eq!(
            parse_with(replace(2, &["amount", "5.00", "USD"]), ""),
            Err(Error::MalformedTag("amount"))
        );
        assert_eq!(
            parse_with(replace(2, &["amount", "0.00000000", "BTC"]), ""),
            Err(Error::Invalid("the amount is zero"))
        );
        assert_eq!(
            parse_with(replace(0, &["e", "00"]), ""),
            Err(Error::MalformedTag("e"))
        );
        assert_eq!(
            parse_with(replace(3, &["ark", ""]), ""),
            Err(Error::MalformedTag("ark"))
        );

        let mut tags = ok.clone();
        tags.push(strings(&["ark", "tark1qexample"]));
        assert_eq!(
            parse_with(tags, ""),
            Err(Error::Invalid("an ark address is listed twice"))
        );

        let mut tags = ok.clone();
        tags.push(strings(&["bolt11", "lnbc1nonsense"]));
        assert_eq!(parse_with(tags, ""), Err(Error::MalformedTag("bolt11")));

        let quote = |values: &[&str]| {
            let mut tags = ok.clone();
            tags.push(strings(values));
            parse_with(tags, "")
        };
        assert!(quote(&["quote", "105000.00", "USD", "1761068690", "x"]).is_ok());
        assert_eq!(
            quote(&["quote", "105000", "USD", "1761068690"]),
            Err(Error::MalformedTag("quote"))
        );
        assert_eq!(
            quote(&["quote", "0", "USD", "1761068690", "x"]),
            Err(Error::MalformedTag("quote"))
        );
        assert_eq!(
            quote(&["quote", "1", "BTC", "1761068690", "x"]),
            Err(Error::MalformedTag("quote"))
        );
        let ReplyBody::Invoice(invoice) = quote(&["quote", "1", "ABC", "1761068690", "x"])
            .unwrap()
            .body
        else {
            panic!("not an invoice");
        };
        assert_eq!(invoice.quote, None);
    }

    #[test]
    fn error_rules() {
        let error = |extra: &[&[&str]]| {
            let mut tags = header();
            tags.extend(extra.iter().map(|values| strings(values)));
            parse_with(tags, "message").map(|reply| match reply.body {
                ReplyBody::Error(error) => error,
                ReplyBody::Invoice(_) => panic!("not an error"),
            })
        };
        assert_eq!(error(&[&["error", "busy"]]).unwrap().message, "message");
        assert_eq!(
            error(&[&["error", "pow_required"]]),
            Err(Error::MissingTag("pow"))
        );
        assert_eq!(
            error(&[&["error", "pow_required"], &["pow", "20"]])
                .unwrap()
                .code,
            ErrorCode::PowRequired(20)
        );
        assert_eq!(
            error(&[&["error", "unsupported_currency"]]),
            Err(Error::MissingTag("currency"))
        );
        assert_eq!(
            error(&[
                &["error", "unsupported_currency"],
                &["currency", "ABC"],
                &["currency", "BTC"]
            ])
            .unwrap()
            .code,
            ErrorCode::UnsupportedCurrency(vec![Denomination::Btc])
        );
        assert_eq!(
            error(&[&["error", "unsupported_currency"], &["currency", "btc"]]),
            Err(Error::MalformedTag("currency"))
        );
        assert_eq!(
            error(&[&["error", "later"]]).unwrap().code,
            ErrorCode::Unknown("later".to_owned())
        );
        assert_eq!(
            error(&[&["error", "busy"], &["retry_after", "60"]])
                .unwrap()
                .retry_after,
            Some(60)
        );
        assert_eq!(
            error(&[&["error", "busy"], &["retry_after", "1.5"]]),
            Err(Error::MalformedTag("retry_after"))
        );
        assert_eq!(
            error(&[&["error", "busy"], &["error", "invalid"]]),
            Err(Error::DuplicateTag("error"))
        );
        // An error tag makes it an error, whatever else is there.
        assert_eq!(
            error(&[
                &["error", "invalid"],
                &["amount", "0.00004762", "BTC"],
                &["ark", "ark1q"]
            ])
            .unwrap()
            .code,
            ErrorCode::Invalid
        );
    }

    #[test]
    fn problems() {
        let usd = Currency::from_code("USD").unwrap();
        let five_usd = Amount::Fiat(FiatAmount::new(usd, 500));
        let invoice = sample_invoice();
        assert_eq!(invoice.problems(CREATED, &five_usd), []);

        let wrong_bolt11 = Invoice {
            bolt11: Some(Bolt11::parse(&bolt11(Network::Bitcoin, Some(4761), 1)).unwrap()),
            ..sample_invoice()
        };
        assert_eq!(
            wrong_bolt11.problems(CREATED, &five_usd),
            [Problem::Bolt11Amount]
        );
        let no_amount = Invoice {
            bolt11: Some(Bolt11::parse(&bolt11(Network::Bitcoin, None, 1)).unwrap()),
            ..sample_invoice()
        };
        assert_eq!(
            no_amount.problems(CREATED, &five_usd),
            [Problem::Bolt11Amount]
        );

        let off_by_one = Invoice {
            amount: Sats::new(4763).unwrap(),
            bolt11: None,
            ..sample_invoice()
        };
        assert_eq!(
            off_by_one.problems(CREATED, &five_usd),
            [Problem::SatsMismatch]
        );
        let no_quote = Invoice {
            quote: None,
            ..sample_invoice()
        };
        assert_eq!(
            no_quote.problems(CREATED, &five_usd),
            [Problem::MissingQuote]
        );
        let eur = Amount::Fiat(FiatAmount::new(Currency::from_code("EUR").unwrap(), 500));
        assert_eq!(invoice.problems(CREATED, &eur), [Problem::MissingQuote]);

        let btc = |sats| Amount::Btc(Sats::new(sats).unwrap());
        assert_eq!(invoice.problems(CREATED, &btc(4762)), []);
        assert_eq!(
            invoice.problems(CREATED, &btc(4000)),
            [Problem::NotRequestedAmount]
        );

        let signet = Invoice {
            bolt11: Some(Bolt11::parse(&bolt11(Network::Signet, Some(4762), 1)).unwrap()),
            ..sample_invoice()
        };
        assert_eq!(
            signet.problems(CREATED, &five_usd),
            [Problem::NetworkMismatch, Problem::NotMainnet]
        );
        let test_ark = Invoice {
            bolt11: Some(Bolt11::parse(&bolt11(Network::Signet, Some(4762), 1)).unwrap()),
            ark: vec![ArkDestination {
                address: "tark1qexample".to_owned(),
                label: None,
            }],
            ..sample_invoice()
        };
        assert_eq!(test_ark.problems(CREATED, &five_usd), [Problem::NotMainnet]);

        let short = Invoice {
            expiration: CREATED + 299,
            ..sample_invoice()
        };
        assert_eq!(
            short.problems(CREATED, &five_usd),
            [Problem::ValidityPeriod]
        );
        let long = Invoice {
            expiration: CREATED + 3601,
            ..sample_invoice()
        };
        assert_eq!(long.problems(CREATED, &five_usd), [Problem::ValidityPeriod]);
        let past = Invoice {
            expiration: CREATED - 1,
            ..sample_invoice()
        };
        assert_eq!(past.problems(CREATED, &five_usd), [Problem::ValidityPeriod]);
    }
}
