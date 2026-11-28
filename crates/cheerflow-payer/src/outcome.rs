//! What a request's acknowledgements add up to (`cheerflow-spa.md` §3.9):
//! the status, the payments, the best receipt, and what of the invoice may
//! still be paid.

use cheerflow_proto::amount::Sats;
use cheerflow_proto::endpoint::Endpoint;
use cheerflow_proto::method::Method;
use cheerflow_proto::receipt::{self, Acknowledgement, Payment, Receipt, ReceiptStatus, Statement};
use cheerflow_proto::reply::Bolt11;

use crate::verify::Checked;

/// The acknowledgements for one request, folded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    /// `Accepted` if anything verified says so (it is final); otherwise the
    /// latest stated status. `None` if none states one.
    pub status: Option<ReceiptStatus>,
    /// Every payment so far, from the acknowledgement listing the most.
    pub payments: Vec<Payment>,
    /// The sum of the counted payments.
    pub total: Sats,
    /// The receipt most useful as evidence, with the signed event as the
    /// service sent it, to save.
    pub receipt: Option<(Receipt, String)>,
    /// What is wrong with the acknowledgements, for the viewer.
    pub problems: Vec<String>,
}

impl Outcome {
    /// Folds `acknowledgements`, already checked as being for one request
    /// from the endpoint's service key. `None` for none.
    pub fn of(acknowledgements: &[Acknowledgement]) -> Option<Outcome> {
        let latest = receipt::latest(acknowledgements)?;
        let receipt = latest.receipt.map(|best| {
            let json = acknowledgements
                .iter()
                .find_map(|ack| match (&ack.statement, ack.receipt()) {
                    (Statement::Receipt(json), Some(Ok(receipt))) if receipt == best => {
                        Some(json.clone())
                    }
                    _ => None,
                })
                .expect("the best receipt came from one of them");
            (best, json)
        });
        Some(Outcome {
            status: latest.status,
            payments: latest.acknowledgement.payments.clone(),
            total: latest.acknowledgement.total(),
            receipt,
            problems: latest.problems.iter().map(ToString::to_string).collect(),
        })
    }

    pub fn accepted(&self) -> bool {
        self.status == Some(ReceiptStatus::Accepted)
    }

    /// Whether `ack`, added to `before`, is what makes the cheer accepted:
    /// when the page clears the form's message (`cheerflow-spa.md` §3.9).
    pub fn accepts(before: &[Acknowledgement], ack: &Acknowledgement) -> bool {
        let accepted = |acks: &[Acknowledgement]| Outcome::of(acks).is_some_and(|o| o.accepted());
        let mut after = before.to_vec();
        after.push(ack.clone());
        !accepted(before) && accepted(&after)
    }

    /// What is left to pay of `amount`, the invoiced amount.
    pub fn remaining(&self, amount: Sats) -> Sats {
        Sats::new(amount.get().saturating_sub(self.total.get())).expect("below the amount")
    }

    /// The sum of every payment received, counted or not.
    pub fn received(&self) -> u64 {
        self.payments
            .iter()
            .map(|payment| payment.amount.get())
            .sum()
    }

    /// The headline for the viewer.
    pub fn headline(&self) -> &'static str {
        match self.status {
            Some(ReceiptStatus::Accepted) => "Received, thank you!",
            Some(ReceiptStatus::BelowMin) => {
                "Received, but below the minimum: your name and message won't be shown unless \
                 the rest arrives."
            }
            None => "Received.",
        }
    }
}

/// What of an invoice may still be paid once payments have arrived.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Payable {
    /// The invoice, keeping only the destinations still worth paying.
    pub checked: Checked,
    /// How much is still due.
    pub due: Sats,
    /// Why a destination was taken away, for the viewer.
    pub notes: Vec<&'static str>,
    /// The Lightning invoice, taken away because something else has been
    /// received, yet still unpaid: it can be shown again, with a warning,
    /// for a payer who would rather overpay than let what they paid fall
    /// short of the minimum.
    pub withheld_lightning: Option<Bolt11>,
}

impl Payable {
    /// How much more than is due paying the withheld Lightning invoice
    /// would send.
    pub fn lightning_overpay(&self) -> Sats {
        Sats::new(
            self.checked
                .invoice
                .amount
                .get()
                .saturating_sub(self.due.get()),
        )
        .expect("below the amount")
    }
}

