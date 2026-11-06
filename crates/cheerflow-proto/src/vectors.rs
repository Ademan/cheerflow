//! Test vectors, in `vectors/*.json`: generated here, and checked against
//! the files on every test run. Set `CHEERFLOW_WRITE_VECTORS=1` to rewrite
//! them after a deliberate change.
//!
//! Every key, nonce and signature's auxiliary randomness is fixed, so the
//! files are reproducible byte for byte.

use std::time::Duration;

use bitcoin::hex::DisplayHex;
use lightning_invoice::Currency as Network;
use nostr::event::{Event, EventId, Tag, Tags, UnsignedEvent};
use nostr::key::{Keys, SecretKey};
use nostr::nips::nip01::Coordinate;
use nostr::types::{RelayUrl, Timestamp};
use serde_json::{Value, json};

use crate::amount::{
    Amount, Decimal, Denomination, FiatAmount, Limit, LimitKind, ParseError, Rate, Sats,
    sats_from_fiat,
};
use crate::currency::Currency;
use crate::endpoint::Endpoint;
use crate::error::Error;
use crate::kind;
use crate::method::Method;
use crate::receipt::{Acknowledgement, Payment, Receipt, ReceiptStatus, Statement};
use crate::reply::tests::bolt11;
use crate::reply::{ArkDestination, Bolt11, ErrorCode, ErrorReply, Invoice, Quote, Reply};
use crate::request::{ReplyTarget, Request};
use crate::status::Status;
use crate::tags::{format_coordinate, tag};
use crate::test_keys;
use crate::wrap::{self, Randomness, open, seal_and_store, seal_and_wrap};

/// Compares `value` with `vectors/<name>`, or writes it there.
fn check(name: &str, value: &Value) {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/vectors");
    let path = format!("{dir}/{name}");
    let text = serde_json::to_string_pretty(value).unwrap() + "\n";
    if std::env::var_os("CHEERFLOW_WRITE_VECTORS").is_some() {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(&path, text).unwrap();
    } else {
        let on_disk = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            on_disk == text,
            "{path} is out of date; rerun with CHEERFLOW_WRITE_VECTORS=1 if the change is deliberate"
        );
    }
}

/// An event or rumor's JSON, as a value.
fn to_value(json: String) -> Value {
    serde_json::from_str(&json).unwrap()
}

/// A stable name for an error, for the files.
fn error_code(error: &Error) -> String {
    match error {
        Error::WrongKind(_) => "wrong_kind".to_owned(),
        Error::BadSignature => "bad_signature".to_owned(),
        Error::Decryption => "decryption".to_owned(),
        Error::MissingTag(tag) => format!("missing_tag:{tag}"),
        Error::DuplicateTag(tag) => format!("duplicate_tag:{tag}"),
        Error::MalformedTag(tag) => format!("malformed_tag:{tag}"),
        Error::AmountOutOfRange(tag) => format!("amount_out_of_range:{tag}"),
        Error::Invalid(_) => "invalid".to_owned(),
    }
}

fn outcome<T>(result: &Result<T, ParseError>) -> &'static str {
    match result {
        Ok(_) => "ok",
        Err(ParseError::Malformed) => "invalid",
        Err(ParseError::OutOfRange) => "out_of_range",
    }
}

/// The formula's `N` and `D`, or `None` for either that doesn't fit in a
/// signed 64-bit integer. Both `None` if the rate itself is out of range.
fn n_and_d(amount: Decimal, rate: &str) -> (Option<u64>, Option<u64>) {
    let Ok(rate) = Rate::parse(rate) else {
        return (None, None);
    };
    let fits = |x: u128| u64::try_from(x).ok().filter(|&x| x <= i64::MAX as u64);
    let rate = rate.value();
    let n = u128::from(amount.mantissa()) * 10u128.pow(8 + u32::from(rate.decimals()));
    let d = u128::from(rate.mantissa()) * 10u128.pow(amount.decimals().into());
    (fits(n), fits(d))
}

