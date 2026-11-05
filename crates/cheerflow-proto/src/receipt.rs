//! Payment acknowledgements (`kind:2845`) and cheer receipts (`kind:2844`).
//!
//! An acknowledgement is an unsigned rumor from the service key to the
//! reply key, listing every payment received for a request so far. It
//! carries either a receipt, as its `content`, or the request's status. A
//! receipt is an event signed by the service key stating only the
//! request's counted total and status, for the payer to show to others.

use std::collections::BTreeSet;

use nostr::event::{Event, EventId, UnsignedEvent};
use nostr::key::PublicKey;
use nostr::types::Timestamp;

use crate::amount::{Amount, Sats};
use crate::error::Error;
use crate::kind;
use crate::method::Method;
use crate::request::ReplyTarget;
use crate::tags::{TagList, Values, is_lower_hex, tag};
use crate::wrap::Opened;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReceiptStatus {
    /// Credited, and the cheer will be delivered. Final.
    Accepted,
    /// Received, but the total doesn't yet meet the service's minimum.
    BelowMin,
}

impl ReceiptStatus {
    fn name(self) -> &'static str {
        match self {
            ReceiptStatus::Accepted => "accepted",
            ReceiptStatus::BelowMin => "below_min",
        }
    }

    fn parse(values: Values<'_>) -> Result<ReceiptStatus, Error> {
        match values.get(1)? {
            "accepted" => Ok(ReceiptStatus::Accepted),
            "below_min" => Ok(ReceiptStatus::BelowMin),
            _ => Err(values.malformed()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Payment {
    /// The method's name; see [`Payment::method`].
    pub method_name: String,
    pub amount: Sats,
    /// The payment hash (hex) for Lightning, `<txid>:<vout>` for Ark.
    pub id: String,
    /// Counted toward the total, or received but ignored.
    pub counted: bool,
}

impl Payment {
    pub fn new(method: Method, amount: Sats, id: String, counted: bool) -> Payment {
        Payment {
            method_name: method.name().to_owned(),
            amount,
            id,
            counted,
        }
    }

    /// `None` for a method this crate doesn't know.
    pub fn method(&self) -> Option<Method> {
        Method::from_name(&self.method_name)
    }
}

/// A signed cheer receipt: the service's statement of a request's counted
/// total and status. It says nothing about the payments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    /// The service key: the receipt's author.
    pub service: PublicKey,
    pub created_at: Timestamp,
    /// The request id (`e`).
    pub request: EventId,
    /// The payer key (`p`).
    pub payer: PublicKey,
    /// The sum of the counted payments.
    pub total: Sats,
    pub status: ReceiptStatus,
}

impl Receipt {
    /// A receipt for `payments`, with their counted sum as its total, as
    /// the NIP requires. `None` if the total is more than 21 million BTC.
    pub fn new(
        target: &ReplyTarget,
        created_at: Timestamp,
        payments: &[Payment],
        status: ReceiptStatus,
    ) -> Option<Receipt> {
        Some(Receipt {
            service: target.service,
            created_at,
            request: target.request,
            payer: target.payer,
            total: counted_total(payments)?,
            status,
        })
    }

    /// Parses and verifies a signed receipt. Doesn't compare it with any
    /// acknowledgement: a receipt that verifies stands as the service's
    /// statement either way (see [`latest`]).
    pub fn from_event(event: &Event) -> Result<Receipt, Error> {
        if event.kind != kind::RECEIPT {
            return Err(Error::WrongKind(event.kind.as_u16()));
        }
        event.verify().map_err(|_| Error::BadSignature)?;
        let tags = TagList::new(&event.tags);
        let request = tags.one("e")?.event_id(1)?;
        let payer = tags.one("p")?.public_key(1)?;
        let total = tags.one("total")?;
        if total.get(2)? != "BTC" {
            return Err(total.malformed());
        }
        let Amount::Btc(total) = total.amount(1)? else {
            unreachable!("checked for BTC")
        };
        let status = ReceiptStatus::parse(tags.one("status")?)?;
        Ok(Receipt {
            service: event.pubkey,
            created_at: event.created_at,
            request,
            payer,
            total,
            status,
        })
    }

    /// The event to sign with the service key.
    pub fn to_unsigned(&self) -> UnsignedEvent {
        let tags = vec![
            tag(["e", &self.request.to_hex()]),
            tag(["p", &self.payer.to_hex()]),
            tag(["total", &self.total.to_btc_string(), "BTC"]),
            tag(["status", self.status.name()]),
        ];
        UnsignedEvent::new(self.service, self.created_at, kind::RECEIPT, tags, "")
    }
}

/// What an acknowledgement says about the request's status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Statement {
    /// A signed receipt, as JSON, not yet verified: see
    /// [`Acknowledgement::receipt`].
    Receipt(String),
    /// No receipt: the request's status, in a `status` tag.
    Status(ReceiptStatus),
}

/// A payment acknowledgement: the rumor listing every payment received for
/// a request so far.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Acknowledgement {
    /// The service key: the rumor's author, which is the seal's.
    pub service: PublicKey,
    pub created_at: Timestamp,
    /// The request id (`e`).
    pub request: EventId,
    /// The payer key (`p`).
    pub payer: PublicKey,
    /// Every payment received for the request so far.
    pub payments: Vec<Payment>,
    pub statement: Statement,
}

