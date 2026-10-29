//! The cheer receipt (`kind:2844`): an event signed by the service key,
//! delivered as the `content` of a tagless `kind:2844` rumor.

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

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Payment {
    /// The method's name; see [`Payment::method`].
    pub method_name: String,
    pub amount: Sats,
    /// The payment hash (hex) for Lightning, `<txid>:<vout>` for Ark.
    pub id: String,
    /// Counted toward `total`, or received but ignored.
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    /// The service key: the receipt's author.
    pub service: PublicKey,
    pub created_at: Timestamp,
    /// The request id (`e`).
    pub request: EventId,
    /// The payer key (`p`).
    pub payer: PublicKey,
    /// Every payment received for the request so far.
    pub payments: Vec<Payment>,
    /// The sum of the counted payments.
    pub total: Sats,
    pub status: ReceiptStatus,
}

impl Receipt {
    /// A receipt listing `payments`, with `total` their counted sum. `None`
    /// if the total is more than 21 million BTC.
    pub fn new(
        target: &ReplyTarget,
        created_at: Timestamp,
        payments: Vec<Payment>,
        status: ReceiptStatus,
    ) -> Option<Receipt> {
        let total = counted_total(&payments)?;
        Some(Receipt {
            service: target.service,
            created_at,
            request: target.request,
            payer: target.payer,
            payments,
            total,
            status,
        })
    }

    /// Parses and verifies a signed receipt.
    pub fn from_event(event: &Event) -> Result<Receipt, Error> {
        if event.kind != kind::RECEIPT {
            return Err(Error::WrongKind(event.kind.as_u16()));
        }
        event.verify().map_err(|_| Error::BadSignature)?;
        let tags = TagList::new(&event.tags);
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

        let total = tags.one("total")?;
        if total.get(2)? != "BTC" {
            return Err(total.malformed());
        }
        let Amount::Btc(total) = total.amount(1)? else {
            unreachable!("checked for BTC")
        };
        if Some(total) != counted_total(&payments) {
            return Err(Error::Invalid(
                "the total isn't the sum of the counted payments",
            ));
        }

        let status = tags.one("status")?;
        let status = match status.get(1)? {
            "accepted" => ReceiptStatus::Accepted,
            "below_min" => ReceiptStatus::BelowMin,
            _ => return Err(status.malformed()),
        };

        Ok(Receipt {
            service: event.pubkey,
            created_at: event.created_at,
            request,
            payer,
            payments,
            total,
            status,
        })
    }

    /// The event to sign with the service key.
    pub fn to_unsigned(&self) -> UnsignedEvent {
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
        tags.push(tag(["total", &self.total.to_btc_string(), "BTC"]));
        let status = match self.status {
            ReceiptStatus::Accepted => "accepted",
            ReceiptStatus::BelowMin => "below_min",
        };
        tags.push(tag(["status", status]));
        UnsignedEvent::new(self.service, self.created_at, kind::RECEIPT, tags, "")
    }

    /// Checks that `self` can follow `earlier`, a receipt for the same
    /// request with no more payments: it lists every payment `earlier` does,
    /// unchanged; its total is no lower; and if `earlier` was accepted, so is
    /// this one.
    pub fn follows(&self, earlier: &Receipt) -> Result<(), Error> {
        if (self.service, self.request, self.payer)
            != (earlier.service, earlier.request, earlier.payer)
        {
            return Err(Error::Invalid("receipts for different requests"));
        }
        let payments: BTreeSet<&Payment> = self.payments.iter().collect();
        if !earlier
            .payments
            .iter()
            .all(|payment| payments.contains(payment))
        {
            return Err(Error::Invalid("a later receipt drops or changes a payment"));
        }
        if self.total < earlier.total {
            return Err(Error::Invalid("a later receipt has a lower total"));
        }
        if earlier.status == ReceiptStatus::Accepted && self.status != ReceiptStatus::Accepted {
            return Err(Error::Invalid(
                "a receipt after an accepted one isn't accepted",
            ));
        }
        Ok(())
    }
}

/// The best of several receipts for one request, and anything wrong with
/// the set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Latest<'a> {
    pub receipt: &'a Receipt,
    /// Where one receipt can't follow another (see [`Receipt::follows`]).
    /// The receipts still stand as the service's signed statements, and the
    /// inconsistency is evidence too.
    pub problems: Vec<Error>,
}

/// The best of several receipts for one request: accepted over not, then
/// the highest total, the most payments, and the newest. In a consistent
/// set that's the receipt listing the most payments; in an inconsistent one
/// it's the most useful as evidence, and the inconsistencies are reported
/// rather than discarding it. The result doesn't depend on the order of
/// `receipts`. `None` for no receipts.
pub fn latest(receipts: &[Receipt]) -> Option<Latest<'_>> {
    let mut sorted: Vec<&Receipt> = receipts.iter().collect();
    sorted.sort_by_key(|receipt| {
        (
            receipt.status == ReceiptStatus::Accepted,
            receipt.total,
            receipt.payments.len(),
            receipt.created_at,
        )
    });
    let problems = sorted
        .windows(2)
        .filter_map(|pair| pair[1].follows(pair[0]).err())
        .collect();
    Some(Latest {
        receipt: sorted.last()?,
        problems,
    })
}