#[test]
fn amounts() {
    let values = [
        "5.00",
        "5",
        "5.10",
        "0",
        "0.0",
        "100",
        "85000.000000",
        "5.0000000000000000000000",
        "0.000000000000000001",
        "9223372036854775807",
        "922337203685477580.7",
        "1.00000000000000000000000000000000000000000000000000000000000000",
        "1.00000000000000000000000000000000000000000000000000000000000001",
        "9223372036854775808",
        "92233720368547758.080",
        "0.0000000000000000001",
        "1.000000000000000000000000000000000000000000000000000000000000000",
        "0.000000000000000000000000000000000000000000000000000000000000001",
        "",
        ".5",
        "5.",
        "05",
        "00",
        "00.5",
        "+5",
        "-5",
        "5e0",
        "5E0",
        "5,00",
        " 5",
        "5 ",
        "1_000",
        "0x10",
        "٥",
        "5..0",
        "Infinity",
        "NaN",
    ];
    let btc = [
        "0.00021000",
        "0.00021",
        "1",
        "1.000000000",
        "21000000",
        "21000000.00000000",
        "0.00000001",
        "0.000000001",
        "0.0000000010",
        "0.123456789",
        "21000000.00000001",
        "92233720368.54775808",
    ];
    let denominations = [
        "BTC", "USD", "JPY", "XAU", "XYZ", "usd", "Usd", "US", "USDT", "U5D", "",
    ];
    let sats = [
        ("5.00", "USD", "105000", Some("The NIP's invoice example.")),
        ("5", "USD", "105000", Some("Same value as 5.00.")),
        (
            "5.00",
            "USD",
            "105000.00000000",
            Some("Trailing zeros in the rate change nothing."),
        ),
        ("500", "JPY", "15000000", None),
        ("1.000", "KWD", "30000", None),
        ("1", "USD", "1", Some("Exactly 1 BTC.")),
        (
            "0.01",
            "USD",
            "2000000",
            Some("Exactly half a sat rounds up."),
        ),
        (
            "0.01",
            "USD",
            "2000000.00000001",
            Some("Just under half a sat rounds down, to 0."),
        ),
        ("0.03", "USD", "2000000", Some("1.5 sats rounds up.")),
        ("1", "USD", "80000000", Some("1.25 sats rounds down.")),
        (
            "3",
            "USD",
            "200000000",
            Some("1.5 sats, with no decimals anywhere."),
        ),
        (
            "0.001",
            "USD",
            "100000",
            Some("Finer than the currency's minor unit."),
        ),
        ("100000", "VND", "2700000000", None),
        (
            "100000",
            "VND",
            "2700000000000",
            Some("A coarse rate, as a hyperinflated currency might use."),
        ),
        ("12.34", "EUR", "98765.4321", None),
        (
            "0",
            "USD",
            "105000",
            Some("Zero converts to zero; a service doesn't invoice it."),
        ),
        (
            "5.00",
            "USD",
            "105000.1234567891",
            Some("A rate with 10 decimals: N = 5 x 10^18 fits."),
        ),
        (
            "9",
            "USD",
            "105000.1234567891",
            Some("N = 9 x 10^18, the largest that fits with this rate."),
        ),
        (
            "10",
            "USD",
            "105000.1234567891",
            Some("N = 10^19 doesn't fit: out of range."),
        ),
        (
            "1",
            "USD",
            "105000.12345678901",
            Some("11 decimals in the rate: the rate is out of range."),
        ),
        (
            "0.0000000000001",
            "USD",
            "105000",
            Some("13 decimals in the amount: D = 1.05 x 10^18 fits."),
        ),
        (
            "0.00000000000001",
            "USD",
            "105000",
            Some("14 decimals: D doesn't fit, out of range."),
        ),
        ("21000000", "USD", "1", Some("Exactly 21 million BTC.")),
        (
            "21000000.01",
            "USD",
            "1",
            Some("More than 21 million BTC: out of range."),
        ),
        (
            "92233720368",
            "USD",
            "1",
            Some("N fits but the result is over 21 million BTC."),
        ),
        ("92233720369", "USD", "1", Some("N doesn't fit.")),
    ];
    let comparisons = [
        ("5", "5.00"),
        ("0.999", "1"),
        ("10", "9.99999"),
        ("1.1", "1.09"),
        ("100", "99.9999999999999999"),
        ("0.000000000000000001", "9223372036854775807"),
        ("0", "0.0"),
    ];
    let limits = [
        (
            LimitKind::Min,
            ["1.00", "USD"],
            ["1", "USD"],
            952,
            None,
            Some("Same currency: compared directly, so equal passes."),
        ),
        (
            LimitKind::Min,
            ["1", "USD"],
            ["0.999", "USD"],
            951,
            None,
            None,
        ),
        (
            LimitKind::Max,
            ["5", "USD"],
            ["5.001", "USD"],
            4763,
            None,
            None,
        ),
        (
            LimitKind::Max,
            ["0.00004762", "BTC"],
            ["5.00", "USD"],
            4762,
            None,
            None,
        ),
        (
            LimitKind::Min,
            ["0.00004763", "BTC"],
            ["5.00", "USD"],
            4762,
            None,
            None,
        ),
        (
            LimitKind::Min,
            ["4.50", "EUR"],
            ["5.00", "USD"],
            4762,
            Some("90000"),
            Some("4.50 EUR is 5000 sats."),
        ),
        (
            LimitKind::Max,
            ["4.29", "EUR"],
            ["5.00", "USD"],
            4762,
            Some("90000"),
            Some("4.29 EUR rounds to 4767 sats."),
        ),
        (
            LimitKind::Max,
            ["4.2858", "EUR"],
            ["5.00", "USD"],
            4762,
            Some("90000"),
            Some("4.2858 EUR is exactly 4762 sats: equal passes."),
        ),
        (
            LimitKind::Max,
            ["4.2853", "EUR"],
            ["5.00", "USD"],
            4762,
            Some("90000"),
            Some("4.2853 EUR rounds to 4761 sats."),
        ),
        (
            LimitKind::Min,
            ["20", "USD"],
            ["0.00021", "BTC"],
            21000,
            Some("105000"),
            Some("20 USD is 19048 sats."),
        ),
        (
            LimitKind::Max,
            ["100000000000", "VND"],
            ["5.00", "USD"],
            4762,
            Some("2700000000.5"),
            Some("The limit is out of range: it fails."),
        ),
        (
            LimitKind::Min,
            ["100000000000", "VND"],
            ["5.00", "USD"],
            4762,
            Some("2700000000.5"),
            Some("The limit is out of range: it fails."),
        ),
        (
            LimitKind::Min,
            ["4.50", "EUR"],
            ["5.00", "USD"],
            4762,
            None,
            Some("No rate for EUR: the service fails the limit; a client can't tell."),
        ),
    ];

    let values = values.map(|value| {
        let parsed = Decimal::parse(value);
        let mut case = json!({ "value": value, "outcome": outcome(&parsed) });
        if let Ok(parsed) = parsed {
            case["mantissa"] = json!(parsed.mantissa().to_string());
            case["decimals"] = json!(parsed.decimals());
        }
        case
    });

    let btc = btc.map(|value| {
        let parsed = Sats::parse_btc(value);
        let mut case = json!({ "value": value, "outcome": outcome(&parsed) });
        if let Ok(sats) = parsed {
            case["sats"] = json!(sats.get());
        }
        case
    });

    let denominations = denominations
        .map(|code| json!({ "denomination": code, "valid": Denomination::parse(code).is_ok() }));

    let sats = sats.map(|(amount, code, rate, note)| {
        let currency = Currency::from_code(code).unwrap();
        let parsed = FiatAmount::parse(amount, currency).unwrap();
        let (n, d) = n_and_d(parsed.value(), rate);
        let sats = Rate::parse(rate)
            .ok()
            .and_then(|rate| sats_from_fiat(&parsed, rate));
        let mut case = json!({
            "amount": amount,
            "currency": code,
            "rate": rate,
            "N": n.map(|n| n.to_string()),
            "D": d.map(|d| d.to_string()),
            "sats": sats.map(Sats::get),
        });
        if let Some(note) = note {
            case["note"] = json!(note);
        }
        case
    });

    let comparisons = comparisons.map(|(a, b)| {
        let order = Decimal::parse(a).unwrap().cmp(&Decimal::parse(b).unwrap());
        json!({ "a": a, "b": b, "order": order as i8 })
    });

    let limits = limits.map(|(kind, limit, requested, sats, rate, note)| {
        let passes = Limit {
            kind,
            amount: Amount::parse(limit[0], limit[1]).unwrap(),
            method: None,
        }
        .check(
            &Amount::parse(requested[0], requested[1]).unwrap(),
            Sats::new(sats).unwrap(),
            rate.map(|rate| Rate::parse(rate).unwrap()),
        );
        let kind = match kind {
            LimitKind::Min => "min",
            LimitKind::Max => "max",
        };
        let mut case = json!({
            "kind": kind,
            "limit": limit,
            "requested": requested,
            "sats": sats,
            "rate": rate,
            "passes": passes,
        });
        if let Some(note) = note {
            case["note"] = json!(note);
        }
        case
    });

    check(
        "amounts.json",
        &json!({
            "description": "Amounts, rates, sats from fiat and limits, as in the NIP's Amounts, Limits and Sats from fiat. outcome is ok, invalid or out_of_range. mantissa and decimals are the value with trailing fractional zeros removed. In sats_from_fiat, N and D are null when they don't fit in a signed 64-bit integer, and sats is null when the result is out of range. order is -1, 0 or 1 for a compared with b. A limit's rate is the rate for the limit's own currency; passes is null when that rate is needed but not given.",
            "values": values.to_vec(),
            "btc": btc,
            "denominations": denominations,
            "sats_from_fiat": sats,
            "comparisons": comparisons,
            "limits": limits,
        }),
    );
}