/// What may still be paid of `checked` (§3.9): nothing once accepted, which
/// prevents a double payment; while below the minimum, the rest, by
/// the Ark address, only while a top-up could count. The Lightning invoice
/// goes once anything has been received.
pub fn payable(checked: &Checked, outcome: Option<&Outcome>, endpoint: &Endpoint) -> Payable {
    let mut payable = Payable {
        checked: checked.clone(),
        due: checked.invoice.amount,
        notes: Vec::new(),
        withheld_lightning: None,
    };
    let Some(outcome) = outcome else {
        return payable;
    };
    if outcome.accepted() {
        payable.checked.lightning = None;
        payable.checked.ark.clear();
        payable.due = Sats::ZERO;
        return payable;
    }
    payable.due = outcome.remaining(checked.invoice.amount);
    if payable.due == Sats::ZERO {
        // Paid in full by the counted total, yet not accepted: nothing more
        // should be needed.
        payable.checked.lightning = None;
        payable.checked.ark.clear();
        return payable;
    }
    // A Lightning invoice is for its whole amount: once anything has been
    // received it would overpay, and once paid it can't be paid again.
    if !outcome.payments.is_empty() {
        let paid_by_lightning = outcome
            .payments
            .iter()
            .any(|payment| payment.method() == Some(Method::Lightning));
        let lightning = payable.checked.lightning.take();
        if !paid_by_lightning {
            payable.withheld_lightning = lightning;
        }
    }
    if !payable.checked.ark.is_empty() {
        let limits = endpoint.vtxo_limits();
        let counted_vtxos = outcome
            .payments
            .iter()
            .filter(|payment| payment.counted && payment.method() == Some(Method::Ark))
            .count();
        let capped = limits
            .max
            .is_some_and(|max| counted_vtxos >= usize::try_from(max).unwrap_or(usize::MAX));
        if capped || payable.due < limits.min {
            payable.checked.ark.clear();
            payable
                .notes
                .push("A top-up by Ark wouldn't count. Send a new cheer instead.");
        }
    }
    payable
}

#[cfg(test)]
mod tests {
    use cheerflow_proto::request::ReplyTarget;
    use nostr::event::{EventId, SignEvent};
    use nostr::types::Timestamp;

    use super::*;
    use crate::test_keys;
    use crate::verify::tests::{checked, endpoint_with};

    fn target() -> ReplyTarget {
        ReplyTarget {
            request: EventId::from_byte_array([7; 32]),
            payer: test_keys(3).public_key(),
            reply_key: test_keys(4).public_key(),
            service: test_keys(2).public_key(),
        }
    }

    fn ark(sats: u64, n: u8, counted: bool) -> Payment {
        Payment::new(
            Method::Ark,
            Sats::new(sats).unwrap(),
            format!("{}:0", hex(n)),
            counted,
        )
    }

    fn lightning(sats: u64) -> Payment {
        Payment::new(Method::Lightning, Sats::new(sats).unwrap(), hex(9), true)
    }