/// The rumor that carries a signed receipt.
pub fn receipt_rumor(receipt: &Event) -> UnsignedEvent {
    let mut rumor = UnsignedEvent::new(
        receipt.pubkey,
        receipt.created_at,
        kind::RECEIPT,
        [],
        receipt.as_json(),
    );
    rumor.ensure_id();
    rumor
}

impl Opened {
    /// The client's checks on a receipt: the reply checks (sealed by
    /// `service`, for `request`), then a valid receipt inside, signed by the
    /// seal's author. The carrying rumor's tags are ignored.
    pub fn receipt_for(&self, service: PublicKey, request: EventId) -> Result<Receipt, Error> {
        if self.author != service {
            return Err(Error::Invalid("not sealed by the endpoint's service key"));
        }
        if self.rumor.kind != kind::RECEIPT {
            return Err(Error::WrongKind(self.rumor.kind.as_u16()));
        }
        let event = Event::from_json(&self.rumor.content)
            .map_err(|_| Error::Invalid("the receipt isn't an event"))?;
        let receipt = Receipt::from_event(&event)?;
        if receipt.service != self.author {
            return Err(Error::Invalid(
                "the receipt isn't signed by the seal's author",
            ));
        }
        if receipt.request != request {
            return Err(Error::Invalid("a receipt for another request"));
        }
        Ok(receipt)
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
    use nostr::key::Keys;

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

    fn receipt(payments: Vec<Payment>, status: ReceiptStatus) -> Receipt {
        Receipt::new(&target(), NOW, payments, status).unwrap()
    }

    fn signed(receipt: &Receipt) -> Event {
        test_keys(2).sign_event(receipt.to_unsigned()).unwrap()
    }

    #[test]
    fn round_trips() {
        let receipts = [
            receipt(
                vec![ark(0, 2000, true), ark(1, 2762, true)],
                ReceiptStatus::Accepted,
            ),
            receipt(vec![ark(0, 100, false)], ReceiptStatus::BelowMin),
            receipt(vec![lightning(4762)], ReceiptStatus::Accepted),
        ];
        for receipt in receipts {
            assert_eq!(Receipt::from_event(&signed(&receipt)), Ok(receipt));
        }
        assert_eq!(
            receipt(vec![ark(0, 100, false)], ReceiptStatus::BelowMin).total,
            Sats::ZERO
        );
    }

    fn parse_with(tags: Vec<Vec<String>>) -> Result<Receipt, Error> {
        let mut unsigned = receipt(vec![ark(0, 1, true)], ReceiptStatus::Accepted).to_unsigned();
        unsigned.tags = Tags::from_list(tags.into_iter().map(tag).collect());
        Receipt::from_event(&test_keys(2).sign_event(unsigned).unwrap())
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn rules() {
        let target = target();
        let txid = "ab".repeat(32);
        let outpoint = format!("{txid}:0");
        let base = || {
            vec![
                strings(&["e", &target.request.to_hex()]),
                strings(&["p", &target.payer.to_hex()]),
                strings(&["payment", "ark", "0.00002000", &outpoint, "counted"]),
                strings(&["total", "0.00002000", "BTC"]),
                strings(&["status", "accepted"]),
            ]
        };
        assert!(parse_with(base()).is_ok());
        let replace = |index: usize, values: &[&str]| {
            let mut tags = base();
            tags[index] = strings(values);
            parse_with(tags)
        };
        let with = |values: &[&str]| {
            let mut tags = base();
            tags.push(strings(values));
            parse_with(tags)
        };

        assert_eq!(
            replace(3, &["total", "0.00001999", "BTC"]),
            Err(Error::Invalid(
                "the total isn't the sum of the counted payments"
            ))
        );
        assert_eq!(
            replace(3, &["total", "2000", "USD"]),
            Err(Error::MalformedTag("total"))
        );
        assert_eq!(
            replace(4, &["status", "done"]),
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
        // A payment by an unknown method still counts toward the total.
        let mut tags = base();
        tags[3] = strings(&["total", "0.00003000", "BTC"]);
        tags.push(strings(&[
            "payment",
            "bolt12",
            "0.00001000",
            "opaque",
            "counted",
        ]));
        let parsed = parse_with(tags).unwrap();
        assert_eq!(parsed.payments[1].method(), None);

        let mut tags = base();
        tags.remove(2);
        tags[2] = strings(&["total", "0.00000000", "BTC"]);
        assert_eq!(parse_with(tags), Err(Error::MissingTag("payment")));

        // `preimage` is no longer part of a receipt: like any unknown tag,
        // it's ignored.
        assert!(with(&["preimage", "01"]).is_ok());
    }

    #[test]
    fn sequences() {
        let first = receipt(vec![ark(0, 2000, true)], ReceiptStatus::BelowMin);
        let second = receipt(
            vec![ark(0, 2000, true), ark(1, 2762, true)],
            ReceiptStatus::Accepted,
        );
        let third = receipt(
            vec![ark(0, 2000, true), ark(1, 2762, true), ark(2, 10, false)],
            ReceiptStatus::Accepted,
        );
        assert_eq!(second.follows(&first), Ok(()));
        assert_eq!(
            latest(&[third.clone(), first.clone(), second.clone()]),
            Some(Latest {
                receipt: &third,
                problems: Vec::new(),
            })
        );
        assert_eq!(latest(&[]), None);

        // Ties go to the accepted receipt, then the newest, whatever the
        // order they're given in.
        let pending = receipt(second.payments.clone(), ReceiptStatus::BelowMin);
        let newer = Receipt {
            created_at: NOW + 60,
            ..second.clone()
        };
        for receipts in [
            [pending.clone(), second.clone(), newer.clone()],
            [newer.clone(), second.clone(), pending.clone()],
        ] {
            let found = latest(&receipts).unwrap();
            assert_eq!(found.receipt, &newer);
            assert!(found.problems.is_empty());
        }

        let dropped = receipt(
            vec![ark(1, 2762, true), ark(2, 10, true)],
            ReceiptStatus::Accepted,
        );
        assert!(dropped.follows(&first).is_err());
        let recounted = receipt(
            vec![ark(0, 2000, false), ark(1, 2762, true)],
            ReceiptStatus::Accepted,
        );
        assert!(recounted.follows(&first).is_err());
        let unaccepted = receipt(
            vec![ark(0, 2000, true), ark(1, 2762, true), ark(2, 1, true)],
            ReceiptStatus::BelowMin,
        );
        assert_eq!(
            unaccepted.follows(&second),
            Err(Error::Invalid(
                "a receipt after an accepted one isn't accepted"
            ))
        );
        // An inconsistent set still gives the best receipt, with the
        // problem reported.
        let receipts = [first.clone(), second.clone(), unaccepted];
        let found = latest(&receipts).unwrap();
        assert_eq!(found.receipt, &second);
        assert_eq!(
            found.problems,
            [Error::Invalid("a later receipt drops or changes a payment")]
        );
        // Two receipts that each miss the other's payment contradict each
        // other, though each is consistent with a later one listing both.
        let only_first = receipt(vec![ark(0, 2000, true)], ReceiptStatus::BelowMin);
        let only_second = receipt(vec![ark(1, 2762, true)], ReceiptStatus::BelowMin);
        let receipts = [only_first, only_second, second.clone()];
        let found = latest(&receipts).unwrap();
        assert_eq!(found.receipt, &second);
        assert_eq!(found.problems.len(), 1);
        let other = Receipt {
            request: EventId::from_byte_array([8; 32]),
            ..second.clone()
        };
        assert_eq!(
            other.follows(&first),
            Err(Error::Invalid("receipts for different requests"))
        );
    }

    #[test]
    fn delivery() {
        let (service, reply_keys) = (test_keys(2), test_keys(4));
        let receipt = receipt(vec![ark(0, 4762, true)], ReceiptStatus::Accepted);
        let signed = signed(&receipt);
        let randomness = Randomness::generate();
        let wrap = seal_and_wrap(
            &service,
            receipt_rumor(&signed),
            reply_keys.public_key(),
            NOW,
            &randomness,
        )
        .unwrap()
        .sign(&[0; 32]);
        let opened = open(&reply_keys, &wrap).unwrap();
        assert_eq!(opened.rumor.tags.len(), 0);
        let request = target().request;
        assert_eq!(
            opened.receipt_for(service.public_key(), request),
            Ok(receipt.clone())
        );
        assert!(
            opened
                .receipt_for(service.public_key(), EventId::from_byte_array([8; 32]))
                .is_err()
        );
        assert!(
            opened
                .receipt_for(test_keys(1).public_key(), request)
                .is_err()
        );

        // A receipt signed by another key, sealed by the service.
        let forged: Event = Keys::new(test_keys(6).secret_key().clone())
            .sign_event(
                Receipt {
                    service: test_keys(6).public_key(),
                    ..receipt
                }
                .to_unsigned(),
            )
            .unwrap();
        let mut rumor = receipt_rumor(&forged);
        rumor.pubkey = service.public_key();
        rumor.id = None;
        let wrap = seal_and_wrap(&service, rumor, reply_keys.public_key(), NOW, &randomness)
            .unwrap()
            .sign(&[0; 32]);
        assert_eq!(
            open(&reply_keys, &wrap)
                .unwrap()
                .receipt_for(service.public_key(), request),
            Err(Error::Invalid(
                "the receipt isn't signed by the seal's author"
            ))
        );
    }
}