impl Acknowledgement {
    pub fn new(
        target: &ReplyTarget,
        created_at: Timestamp,
        payments: Vec<Payment>,
        statement: Statement,
    ) -> Acknowledgement {
        Acknowledgement {
            service: target.service,
            created_at,
            request: target.request,
            payer: target.payer,
            payments,
            statement,
        }
    }

    /// An acknowledgement carrying `receipt`, a signed receipt.
    pub fn with_receipt(
        target: &ReplyTarget,
        created_at: Timestamp,
        payments: Vec<Payment>,
        receipt: &Event,
    ) -> Acknowledgement {
        let statement = Statement::Receipt(receipt.as_json());
        Acknowledgement::new(target, created_at, payments, statement)
    }

    /// Parses an acknowledgement rumor. The receipt it may carry isn't
    /// checked here: see [`Acknowledgement::receipt`].
    pub fn from_rumor(rumor: &UnsignedEvent) -> Result<Acknowledgement, Error> {
        if rumor.kind != kind::ACKNOWLEDGEMENT {
            return Err(Error::WrongKind(rumor.kind.as_u16()));
        }
        let tags = TagList::new(&rumor.tags);
        let request = tags.one("e")?.event_id(1)?;
        let payer = tags.one("p")?.public_key(1)?;

        let payments = tags
            .all("payment")
            .map(parse_payment)
            .collect::<Result<Vec<_>, _>>()?;
        if payments.is_empty() {
            return Err(Error::MissingTag("payment"));
        }
        let mut ids = BTreeSet::new();
        for payment in &payments {
            if !ids.insert(payment.id.as_str()) {
                return Err(Error::Invalid("a payment is listed twice"));
            }
        }
        if counted_total(&payments).is_none() {
            return Err(Error::AmountOutOfRange("payment"));
        }

        let status = tags.optional("status")?.map(ReceiptStatus::parse);
        let statement = match (status, rumor.content.is_empty()) {
            (Some(status), true) => Statement::Status(status?),
            (None, false) => Statement::Receipt(rumor.content.clone()),
            (Some(_), false) => {
                return Err(Error::Invalid(
                    "an acknowledgement with a receipt carries a status",
                ));
            }
            (None, true) => return Err(Error::MissingTag("status")),
        };

        Ok(Acknowledgement {
            service: rumor.pubkey,
            created_at: rumor.created_at,
            request,
            payer,
            payments,
            statement,
        })
    }

