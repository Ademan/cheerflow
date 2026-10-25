//! Test vectors, in `vectors/*.json`: generated here, and checked against
//! the files on every test run. Set `CHEERFLOW_WRITE_VECTORS=1` to rewrite
//! them after a deliberate change.
//!
//! Every key, nonce and signature's auxiliary randomness is fixed, so the
//! files are reproducible byte for byte.

use std::time::Duration;

use bitcoin::hashes::{Hash, sha256};
use bitcoin::hex::DisplayHex;
use lightning_invoice::Currency as Network;
use nostr::event::{Event, EventId, Tag, Tags, UnsignedEvent};
use nostr::key::{Keys, SecretKey};
use nostr::nips::nip01::Coordinate;
use nostr::types::{RelayUrl, Timestamp};
use serde_json::{Value, json};

use crate::amount::{
    Amount, Denomination, FiatAmount, Limit, LimitKind, ParseError, Rate, Sats, SatsError,
    sats_from_fiat,
};
use crate::currency::Currency;
use crate::endpoint::Endpoint;
use crate::error::Error;
use crate::kind;
use crate::method::Method;
use crate::receipt::{Payment, Receipt, ReceiptStatus, receipt_rumor};
use crate::reply::tests::bolt11;
use crate::reply::{ArkDestination, Bolt11, ErrorCode, ErrorReply, Invoice, Quote, Reply};
use crate::request::Request;
use crate::status::Status;
use crate::tags::{format_coordinate, tag};
use crate::test_keys;
use crate::wrap::{self, Randomness, open, seal_and_wrap};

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
        Error::UnknownCurrency => "unknown_currency".to_owned(),
        Error::Invalid(_) => "invalid".to_owned(),
    }
}

fn parse_error_code(error: ParseError) -> &'static str {
    match error {
        ParseError::Malformed => "malformed",
        ParseError::UnknownCurrency => "unknown_currency",
        ParseError::OutOfRange => "out_of_range",
    }
}