const ENDPOINT_AT: Timestamp = Timestamp::from_secs(1_761_000_000);
const REQUEST_AT: Timestamp = Timestamp::from_secs(1_761_068_700);
const REPLY_AT: Timestamp = Timestamp::from_secs(1_761_068_702);
const RECEIPT_AT: Timestamp = Timestamp::from_secs(1_761_068_760);

struct Cast {
    identity: Keys,
    service: Keys,
    payer: Keys,
    reply: Keys,
}

fn cast() -> Cast {
    Cast {
        identity: test_keys(1),
        service: test_keys(2),
        payer: test_keys(3),
        reply: test_keys(4),
    }
}

fn randomness(seed: u8) -> Randomness {
    Randomness {
        wrap_key: SecretKey::from_slice(&[seed; 32]).unwrap(),
        seal_nonce: [seed ^ 0x01; 32],
        wrap_nonce: [seed ^ 0x02; 32],
        seal_delay: 86_400 + u64::from(seed),
        seal_aux: [seed ^ 0x03; 32],
        wrap_delay: 3_600 + u64::from(seed),
    }
}

fn wrap_aux(seed: u8) -> [u8; 32] {
    [seed ^ 0x04; 32]
}

/// Wraps `rumor` deterministically, in an ephemeral wrap, and describes
/// every layer.
fn wrapped(
    author: &Keys,
    rumor: UnsignedEvent,
    recipient: &Keys,
    now: Timestamp,
    seed: u8,
) -> (Event, Value) {
    wrapped_as(author, rumor, recipient, now, seed, None)
}