    /// The rumor, with its id, to seal with the service key.
    pub fn to_rumor(&self) -> UnsignedEvent {
        let mut tags = vec![
            tag(["e", &self.request.to_hex()]),
            tag(["p", &self.payer.to_hex()]),
        ];
        for payment in &self.payments {
            let counted = if payment.counted {
                "counted"
            } else {
                "ignored"
            };
            tags.push(tag([
                "payment",
                &payment.method_name,
                &payment.amount.to_btc_string(),
                &payment.id,
                counted,
            ]));
        }
        let content = match &self.statement {
            Statement::Receipt(json) => json.clone(),
            Statement::Status(status) => {
                tags.push(tag(["status", status.name()]));
                String::new()
            }
        };
        let mut rumor = UnsignedEvent::new(
            self.service,
            self.created_at,
            kind::ACKNOWLEDGEMENT,
            tags,
            content,
        );
        rumor.ensure_id();
        rumor
    }

    /// The sum of the counted payments.
    pub fn total(&self) -> Sats {
        counted_total(&self.payments).expect("checked when parsed or built")
    }

    /// The receipt this acknowledgement carries, verified: a signed
    /// `kind:2844` by the acknowledgement's author, for its request. `None`
    /// if it carries a status instead. Doesn't compare the receipt's total
    /// with the payments (see [`latest`]).
    pub fn receipt(&self) -> Option<Result<Receipt, Error>> {
        let Statement::Receipt(json) = &self.statement else {
            return None;
        };
        let check = || {
            let event =
                Event::from_json(json).map_err(|_| Error::Invalid("the receipt isn't an event"))?;
            let receipt = Receipt::from_event(&event)?;
            if receipt.service != self.service {
                return Err(Error::Invalid(
                    "the receipt isn't signed by the seal's author",
                ));
            }
            if receipt.request != self.request {
                return Err(Error::Invalid("a receipt for another request"));
            }
            Ok(receipt)
        };
        Some(check())
    }

    /// Checks that `self` can follow `earlier`, an acknowledgement for the
    /// same request listing no more payments: it lists every payment
    /// `earlier` does, unchanged.
    pub fn follows(&self, earlier: &Acknowledgement) -> Result<(), Error> {
        if (self.service, self.request, self.payer)
            != (earlier.service, earlier.request, earlier.payer)
        {
            return Err(Error::Invalid("acknowledgements for different requests"));
        }
        let payments: BTreeSet<&Payment> = self.payments.iter().collect();
        if !earlier
            .payments
            .iter()
            .all(|payment| payments.contains(payment))
        {
            return Err(Error::Invalid(
                "a later acknowledgement drops or changes a payment",
            ));
        }
        Ok(())
    }
}

/// What a client makes of the acknowledgements for one request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Latest<'a> {
    /// The one listing the most payments (the newest, of those listing
    /// equally many): the payments to show.
    pub acknowledgement: &'a Acknowledgement,
    /// The receipt most useful as evidence, among those that verify:
    /// accepted over not, then the highest total, then the newest.
    pub receipt: Option<Receipt>,
    /// `accepted` if any verified receipt or acknowledgement says so, since
    /// `accepted` is final; otherwise the status of the acknowledgement
    /// listing the most payments that states one. `None` if none does.
    pub status: Option<ReceiptStatus>,
    /// Everything wrong with the set: receipts that don't verify, a total
    /// that isn't the counted sum of its acknowledgement, payments dropped
    /// or changed, and statuses that go back from `accepted`. Receipts that
    /// verify are kept regardless: they're the service's signed statements,
    /// and a contradiction is evidence too.
    pub problems: Vec<Error>,
}