#[test]
fn amounts() {
    let amounts = [
        ("5.00", "USD"),
        ("0.00", "USD"),
        ("500", "JPY"),
        ("1.234", "KWD"),
        ("0.0001", "CLF"),
        ("0.00021000", "BTC"),
        ("21000000.00000000", "BTC"),
        (".50", "USD"),
        ("5.", "USD"),
        ("05.00", "USD"),
        ("5,00", "USD"),
        ("5.0", "USD"),
        ("5.000", "USD"),
        ("+5.00", "USD"),
        ("-5.00", "USD"),
        ("5e0", "USD"),
        ("1,000.00", "USD"),
        (" 5.00", "USD"),
        ("500.0", "JPY"),
        ("0.0002100", "BTC"),
        ("1", "BTC"),
        ("21000000.00000001", "BTC"),
        ("5.00", "usd"),
        ("5.00", "US"),
        ("5.00", "ABC"),
        ("5.00", "XAU"),
        ("5.00", "XBT"),
        ("garbage", "ABC"),
    ]
    .map(|(value, denomination)| {
        let mut case = json!({ "value": value, "denomination": denomination });
        match Amount::parse(value, denomination) {
            Ok(Amount::Btc(sats)) => case["minor_units"] = json!(sats.get().to_string()),
            Ok(Amount::Fiat(fiat)) => case["minor_units"] = json!(fiat.minor().to_string()),
            Err(error) => case["error"] = json!(parse_error_code(error)),
        }
        case
    });

    let rates = [
        "105000",
        "105000.00",
        "65432.1",
        "0.00000001",
        "0.5",
        "0",
        "0.00",
        "1.000000001",
        "01",
        ".5",
        "1.",
        "-1",
    ]
    .map(|rate| match Rate::parse(rate) {
        Ok(parsed) => json!({ "rate": rate, "scaled": parsed.scaled().to_string() }),
        Err(error) => json!({ "rate": rate, "error": parse_error_code(error) }),
    });

    let sats = [
        ("5.00", "USD", "105000"),
        ("500", "JPY", "15000000"),
        ("1.000", "KWD", "30000"),
        ("1.00", "USD", "1"),
        ("0.01", "USD", "2000000"),
        ("0.01", "USD", "2000000.00000001"),
        ("0.00", "USD", "105000"),
        ("21000000.00", "USD", "1"),
        ("21000000.01", "USD", "1"),
        ("12.34", "EUR", "98765.4321"),
    ]
    .map(|(value, code, rate)| {
        let currency = Currency::from_code(code).unwrap();
        let amount = FiatAmount::parse(value, currency).unwrap();
        let mut case = json!({ "amount": value, "currency": code, "rate": rate });
        match sats_from_fiat(&amount, Rate::parse(rate).unwrap()) {
            Ok(sats) => case["sats"] = json!(sats.get()),
            Err(SatsError::Zero) => case["error"] = json!("zero"),
            Err(SatsError::TooLarge) => case["error"] = json!("too_large"),
        }
        case
    });

    let limits = [
        (["min", "1.00", "USD"], ["5.00", "USD"], 4762, None),
        (["min", "5.01", "USD"], ["5.00", "USD"], 4762, None),
        (
            ["max", "0.01000000", "BTC"],
            ["5.00", "USD"],
            1_000_000,
            None,
        ),
        (
            ["max", "0.01000000", "BTC"],
            ["5.00", "USD"],
            1_000_001,
            None,
        ),
        (["min", "1.00", "EUR"], ["5.00", "USD"], 4762, Some("21000")),
        (
            ["min", "1.00", "EUR"],
            ["5.00", "USD"],
            4762,
            Some("20999.5"),
        ),
        (["min", "1.00", "EUR"], ["5.00", "USD"], 4762, None),
        (
            ["min", "1.00", "USD"],
            ["0.00001000", "BTC"],
            1000,
            Some("100000"),
        ),
        (
            ["min", "1.00", "USD"],
            ["0.00000999", "BTC"],
            999,
            Some("100000"),
        ),
        (
            ["max", "1.00", "USD"],
            ["0.00001000", "BTC"],
            1000,
            Some("100000"),
        ),
        (
            ["max", "1.00", "USD"],
            ["0.00001001", "BTC"],
            1001,
            Some("100000"),
        ),
    ]
    .map(|(limit, requested, sats, rate)| {
        let kind = if limit[0] == "min" {
            LimitKind::Min
        } else {
            LimitKind::Max
        };
        let checked = Limit {
            kind,
            amount: Amount::parse(limit[1], limit[2]).unwrap(),
            method: None,
        }
        .check(
            &Amount::parse(requested[0], requested[1]).unwrap(),
            Sats::new(sats).unwrap(),
            rate.map(|rate| Rate::parse(rate).unwrap()),
        );
        json!({
            "limit": limit,
            "requested": requested,
            "sats": sats,
            "rate": rate,
            "passes": checked,
        })
    });

    check(
        "amounts.json",
        &json!({
            "description": "Amount spellings, rates, sats from fiat and limit checks. minor_units, scaled rates and sats are decimal strings or numbers. A limit's rate is the rate for the limit's own currency; passes is null when that rate is needed but not given.",
            "amounts": amounts,
            "rates": rates,
            "sats_from_fiat": sats,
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
    }
}

fn wrap_aux(seed: u8) -> [u8; 32] {
    [seed ^ 0x04; 32]
}

/// Wraps `rumor` deterministically and describes every layer.
fn wrapped(
    author: &Keys,
    rumor: UnsignedEvent,
    recipient: &Keys,
    now: Timestamp,
    seed: u8,
) -> (Event, Value) {
    let r = randomness(seed);
    let wrap = seal_and_wrap(author, rumor.clone(), &recipient.public_key(), now, &r)
        .unwrap()
        .sign(&wrap_aux(seed));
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
                amount: Amount::Fiat(FiatAmount::new(usd, 100)),
                method: None,
            },
            Limit {
                kind: LimitKind::Max,
                amount: Amount::Btc(Sats::new(1_000_000).unwrap()),
                method: Some(Method::Lightning),
            },
        ],
        currency: Some(usd),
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
        quote: Some(Quote {
            rate: Rate::parse("105000").unwrap(),
            currency: Currency::from_code("USD").unwrap(),
            timestamp: REQUEST_AT - 10,
            sources: "median:coinbase,kraken,bitstamp".to_owned(),
        }),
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

    let live = Coordinate::new(kind::LIVE_EVENT, cast.identity.public_key()).identifier("stream-1");
    let status = Status::accepting(
        cast.service.public_key(),
        REQUEST_AT - 60,
        vec![live],
        REQUEST_AT + 840,
    );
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
        opened.reply_for(&endpoint.service, &request_id),
        Ok(reply.clone())
    );
    let crate::reply::ReplyBody::Invoice(sent) = &reply.body else {
        unreachable!()
    };
    assert_eq!(sent.problems(REPLY_AT, &request.amount), []);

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
    let receipt =
        Receipt::new(&target, RECEIPT_AT, payments, None, ReceiptStatus::Accepted).unwrap();
    let receipt_event = wrap::sign(&cast.service, receipt.to_unsigned(), &[0xe3; 32]);
    let (receipt_wrap, receipt_layers) = wrapped(
        &cast.service,
        receipt_rumor(&receipt_event),
        &cast.reply,
        RECEIPT_AT,
        0x40,
    );
    let opened = open(&cast.reply, &receipt_wrap).unwrap();
    assert_eq!(
        opened.receipt_for(&endpoint.service, &request_id),
        Ok(receipt)
    );

    check(
        "events.json",
        &json!({
            "description": "One cheer from start to finish. Keys are secret keys in hex. Each wrapped message gives its rumor (with the computed id), seal and kind-21059 wrap, and the random inputs used: the wrap's one-time secret key, the NIP-44 nonces, the seal's created_at, and the BIP-340 auxiliary randomness for the seal's and wrap's signatures. The invoice's ark address is a placeholder and isn't a real address.",
            "keys": keys,
            "endpoint": to_value(endpoint_event.as_json()),
            "endpoint_coordinate": format_coordinate(&endpoint.coordinate()),
            "status": to_value(status_event.as_json()),
            "request": { "id": request_id.to_hex(), "layers": request_layers },
            "invoice": invoice_layers,
            "error": error_layers,
            "receipt": { "event": to_value(receipt_event.as_json()), "layers": receipt_layers },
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
            "the reply key is the payer key",
            request_tags(&["amount", "5.00", "USD"], &[], &payer),
        ),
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
            "a USD amount with no decimals",
            request_tags(&["amount", "5", "USD"], &[], &reply_key),
        ),
        (
            "an unknown currency: reply unsupported_currency",
            request_tags(&["amount", "5.00", "ABC"], &[], &reply_key),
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
        cases.push(json!({ "description": description, "type": "request_rumor", "event": to_value(rumor.as_json()), "error": error_code(&error) }));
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
            "pow_required without pow",
            reply_tags(&[&["error", "pow_required"]]),
        ),
        (
            "unsupported_currency without currency",
            reply_tags(&[&["error", "unsupported_currency"]]),
        ),
    ];
    for (description, rumor) in reply_cases {
        let error = Reply::from_rumor(&rumor).unwrap_err();
        cases.push(json!({ "description": description, "type": "reply_rumor", "event": to_value(rumor.as_json()), "error": error_code(&error) }));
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
        (
            "two min tags for one denomination and method",
            signed_endpoint(&[
                base[0],
                base[1],
                base[2],
                base[3],
                &["min", "1.00", "USD"],
                &["min", "2.00", "USD"],
            ]),
        ),
        ("no relay", signed_endpoint(&[base[0], base[1], base[3]])),
        ("a bad signature", tampered),
    ];
    for (description, event) in endpoint_cases {
        let error = Endpoint::from_event(&event).unwrap_err();
        cases.push(json!({ "description": description, "type": "endpoint", "event": to_value(event.as_json()), "error": error_code(&error) }));
    }

    let receipt_unsigned = Receipt::new(
        &Request::from_rumor(&request_rumor).unwrap().reply_target(),
        RECEIPT_AT,
        vec![Payment::new(
            Method::Ark,
            Sats::new(4762).unwrap(),
            outpoint(0),
            true,
        )],
        None,
        ReceiptStatus::Accepted,
    )
    .unwrap()
    .to_unsigned();
    let outpoint_0 = outpoint(0);
    let hash = sha256::Hash::hash(&[1; 32]).to_string();
    let signed_receipt = |extra: &[&[&str]]| {
        let mut tags = vec![vec!["e", request_id.as_str()], vec!["p", payer.as_str()]];
        tags.extend(extra.iter().map(|values| values.to_vec()));
        let mut unsigned = retagged(&receipt_unsigned, tags);
        unsigned.id = None;
        wrap::sign(&cast.service, unsigned, &[0xe3; 32])
    };
    let wrong_preimage = [2; 32].to_lower_hex_string();
    let receipt_cases = [
        (
            "a total that isn't the counted sum",
            signed_receipt(&[
                &["payment", "ark", "0.00004762", &outpoint_0, "counted"],
                &["total", "0.00004000", "BTC"],
                &["status", "accepted"],
            ]),
        ),
        (
            "a payment listed twice",
            signed_receipt(&[
                &["payment", "ark", "0.00004762", &outpoint_0, "counted"],
                &["payment", "ark", "0.00004762", &outpoint_0, "ignored"],
                &["total", "0.00004762", "BTC"],
                &["status", "accepted"],
            ]),
        ),
        (
            "a preimage matching no payment",
            signed_receipt(&[
                &["payment", "lightning", "0.00004762", &hash, "counted"],
                &["total", "0.00004762", "BTC"],
                &["preimage", &wrong_preimage],
                &["status", "accepted"],
            ]),
        ),
        (
            "an unknown status",
            signed_receipt(&[
                &["payment", "ark", "0.00004762", &outpoint_0, "counted"],
                &["total", "0.00004762", "BTC"],
                &["status", "done"],
            ]),
        ),
    ];
    for (description, event) in receipt_cases {
        let error = Receipt::from_event(&event).unwrap_err();
        cases.push(json!({ "description": description, "type": "receipt", "event": to_value(event.as_json()), "error": error_code(&error) }));
    }

    // Wraps built by hand around a seal of our choosing, to the service.
    let wrap_seal = |seal: &Event, tags: Vec<Tag>| {
        let r = randomness(0x50);
        let wrap_keys = Keys::new(r.wrap_key.clone());
        let content = wrap::encrypt(
            wrap_keys.secret_key(),
            &cast.service.public_key(),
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
            &cast.service.public_key(),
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
    let mut two_p = p_service();
    two_p.push(tag(["p", payer.as_str()]));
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
            "two p tags on the wrap",
            wrap_seal(&seal_of(&request_rumor, vec![]), two_p),
        ),
    ];
    for (description, event) in wrap_cases {
        let error = open(&cast.service, &event).unwrap_err();
        cases.push(json!({ "description": description, "type": "wrap", "recipient": "service", "event": to_value(event.as_json()), "error": error_code(&error) }));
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
            "description": "Events and rumors that must be rejected, with the reason this implementation gives. Keys are those in events.json; a wrap's recipient names the key that opens it. error is wrong_kind, bad_signature, decryption, unknown_currency, invalid, or missing_tag:, duplicate_tag: or malformed_tag: followed by the tag name.",
            "cases": cases,
            "wrong_rumor_id": {
                "description": "Valid: the rumor inside carries a wrong id, which the recipient ignores, computing the request id instead.",
                "wrap": to_value(wrong_id_wrap.as_json()),
                "request_id": request_rumor.id.unwrap().to_hex(),
            },
        }),
    );
}