/// As [`wrapped`], or in a stored wrap expiring at `expiration`.
fn wrapped_as(
    author: &Keys,
    rumor: UnsignedEvent,
    recipient: &Keys,
    now: Timestamp,
    seed: u8,
    expiration: Option<Timestamp>,
) -> (Event, Value) {
    let r = randomness(seed);
    let unsigned = match expiration {
        None => seal_and_wrap(author, rumor.clone(), recipient.public_key(), now, &r),
        Some(expiration) => seal_and_store(
            author,
            rumor.clone(),
            recipient.public_key(),
            now,
            expiration,
            &r,
        ),
    };
    let wrap = unsigned.unwrap().sign(&wrap_aux(seed));
    let opened = open(recipient, &wrap).unwrap();
    let description = json!({
        "rumor": to_value(opened.rumor.as_json()),
        "seal": to_value(opened.seal.as_json()),
        "wrap": to_value(wrap.as_json()),
        "randomness": {
            "wrap_secret_key": r.wrap_key.to_secret_bytes().to_lower_hex_string(),
            "seal_nonce": r.seal_nonce.to_lower_hex_string(),
            "wrap_nonce": r.wrap_nonce.to_lower_hex_string(),
            "seal_created_at": now.as_secs() - r.seal_delay,
            "wrap_created_at": wrap.created_at.as_secs(),
            "seal_aux": r.seal_aux.to_lower_hex_string(),
            "wrap_aux": wrap_aux(seed).to_lower_hex_string(),
        },
    });
    (wrap, description)
}

fn endpoint(cast: &Cast) -> Endpoint {
    let usd = Currency::from_code("USD").unwrap();
    Endpoint {
        identity: cast.identity.public_key(),
        created_at: ENDPOINT_AT,
        identifier: String::new(),
        service: cast.service.public_key(),
        relays: vec![RelayUrl::parse("wss://relay.example.com").unwrap()],
        methods: vec![Method::Lightning, Method::Ark],
        limits: vec![
            Limit {
                kind: LimitKind::Min,
                amount: Amount::Fiat(FiatAmount::parse("1.00", usd).unwrap()),
                method: None,
            },
            Limit {
                kind: LimitKind::Max,
                amount: Amount::Btc(Sats::new(1_000_000).unwrap()),
                method: Some(Method::Lightning),
            },
        ],
        min_vtxo: Some(Sats::new(1000).unwrap()),
        max_vtxos: Some(5),
        currency: Some(Denomination::Fiat(usd)),
        max_len_message: Some(255),
        max_len_name: Some(25),
        pow: Some(16),
        expiration: Some(ENDPOINT_AT + Duration::from_secs(30 * 86_400)),
        description: "Cheers show up on stream!".to_owned(),
    }
}

fn request(cast: &Cast) -> Request {
    Request {
        payer: cast.payer.public_key(),
        created_at: REQUEST_AT,
        service: cast.service.public_key(),
        endpoint: Coordinate::new(kind::ENDPOINT, cast.identity.public_key()),
        reply_key: cast.reply.public_key(),
        amount: Amount::parse("5.00", "USD").unwrap(),
        name: Some("SuchAndSuch".to_owned()),
        live_event: Some(
            Coordinate::new(kind::LIVE_EVENT, cast.identity.public_key()).identifier("stream-1"),
        ),
        message: "Great stream!".to_owned(),
    }
}