/// Summarises the acknowledgements for one request (see [`Latest`]). The
/// result doesn't depend on the order of `acknowledgements`. `None` for
/// none.
pub fn latest(acknowledgements: &[Acknowledgement]) -> Option<Latest<'_>> {
    let mut sorted: Vec<&Acknowledgement> = acknowledgements.iter().collect();
    sorted.sort_by_key(|ack| (ack.payments.len(), ack.created_at, ack.to_rumor().id));
    let mut problems: Vec<Error> = sorted
        .windows(2)
        .filter_map(|pair| pair[1].follows(pair[0]).err())
        .collect();

    // Each acknowledgement's status: its receipt's, if that verifies, or
    // its own.
    let mut receipts = Vec::new();
    let mut statuses = Vec::new();
    for ack in &sorted {
        match ack.receipt() {
            Some(Ok(receipt)) => {
                if receipt.total != ack.total() {
                    problems.push(Error::Invalid(
                        "a receipt's total isn't the sum of the counted payments",
                    ));
                }
                statuses.push(receipt.status);
                receipts.push(receipt);
            }
            Some(Err(error)) => problems.push(error),
            None => {
                if let Statement::Status(status) = ack.statement {
                    statuses.push(status);
                }
            }
        }
    }
    if statuses
        .iter()
        .skip_while(|&&status| status != ReceiptStatus::Accepted)
        .any(|&status| status != ReceiptStatus::Accepted)
    {
        problems.push(Error::Invalid(
            "a status after an accepted one isn't accepted",
        ));
    }
    let status = if statuses.contains(&ReceiptStatus::Accepted) {
        Some(ReceiptStatus::Accepted)
    } else {
        statuses.last().copied()
    };
    let receipt = receipts.into_iter().max_by_key(|receipt| {
        (
            receipt.status == ReceiptStatus::Accepted,
            receipt.total,
            receipt.created_at,
        )
    });

    Some(Latest {
        acknowledgement: sorted.last()?,
        receipt,
        status,
        problems,
    })
}

impl Opened {
    /// The client's checks on an acknowledgement: the reply checks (sealed
    /// by `service`, for `request`) and a well-formed `kind:2845`. The
    /// receipt it may carry is checked by [`Acknowledgement::receipt`].
    pub fn acknowledgement_for(
        &self,
        service: PublicKey,
        request: EventId,
    ) -> Result<Acknowledgement, Error> {
        if self.author != service {
            return Err(Error::Invalid("not sealed by the endpoint's service key"));
        }
        let ack = Acknowledgement::from_rumor(&self.rumor)?;
        if ack.request != request {
            return Err(Error::Invalid("an acknowledgement for another request"));
        }
        Ok(ack)
    }
}

fn counted_total(payments: &[Payment]) -> Option<Sats> {
    payments
        .iter()
        .filter(|payment| payment.counted)
        .try_fold(Sats::ZERO, |total, payment| {
            total.checked_add(payment.amount)
        })
}

fn parse_payment(values: Values<'_>) -> Result<Payment, Error> {
    let method_name = values.get(1)?.to_owned();
    let amount = Sats::parse_btc(values.get(2)?).map_err(|_| values.malformed())?;
    if amount == Sats::ZERO {
        return Err(Error::Invalid("a payment of zero"));
    }
    let id = values.get(3)?.to_owned();
    let id_ok = match Method::from_name(&method_name) {
        Some(Method::Lightning) => is_lower_hex(&id, 64),
        Some(Method::Ark) => id.split_once(':').is_some_and(|(txid, vout)| {
            is_lower_hex(txid, 64)
                && !vout.is_empty()
                && vout.bytes().all(|b| b.is_ascii_digit())
                && (vout == "0" || !vout.starts_with('0'))
                && vout.parse::<u32>().is_ok()
        }),
        None => !id.is_empty(),
    };
    if !id_ok {
        return Err(values.malformed());
    }
    let counted = match values.get(4)? {
        "counted" => true,
        "ignored" => false,
        _ => return Err(values.malformed()),
    };
    Ok(Payment {
        method_name,
        amount,
        id,
        counted,
    })
}

#[cfg(test)]
mod tests {
    use bitcoin::hashes::{Hash, sha256};
    use nostr::event::{SignEvent, Tags};

    use super::*;
    use crate::test_keys;
    use crate::wrap::{Randomness, open, seal_and_wrap};

    const NOW: Timestamp = Timestamp::from_secs(1_761_069_000);