    fn hex(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    fn ack(at: u64, payments: Vec<Payment>, status: ReceiptStatus) -> Acknowledgement {
        let target = target();
        let receipt = Receipt::new(&target, Timestamp::from_secs(at), &payments, status).unwrap();
        let event = test_keys(2).sign_event(receipt.to_unsigned()).unwrap();
        Acknowledgement::with_receipt(&target, Timestamp::from_secs(at), payments, &event)
    }

    fn status_only(at: u64, payments: Vec<Payment>, status: ReceiptStatus) -> Acknowledgement {
        Acknowledgement::new(
            &target(),
            Timestamp::from_secs(at),
            payments,
            Statement::Status(status),
        )
    }

    #[test]
    fn folds_to_the_latest_payments_and_the_best_receipt() {
        let first = ack(100, vec![ark(1_000, 1, true)], ReceiptStatus::BelowMin);
        let second = ack(
            200,
            vec![ark(1_000, 1, true), ark(1_100, 2, true)],
            ReceiptStatus::Accepted,
        );
        let outcome = Outcome::of(&[second.clone(), first]).unwrap();
        assert!(outcome.accepted());
        assert_eq!(outcome.total.get(), 2_100);
        assert_eq!(outcome.payments.len(), 2);
        let (receipt, json) = outcome.receipt.unwrap();
        assert_eq!(receipt.status, ReceiptStatus::Accepted);
        assert_eq!(Statement::Receipt(json), second.statement);
        assert_eq!(outcome.problems, Vec::<String>::new());
        assert_eq!(Outcome::of(&[]), None);
    }

    #[test]
    fn reports_a_status_going_back() {
        let accepted = status_only(100, vec![ark(2_100, 1, true)], ReceiptStatus::Accepted);
        let back = status_only(
            200,
            vec![ark(2_100, 1, true), ark(5, 2, false)],
            ReceiptStatus::BelowMin,
        );
        let outcome = Outcome::of(&[accepted, back]).unwrap();
        assert!(outcome.accepted(), "accepted is final");
        assert_eq!(outcome.problems.len(), 1);
        assert_eq!(outcome.received(), 2_105);
        assert_eq!(outcome.total.get(), 2_100);
    }

    #[test]
    fn only_the_first_acceptance_accepts() {
        let short = ack(100, vec![ark(1_000, 1, true)], ReceiptStatus::BelowMin);
        let full = ack(
            200,
            vec![ark(1_000, 1, true), ark(1_100, 2, true)],
            ReceiptStatus::Accepted,
        );
        assert!(!Outcome::accepts(&[], &short));
        assert!(Outcome::accepts(std::slice::from_ref(&short), &full));
        assert!(!Outcome::accepts(&[short, full.clone()], &full));
    }

    #[test]
    fn nothing_is_payable_once_accepted() {
        let outcome =
            Outcome::of(&[ack(100, vec![ark(2_100, 1, true)], ReceiptStatus::Accepted)]).unwrap();
        let endpoint = endpoint_with(&[&["method", "lightning"], &["method", "ark"]]);
        let payable = payable(&checked(), Some(&outcome), &endpoint);
        assert_eq!(payable.checked.lightning, None);
        assert!(payable.checked.ark.is_empty());
        assert_eq!(payable.due, Sats::ZERO);
    }

    #[test]
    fn below_the_minimum_the_rest_stays_payable_where_it_can_count() {
        let endpoint = endpoint_with(&[
            &["method", "lightning"],
            &["method", "ark"],
            &["min_vtxo", "0.00000500", "BTC"],
            &["max_vtxos", "2"],
        ]);
        let below = |payments| Outcome::of(&[ack(100, payments, ReceiptStatus::BelowMin)]);

        // Nothing yet: everything, in full.
        let all = payable(&checked(), None, &endpoint);
        assert_eq!((all.due.get(), all.notes.len()), (2_100, 0));
        assert!(all.checked.lightning.is_some());

        // Part paid by Ark: the rest by Ark, since the Lightning invoice is
        // for the whole amount.
        let part = below(vec![ark(1_000, 1, true)]).unwrap();
        let rest = payable(&checked(), Some(&part), &endpoint);
        assert_eq!(rest.due.get(), 1_100);
        assert_eq!(rest.checked.lightning, None);
        assert_eq!(rest.checked.ark.len(), 1);
        // It can be shown again, with what it would overpay.
        assert_eq!(rest.withheld_lightning, all.checked.lightning);
        assert_eq!(rest.lightning_overpay().get(), 1_000);

        // Paid by Lightning, short of the minimum: that invoice is spent.
        let part = below(vec![lightning(1_000)]).unwrap();
        let rest = payable(&checked(), Some(&part), &endpoint);
        assert_eq!(rest.checked.lightning, None);
        assert_eq!(rest.withheld_lightning, None);
        assert_eq!(rest.checked.ark.len(), 1);

        // The VTXO cap reached: no Ark either.
        let capped = below(vec![ark(500, 1, true), ark(600, 2, true)]).unwrap();
        let rest = payable(&checked(), Some(&capped), &endpoint);
        assert!(rest.checked.ark.is_empty());
        assert_eq!(rest.notes.len(), 1);

        // Less due than the smallest VTXO that counts: no Ark.
        let nearly = below(vec![ark(1_700, 1, true)]).unwrap();
        let rest = payable(&checked(), Some(&nearly), &endpoint);
        assert_eq!(rest.due.get(), 400);
        assert!(rest.checked.ark.is_empty());
        // Ignored payments don't use up the cap.
        let ignored = below(vec![ark(100, 1, false), ark(200, 2, false)]).unwrap();
        let rest = payable(&checked(), Some(&ignored), &endpoint);
        assert_eq!(rest.checked.ark.len(), 1);
        assert_eq!(rest.due.get(), 2_100);
    }
}