fn invoice() -> Invoice {
    Invoice {
        amount: Sats::new(4762).unwrap(),
        bolt11: Some(Bolt11::parse(&bolt11(Network::Bitcoin, Some(4762), 1)).unwrap()),
        ark: vec![ArkDestination {
            address: "ark1qexampleexampleexampleexample".to_owned(),
            label: Some("Example Ark server".to_owned()),
        }],
        quotes: vec![Quote {
            rate: Rate::parse("105000").unwrap(),
            currency: Currency::from_code("USD").unwrap(),
            timestamp: REQUEST_AT - 10,
            sources: "median:coinbase,kraken,bitstamp".to_owned(),
        }],
        expiration: REPLY_AT + 600,
    }
}

fn outpoint(vout: u32) -> String {
    format!("{}:{vout}", "ab".repeat(32))
}

#[test]
fn events() {
    let cast = cast();
    let keys = json!({
        "identity": cast.identity.secret_key().to_secret_bytes().to_lower_hex_string(),
        "service": cast.service.secret_key().to_secret_bytes().to_lower_hex_string(),
        "payer": cast.payer.secret_key().to_secret_bytes().to_lower_hex_string(),
        "reply": cast.reply.secret_key().to_secret_bytes().to_lower_hex_string(),
    });

    let endpoint = endpoint(&cast);
    let endpoint_event = wrap::sign(&cast.identity, endpoint.to_unsigned(), &[0xe1; 32]);
    assert_eq!(Endpoint::from_event(&endpoint_event), Ok(endpoint.clone()));

    let status = Status::accepting(cast.service.public_key(), REQUEST_AT - 60, REQUEST_AT + 840);
    let status_event = wrap::sign(&cast.service, status.to_unsigned(), &[0xe2; 32]);
    assert_eq!(Status::from_event(&status_event), Ok(status));

    let request = request(&cast);
    let request_rumor = request.to_rumor();
    let request_id = request_rumor.id.unwrap();
    let (request_wrap, request_layers) =
        wrapped(&cast.payer, request_rumor, &cast.service, REQUEST_AT, 0x10);
    let opened = open(&cast.service, &request_wrap).unwrap();
    let received = Request::from_rumor(&opened.rumor).unwrap();
    assert_eq!((received.id, &received.request), (request_id, &request));
    assert_eq!(request.check_endpoint(&endpoint), Ok(()));
    let target = received.reply_target();

    let reply = Reply::invoice(&target, REPLY_AT, invoice());
    let (invoice_wrap, invoice_layers) =
        wrapped(&cast.service, reply.to_rumor(), &cast.reply, REPLY_AT, 0x20);
    let opened = open(&cast.reply, &invoice_wrap).unwrap();
    assert_eq!(
        opened.reply_for(endpoint.service, request_id),
        Ok(reply.clone())
    );
    let crate::reply::ReplyBody::Invoice(sent) = &reply.body else {
        unreachable!()
    };
    assert_eq!(
        sent.problems(REPLY_AT, &request.amount, bitcoin::Network::Bitcoin),
        []
    );

    let error = Reply::error(
        &target,
        REPLY_AT,
        ErrorReply {
            code: ErrorCode::UnsupportedCurrency(vec![
                Denomination::Btc,
                Denomination::parse("USD").unwrap(),
            ]),
            retry_after: None,
            message: "Sorry, I can't price that currency.".to_owned(),
        },
    );
    let (_, error_layers) = wrapped(&cast.service, error.to_rumor(), &cast.reply, REPLY_AT, 0x30);

    let payments = vec![
        Payment::new(Method::Ark, Sats::new(2000).unwrap(), outpoint(0), true),
        Payment::new(Method::Ark, Sats::new(2762).unwrap(), outpoint(1), true),
    ];
    let receipt = Receipt::new(&target, RECEIPT_AT, &payments, ReceiptStatus::Accepted).unwrap();
    let receipt_event = wrap::sign(&cast.service, receipt.to_unsigned(), &[0xe3; 32]);
    let ack = Acknowledgement::with_receipt(&target, RECEIPT_AT, payments, &receipt_event);
    let expiration = RECEIPT_AT + Duration::from_secs(7 * 86_400);
    let (ack_wrap, ack_layers) = wrapped_as(
        &cast.service,
        ack.to_rumor(),
        &cast.reply,
        RECEIPT_AT,
        0x40,
        Some(expiration),
    );
    assert_eq!(ack_wrap.kind, kind::STORED_WRAP);
    let opened = open(&cast.reply, &ack_wrap).unwrap();
    let received = opened
        .acknowledgement_for(endpoint.service, request_id)
        .unwrap();
    assert_eq!(received, ack);
    assert_eq!(received.receipt(), Some(Ok(receipt)));

    check(
        "events.json",
        &json!({
            "description": "One cheer from start to finish. Keys are secret keys in hex. Each wrapped message gives its rumor (with the computed id), seal and wrap (kind 21059, or kind 1059 with an expiration for the acknowledgement), and the random inputs used: the wrap's one-time secret key, the NIP-44 nonces, the seal's and wrap's created_at, and the BIP-340 auxiliary randomness for the seal's and wrap's signatures. The invoice's ark address is a placeholder and isn't a real address.",
            "keys": keys,
            "endpoint": to_value(endpoint_event.as_json()),
            "endpoint_coordinate": format_coordinate(&endpoint.coordinate()),
            "status": to_value(status_event.as_json()),
            "request": { "id": request_id.to_hex(), "layers": request_layers },
            "invoice": invoice_layers,
            "error": error_layers,
            "acknowledgement": { "receipt": to_value(receipt_event.as_json()), "layers": ack_layers },
        }),
    );
}