    fn target() -> ReplyTarget {
        ReplyTarget {
            request: EventId::from_byte_array([7; 32]),
            payer: test_keys(3).public_key(),
            reply_key: test_keys(4).public_key(),
            service: test_keys(2).public_key(),
        }
    }

    fn sats(n: u64) -> Sats {
        Sats::new(n).unwrap()
    }

    fn ark(n: u8, amount: u64, counted: bool) -> Payment {
        Payment::new(
            Method::Ark,
            sats(amount),
            format!("{}:{n}", "ab".repeat(32)),
            counted,
        )
    }

    fn lightning(amount: u64) -> Payment {
        let hash = sha256::Hash::hash(&[1; 32]).to_string();
        Payment::new(Method::Lightning, sats(amount), hash, true)
    }

    fn receipt(payments: &[Payment], status: ReceiptStatus) -> Receipt {
        Receipt::new(&target(), NOW, payments, status).unwrap()
    }

    fn signed(receipt: &Receipt) -> Event {
        test_keys(2).sign_event(receipt.to_unsigned()).unwrap()
    }

    /// An acknowledgement of `payments` carrying a signed receipt of them.
    fn with_receipt(payments: Vec<Payment>, status: ReceiptStatus) -> Acknowledgement {
        let event = signed(&receipt(&payments, status));
        Acknowledgement::with_receipt(&target(), NOW, payments, &event)
    }

    fn with_status(payments: Vec<Payment>, status: ReceiptStatus) -> Acknowledgement {
        Acknowledgement::new(&target(), NOW, payments, Statement::Status(status))
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    fn tag_names(tags: &Tags) -> Vec<String> {
        tags.iter().map(|t| t.as_slice()[0].clone()).collect()
    }

    #[test]
    fn receipts_round_trip() {
        let receipts = [
            receipt(
                &[ark(0, 2000, true), ark(1, 2762, true)],
                ReceiptStatus::Accepted,
            ),
            receipt(&[ark(0, 100, false)], ReceiptStatus::BelowMin),
            receipt(&[lightning(4762)], ReceiptStatus::Accepted),
        ];
        for receipt in receipts {
            let event = signed(&receipt);
            assert_eq!(tag_names(&event.tags), ["e", "p", "total", "status"]);
            assert_eq!(Receipt::from_event(&event), Ok(receipt));
        }
        assert_eq!(
            receipt(&[ark(0, 100, false)], ReceiptStatus::BelowMin).total,
            Sats::ZERO
        );
    }

    #[test]
    fn acknowledgements_round_trip() {
        let acks = [
            with_receipt(
                vec![ark(0, 2000, true), ark(1, 2762, true)],
                ReceiptStatus::Accepted,
            ),
            with_status(vec![ark(0, 100, false)], ReceiptStatus::BelowMin),
            with_status(vec![lightning(4762)], ReceiptStatus::Accepted),
        ];
        for ack in acks {
            let rumor = ack.to_rumor();
            assert_eq!(rumor.kind, kind::ACKNOWLEDGEMENT);
            assert_eq!(Acknowledgement::from_rumor(&rumor), Ok(ack));
        }
        // With a receipt, no status tag.
        let ack = with_receipt(vec![ark(0, 2000, true)], ReceiptStatus::BelowMin);
        assert_eq!(tag_names(&ack.to_rumor().tags), ["e", "p", "payment"]);
        assert_eq!(ack.total(), sats(2000));
        assert_eq!(ack.receipt().unwrap().unwrap().total, sats(2000));
        let plain = with_status(vec![ark(0, 2000, true)], ReceiptStatus::BelowMin);
        assert_eq!(
            tag_names(&plain.to_rumor().tags),
            ["e", "p", "payment", "status"]
        );
        assert_eq!(plain.receipt(), None);
    }

    #[test]
    fn receipt_rules() {
        let target = target();
        let base = || {
            vec![
                strings(&["e", &target.request.to_hex()]),
                strings(&["p", &target.payer.to_hex()]),
                strings(&["total", "0.00002000", "BTC"]),
                strings(&["status", "accepted"]),
            ]
        };
        let parse = |tags: Vec<Vec<String>>| {
            let mut unsigned = receipt(&[], ReceiptStatus::Accepted).to_unsigned();
            unsigned.tags = Tags::from_list(tags.into_iter().map(tag).collect());
            Receipt::from_event(&test_keys(2).sign_event(unsigned).unwrap())
        };
        assert!(parse(base()).is_ok());
        let replace = |index: usize, values: &[&str]| {
            let mut tags = base();
            tags[index] = strings(values);
            parse(tags)
        };
        assert_eq!(
            replace(2, &["total", "2000", "USD"]),
            Err(Error::MalformedTag("total"))
        );
        assert_eq!(
            replace(3, &["status", "done"]),
            Err(Error::MalformedTag("status"))
        );
        let mut tags = base();
        tags.remove(2);
        assert_eq!(parse(tags), Err(Error::MissingTag("total")));
        // `preimage` and `payment` aren't part of a receipt: like any
        // unknown tag, they're ignored.
        let mut tags = base();
        tags.push(strings(&["preimage", "01"]));
        tags.push(strings(&["payment", "ark", "0.00002000", "x", "counted"]));
        assert!(parse(tags).is_ok());

        let mut event = signed(&receipt(&[ark(0, 1, true)], ReceiptStatus::Accepted));
        event.content.push('!');
        assert_eq!(Receipt::from_event(&event), Err(Error::BadSignature));
    }

    #[test]
    fn acknowledgement_rules() {
        let target = target();
        let txid = "ab".repeat(32);
        let outpoint = format!("{txid}:0");
        let base = || {
            vec![
                strings(&["e", &target.request.to_hex()]),
                strings(&["p", &target.payer.to_hex()]),
                strings(&["payment", "ark", "0.00002000", &outpoint, "counted"]),
                strings(&["status", "accepted"]),
            ]
        };
        let parse_with = |tags: Vec<Vec<String>>, content: &str| {
            let mut rumor = with_status(vec![ark(0, 1, true)], ReceiptStatus::Accepted).to_rumor();
            rumor.tags = Tags::from_list(tags.into_iter().map(tag).collect());
            rumor.content = content.to_owned();
            Acknowledgement::from_rumor(&rumor)
        };
        let parse = |tags| parse_with(tags, "");
        assert!(parse(base()).is_ok());
        let replace = |index: usize, values: &[&str]| {
            let mut tags = base();
            tags[index] = strings(values);
            parse(tags)
        };
        let with = |values: &[&str]| {
            let mut tags = base();
            tags.push(strings(values));
            parse(tags)
        };

        assert_eq!(
            replace(3, &["status", "done"]),
            Err(Error::MalformedTag("status"))
        );
        assert_eq!(
            replace(2, &["payment", "ark", "0.00000000", &outpoint, "counted"]),
            Err(Error::Invalid("a payment of zero"))
        );
        for bad in [
            txid.clone(),
            format!("{txid}:"),
            format!("{txid}:01"),
            format!("{txid}:-1"),
            "x:0".to_owned(),
        ] {
            assert_eq!(
                replace(2, &["payment", "ark", "0.00002000", &bad, "counted"]),
                Err(Error::MalformedTag("payment")),
                "{bad}"
            );
        }
        assert_eq!(
            replace(
                2,
                &["payment", "lightning", "0.00002000", "ABCD", "counted"]
            ),
            Err(Error::MalformedTag("payment"))
        );
        assert_eq!(
            replace(2, &["payment", "ark", "0.00002000", &outpoint, "maybe"]),
            Err(Error::MalformedTag("payment"))
        );
        assert_eq!(
            with(&["payment", "ark", "0.00001000", &outpoint, "ignored"]),
            Err(Error::Invalid("a payment is listed twice"))
        );
        assert_eq!(
            with(&["status", "below_min"]),
            Err(Error::DuplicateTag("status"))
        );
        // A payment by an unknown method still counts toward the total.
        let parsed = with(&["payment", "bolt12", "0.00001000", "opaque", "counted"]).unwrap();
        assert_eq!(parsed.payments[1].method(), None);
        assert_eq!(parsed.total(), sats(3000));
        // A total is no part of an acknowledgement: ignored.
        assert!(with(&["total", "0.00000001", "BTC"]).is_ok());

        let mut tags = base();
        tags.remove(2);
        assert_eq!(parse(tags), Err(Error::MissingTag("payment")));

        // A status, or a receipt, but not both and not neither.
        let mut tags = base();
        tags.remove(3);
        assert_eq!(parse(tags.clone()), Err(Error::MissingTag("status")));
        assert_eq!(
            parse_with(tags, "{}").unwrap().statement,
            Statement::Receipt("{}".to_owned())
        );
        assert_eq!(
            parse_with(base(), "{}"),
            Err(Error::Invalid(
                "an acknowledgement with a receipt carries a status"
            ))
        );

        let mut rumor = with_status(vec![ark(0, 1, true)], ReceiptStatus::Accepted).to_rumor();
        rumor.kind = kind::RECEIPT;
        assert_eq!(
            Acknowledgement::from_rumor(&rumor),
            Err(Error::WrongKind(2844))
        );
    }

    #[test]
    fn carried_receipts() {
        let payments = vec![ark(0, 4762, true)];
        // A receipt by another key, for another request, or not a receipt.
        let other_key = test_keys(6)
            .sign_event(
                Receipt {
                    service: test_keys(6).public_key(),
                    ..receipt(&payments, ReceiptStatus::Accepted)
                }
                .to_unsigned(),
            )
            .unwrap();
        let other_request = signed(&Receipt {
            request: EventId::from_byte_array([8; 32]),
            ..receipt(&payments, ReceiptStatus::Accepted)
        });
        let carrying = |json: String| {
            Acknowledgement::new(&target(), NOW, payments.clone(), Statement::Receipt(json))
                .receipt()
                .unwrap()
        };
        assert_eq!(
            carrying(other_key.as_json()),
            Err(Error::Invalid(
                "the receipt isn't signed by the seal's author"
            ))
        );
        assert_eq!(
            carrying(other_request.as_json()),
            Err(Error::Invalid("a receipt for another request"))
        );
        assert_eq!(
            carrying("not json".to_owned()),
            Err(Error::Invalid("the receipt isn't an event"))
        );
        let mut tampered = signed(&receipt(&payments, ReceiptStatus::Accepted));
        tampered.content.push('!');
        assert_eq!(carrying(tampered.as_json()), Err(Error::BadSignature));
    }

    #[test]
    fn sequences() {
        let first = with_receipt(vec![ark(0, 2000, true)], ReceiptStatus::BelowMin);
        let second = with_receipt(
            vec![ark(0, 2000, true), ark(1, 2762, true)],
            ReceiptStatus::Accepted,
        );
        let third = with_receipt(
            vec![ark(0, 2000, true), ark(1, 2762, true), ark(2, 10, false)],
            ReceiptStatus::Accepted,
        );
        assert_eq!(second.follows(&first), Ok(()));
        for acks in [
            [third.clone(), first.clone(), second.clone()],
            [first.clone(), second.clone(), third.clone()],
        ] {
            let found = latest(&acks).unwrap();
            assert_eq!(found.acknowledgement, &third);
            assert_eq!(found.receipt, third.receipt().unwrap().ok());
            assert_eq!(found.status, Some(ReceiptStatus::Accepted));
            assert!(found.problems.is_empty(), "{:?}", found.problems);
        }
        assert_eq!(latest(&[]), None);

        // Without receipts, the status comes from the acknowledgements.
        let plain = with_status(vec![ark(0, 2000, true)], ReceiptStatus::BelowMin);
        let found = latest(std::slice::from_ref(&plain)).unwrap();
        assert_eq!(
            (found.receipt, found.status),
            (None, Some(ReceiptStatus::BelowMin))
        );

        let dropped = with_receipt(
            vec![ark(1, 2762, true), ark(2, 10, true)],
            ReceiptStatus::Accepted,
        );
        assert!(dropped.follows(&first).is_err());
        let recounted = with_receipt(
            vec![ark(0, 2000, false), ark(1, 2762, true)],
            ReceiptStatus::Accepted,
        );
        assert!(recounted.follows(&first).is_err());
        let other = Acknowledgement {
            request: EventId::from_byte_array([8; 32]),
            ..second.clone()
        };
        assert_eq!(
            other.follows(&first),
            Err(Error::Invalid("acknowledgements for different requests"))
        );
    }

    #[test]
    fn contradictions_are_kept_and_reported() {
        // A receipt whose total isn't its acknowledgement's counted sum is
        // still the best receipt.
        let payments = vec![ark(0, 2000, true), ark(1, 2762, true)];
        let short = Receipt {
            total: sats(2000),
            ..receipt(&payments, ReceiptStatus::Accepted)
        };
        let ack = Acknowledgement::with_receipt(&target(), NOW, payments.clone(), &signed(&short));
        let found = latest(std::slice::from_ref(&ack)).unwrap();
        assert_eq!(found.receipt, Some(short));
        assert_eq!(found.status, Some(ReceiptStatus::Accepted));
        assert_eq!(
            found.problems,
            [Error::Invalid(
                "a receipt's total isn't the sum of the counted payments"
            )]
        );

        // Accepted by an acknowledgement, then below the minimum by a later
        // receipt: accepted wins, and the receipt is still kept.
        let accepted = with_status(vec![ark(0, 2000, true)], ReceiptStatus::Accepted);
        let later = with_receipt(payments.clone(), ReceiptStatus::BelowMin);
        let acks = [later.clone(), accepted];
        let found = latest(&acks).unwrap();
        assert_eq!(found.acknowledgement, &later);
        assert_eq!(found.status, Some(ReceiptStatus::Accepted));
        assert_eq!(found.receipt.unwrap().status, ReceiptStatus::BelowMin);
        assert_eq!(
            found.problems,
            [Error::Invalid(
                "a status after an accepted one isn't accepted"
            )]
        );

        // The best receipt is the most useful one, wherever the payments
        // shown come from; a receipt that doesn't verify is reported.
        let accepted = with_receipt(vec![ark(0, 2000, true)], ReceiptStatus::Accepted);
        let mut broken = with_receipt(payments.clone(), ReceiptStatus::Accepted);
        broken.statement = Statement::Receipt("{}".to_owned());
        let acks = [accepted.clone(), broken.clone()];
        let found = latest(&acks).unwrap();
        assert_eq!(found.acknowledgement, &broken);
        assert_eq!(found.receipt, accepted.receipt().unwrap().ok());
        assert_eq!(
            found.problems,
            [Error::Invalid("the receipt isn't an event")]
        );
    }

    #[test]
    fn delivery() {
        let (service, reply_keys) = (test_keys(2), test_keys(4));
        let ack = with_receipt(vec![ark(0, 4762, true)], ReceiptStatus::Accepted);
        let wrap = seal_and_wrap(
            &service,
            ack.to_rumor(),
            reply_keys.public_key(),
            NOW,
            &Randomness::generate(),
        )
        .unwrap()
        .sign(&[0; 32]);
        let opened = open(&reply_keys, &wrap).unwrap();
        let request = target().request;
        assert_eq!(
            opened.acknowledgement_for(service.public_key(), request),
            Ok(ack.clone())
        );
        assert_eq!(
            opened.acknowledgement_for(service.public_key(), EventId::from_byte_array([8; 32])),
            Err(Error::Invalid("an acknowledgement for another request"))
        );
        assert_eq!(
            opened.acknowledgement_for(test_keys(1).public_key(), request),
            Err(Error::Invalid("not sealed by the endpoint's service key"))
        );
    }
}