/// `rumor` with `tags` in place of its own, and its id recomputed.
fn retagged(rumor: &UnsignedEvent, tags: Vec<Vec<&str>>) -> UnsignedEvent {
    let mut rumor = rumor.clone();
    rumor.tags = Tags::from_list(tags.into_iter().map(tag).collect());
    rumor.id = None;
    rumor.ensure_id();
    rumor
}

#[test]
fn invalid() {
    let cast = cast();
    let mut cases = Vec::new();
    let service = cast.service.public_key().to_hex();
    let payer = cast.payer.public_key().to_hex();
    let reply_key = cast.reply.public_key().to_hex();
    let endpoint_a =
        format_coordinate(&Coordinate::new(kind::ENDPOINT, cast.identity.public_key()));

    let request_rumor = request(&cast).to_rumor();
    let request_tags = |amount: &[&str], extra: &[&[&str]], reply: &str| {
        let mut tags = vec![
            vec!["p", service.as_str()],
            vec!["a", endpoint_a.as_str()],
            vec!["reply", reply],
            amount.to_vec(),
        ];
        tags.extend(extra.iter().map(|values| values.to_vec()));
        retagged(&request_rumor, tags)
    };
    let request_cases = [
        (
            "no amount",
            retagged(
                &request_rumor,
                vec![
                    vec!["p", service.as_str()],
                    vec!["a", endpoint_a.as_str()],
                    vec!["reply", reply_key.as_str()],
                ],
            ),
        ),
        (
            "an amount ending in a point",
            request_tags(&["amount", "5.", "USD"], &[], &reply_key),
        ),
        (
            "more than 21 million BTC: reply amount_out_of_range",
            request_tags(&["amount", "21000000.00000001", "BTC"], &[], &reply_key),
        ),
        (
            "a lower-case currency",
            request_tags(&["amount", "5.00", "usd"], &[], &reply_key),
        ),
        (
            "a zero amount",
            request_tags(&["amount", "0.00", "USD"], &[], &reply_key),
        ),
        (
            "two endpoints",
            request_tags(
                &["amount", "5.00", "USD"],
                &[&["a", &endpoint_a]],
                &reply_key,
            ),
        ),
        (
            "two names",
            request_tags(
                &["amount", "5.00", "USD"],
                &[&["name", "a"], &["name", "b"]],
                &reply_key,
            ),
        ),
    ];
    for (description, rumor) in request_cases {
        let error = Request::from_rumor(&rumor).unwrap_err();
        // What the service does: nothing if it can't address a reply.
        let outcome = match (ReplyTarget::from_rumor(&rumor), &error) {
            (Err(_), _) => "ignore",
            (Ok(_), Error::AmountOutOfRange(_)) => "reply_amount_out_of_range",
            (Ok(_), _) => "reply_invalid",
        };
        cases.push(json!({ "description": description, "type": "request_rumor", "event": to_value(rumor.as_json()), "outcome": outcome, "error": error_code(&error) }));
    }

    let request_id = request_rumor.id.unwrap().to_hex();
    let reply_rumor = Reply::invoice(
        &Request::from_rumor(&request_rumor).unwrap().reply_target(),
        REPLY_AT,
        invoice(),
    )
    .to_rumor();
    let reply_tags = |extra: &[&[&str]]| {
        let mut tags = vec![vec!["e", request_id.as_str()], vec!["p", payer.as_str()]];
        tags.extend(extra.iter().map(|values| values.to_vec()));
        retagged(&reply_rumor, tags)
    };
    let reply_cases = [
        (
            "no destination",
            reply_tags(&[
                &["amount", "0.00004762", "BTC"],
                &["expiration", "1761069302"],
            ]),
        ),
        (
            "an amount in USD",
            reply_tags(&[
                &["amount", "5.00", "USD"],
                &["ark", "ark1q"],
                &["expiration", "1761069302"],
            ]),
        ),
        (
            "an unparseable bolt11",
            reply_tags(&[
                &["amount", "0.00004762", "BTC"],
                &["bolt11", "lnbc1nonsense"],
                &["expiration", "1761069302"],
            ]),
        ),
        (
            "no expiration",
            reply_tags(&[&["amount", "0.00004762", "BTC"], &["ark", "ark1q"]]),
        ),
        (
            "pow_required with a malformed pow",
            reply_tags(&[&["error", "pow_required"], &["pow", "twenty"]]),
        ),
        (
            "two quotes in one currency",
            reply_tags(&[
                &["amount", "0.00004762", "BTC"],
                &["ark", "ark1q"],
                &["quote", "105000", "USD", "1761068690", "x"],
                &["quote", "106000", "USD", "1761068690", "x"],
                &["expiration", "1761069302"],
            ]),
        ),
    ];
    for (description, rumor) in reply_cases {
        let error = Reply::from_rumor(&rumor).unwrap_err();
        cases.push(json!({ "description": description, "type": "reply_rumor", "outcome": "reject", "event": to_value(rumor.as_json()), "error": error_code(&error) }));
    }

    let endpoint_unsigned = endpoint(&cast).to_unsigned();
    let signed_endpoint = |tags: &[&[&str]]| {
        let mut unsigned = retagged(
            &endpoint_unsigned,
            tags.iter().map(|values| values.to_vec()).collect(),
        );
        unsigned.id = None;
        wrap::sign(&cast.identity, unsigned, &[0xe1; 32])
    };
    let base: [&[&str]; 4] = [
        &["d", ""],
        &["p", &service, "", "service"],
        &["relay", "wss://relay.example.com"],
        &["method", "ark"],
    ];
    let mut tampered = signed_endpoint(&base);
    tampered.content = "tampered".to_owned();
    let endpoint_cases = [
        (
            "no service-marked p",
            signed_endpoint(&[base[0], &["p", &service], base[2], base[3]]),
        ),
        ("no relay", signed_endpoint(&[base[0], base[1], base[3]])),
        (
            "max_vtxos of 0",
            signed_endpoint(&[base[0], base[1], base[2], base[3], &["max_vtxos", "0"]]),
        ),
        (
            "min_vtxo without a denomination",
            signed_endpoint(&[base[0], base[1], base[2], base[3], &["min_vtxo", "0.00001"]]),
        ),
        ("a bad signature", tampered),
    ];
    for (description, event) in endpoint_cases {
        let error = Endpoint::from_event(&event).unwrap_err();
        cases.push(json!({ "description": description, "type": "endpoint", "outcome": "reject", "event": to_value(event.as_json()), "error": error_code(&error) }));
    }

    let target = Request::from_rumor(&request_rumor).unwrap().reply_target();
    let payments = vec![Payment::new(
        Method::Ark,
        Sats::new(4762).unwrap(),
        outpoint(0),
        true,
    )];
    let receipt_unsigned = Receipt::new(&target, RECEIPT_AT, &payments, ReceiptStatus::Accepted)
        .unwrap()
        .to_unsigned();
    let signed_receipt = |extra: &[&[&str]]| {
        let mut tags = vec![vec!["e", request_id.as_str()], vec!["p", payer.as_str()]];
        tags.extend(extra.iter().map(|values| values.to_vec()));
        let mut unsigned = retagged(&receipt_unsigned, tags);
        unsigned.id = None;
        wrap::sign(&cast.service, unsigned, &[0xe3; 32])
    };
    let receipt_cases = [
        (
            "an unknown status",
            signed_receipt(&[&["total", "0.00004762", "BTC"], &["status", "done"]]),
        ),
        (
            "a total in fiat",
            signed_receipt(&[&["total", "5.00", "USD"], &["status", "accepted"]]),
        ),
        ("no total", signed_receipt(&[&["status", "accepted"]])),
    ];
    for (description, event) in receipt_cases {
        let error = Receipt::from_event(&event).unwrap_err();
        cases.push(json!({ "description": description, "type": "receipt", "outcome": "reject", "event": to_value(event.as_json()), "error": error_code(&error) }));
    }

    let ack_rumor = Acknowledgement::new(
        &target,
        RECEIPT_AT,
        payments,
        Statement::Status(ReceiptStatus::Accepted),
    )
    .to_rumor();
    let outpoint_0 = outpoint(0);
    let ack = |extra: &[&[&str]], content: &str| {
        let mut tags = vec![vec!["e", request_id.as_str()], vec!["p", payer.as_str()]];
        tags.extend(extra.iter().map(|values| values.to_vec()));
        let mut rumor = ack_rumor.clone();
        rumor.content = content.to_owned();
        retagged(&rumor, tags)
    };
    let receipt_json =
        signed_receipt(&[&["total", "0.00004762", "BTC"], &["status", "accepted"]]).as_json();
    let ack_cases = [
        (
            "a payment listed twice",
            ack(
                &[
                    &["payment", "ark", "0.00004762", &outpoint_0, "counted"],
                    &["payment", "ark", "0.00004762", &outpoint_0, "ignored"],
                    &["status", "accepted"],
                ],
                "",
            ),
        ),
        ("no payments", ack(&[&["status", "accepted"]], "")),
        (
            "both a receipt and a status",
            ack(
                &[
                    &["payment", "ark", "0.00004762", &outpoint_0, "counted"],
                    &["status", "accepted"],
                ],
                &receipt_json,
            ),
        ),
        (
            "neither a receipt nor a status",
            ack(
                &[&["payment", "ark", "0.00004762", &outpoint_0, "counted"]],
                "",
            ),
        ),
    ];
    for (description, rumor) in ack_cases {
        let error = Acknowledgement::from_rumor(&rumor).unwrap_err();
        cases.push(json!({ "description": description, "type": "acknowledgement_rumor", "outcome": "reject", "event": to_value(rumor.as_json()), "error": error_code(&error) }));
    }

    // Wraps built by hand around a seal of our choosing, to the service.
    let wrap_seal = |seal: &Event, tags: Vec<Tag>| {
        let r = randomness(0x50);
        let wrap_keys = Keys::new(r.wrap_key.clone());
        let content = wrap::encrypt(
            wrap_keys.secret_key(),
            cast.service.public_key(),
            &seal.as_json(),
            r.wrap_nonce,
        )
        .unwrap();
        let event = UnsignedEvent::new(
            wrap_keys.public_key(),
            REQUEST_AT,
            kind::WRAP,
            tags,
            content,
        );
        wrap::sign(&wrap_keys, event, &wrap_aux(0x50))
    };
    let seal_of = |rumor: &UnsignedEvent, tags: Vec<Tag>| {
        let content = wrap::encrypt(
            cast.payer.secret_key(),
            cast.service.public_key(),
            &rumor.as_json(),
            [0x51; 32],
        )
        .unwrap();
        let seal = UnsignedEvent::new(
            cast.payer.public_key(),
            REQUEST_AT - 3600,
            kind::SEAL,
            tags,
            content,
        );
        wrap::sign(&cast.payer, seal, &[0x52; 32])
    };
    let p_service = || vec![tag(["p", service.as_str()])];
    let mut forged = request_rumor.clone();
    forged.pubkey = cast.identity.public_key();
    forged.id = None;
    forged.ensure_id();
    let mut wrong_id = request_rumor.clone();
    wrong_id.id = Some(EventId::from_byte_array([0; 32]));
    let not_addressed = vec![tag(["p", payer.as_str()])];
    let wrap_cases = [
        (
            "the rumor's pubkey isn't the seal's author",
            wrap_seal(&seal_of(&forged, vec![]), p_service()),
        ),
        (
            "the seal has tags",
            wrap_seal(&seal_of(&request_rumor, p_service()), p_service()),
        ),
        (
            "no p tag names the recipient",
            wrap_seal(&seal_of(&request_rumor, vec![]), not_addressed),
        ),
    ];
    for (description, event) in wrap_cases {
        let error = open(&cast.service, &event).unwrap_err();
        cases.push(json!({ "description": description, "type": "wrap", "recipient": "service", "outcome": "reject", "event": to_value(event.as_json()), "error": error_code(&error) }));
    }
    // Not an error: a rumor with a wrong id field is opened, and its id
    // computed.
    let wrong_id_wrap = wrap_seal(&seal_of(&wrong_id, vec![]), p_service());
    assert_eq!(
        open(&cast.service, &wrong_id_wrap).unwrap().id(),
        request_rumor.id.unwrap()
    );

    check(
        "invalid.json",
        &json!({
            "description": "Events and rumors that must be rejected. outcome is what every implementation does: reject; or, for a request, what the service does: ignore (no reply is possible), reply_invalid or reply_amount_out_of_range. error is the reason this implementation gives. Keys are those in events.json; a wrap's recipient names the key that opens it. error is wrong_kind, bad_signature, decryption, invalid, or missing_tag:, duplicate_tag:, malformed_tag: or amount_out_of_range: followed by the tag name.",
            "cases": cases,
            "wrong_rumor_id": {
                "description": "Valid: the rumor inside carries a wrong id, which the recipient ignores, computing the request id instead.",
                "wrap": to_value(wrong_id_wrap.as_json()),
                "request_id": request_rumor.id.unwrap().to_hex(),
            },
        }),
    );
}
