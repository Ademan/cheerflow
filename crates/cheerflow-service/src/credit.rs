//! Crediting payments (`cheerflow-wallet.md` §3.9): which payments count
//! toward a request, when its cheer is delivered, and what it is credited
//! as. The ledger applies these rules to each payment once, in the order the
//! payments arrived, and keeps the result.

use cheerflow_proto::amount::{
    Amount, Decimal, FiatAmount, LimitKind, MAX_SATS, Rate, Sats, sats_from_fiat,
};
use cheerflow_proto::currency::Currency;
use cheerflow_proto::endpoint::{Endpoint, VtxoLimits};
use cheerflow_proto::method::Method;
use cheerflow_proto::receipt::ReceiptStatus;

/// The Ark VTXO limits this service's endpoints publish: F, as `min_vtxo`,
/// and the cap, as `max_vtxos`. Requests are credited with the limits of
/// the endpoint they named, recorded with the request.
///
/// TODO(pilot only): F is 0, so every VTXO counts, because Bark splits Ark
/// sends without the sender's say (`phase-c-findings.md` C7) and on small
/// cheers the split leaves a piece under any useful floor, crediting the
/// payer short. A VTXO of a few hundred sats is worth less than refreshing
/// or exiting it, so accepting it trusts the Ark server. Restore F (1,000
/// sats, [`FLOOR`]) once payers' wallets can choose their inputs (the Bark
/// request for caller control over VTXO selection).
pub const VTXO_LIMITS: VtxoLimits = VtxoLimits {
    min: Sats::ZERO,
    max: Some(5),
};

/// F as designed (`cheerflow-wallet.md` §3.9): the smallest VTXO worth
/// counting. Bark's Ark server announces no minimum VTXO size, and its dust
/// limit (330 sats) is below this. Not used until the pilot's TODO above is
/// resolved.
pub const FLOOR: Sats = Sats::new(1_000).unwrap();

/// The limits as designed, F and the cap, to test the rules with.
#[cfg(test)]
pub(crate) const DESIGNED: VtxoLimits = VtxoLimits {
    min: FLOOR,
    max: Some(5),
};

/// The `min` a method's payments must reach, in sats, fixed when the request
/// is invoiced: a `BTC` limit as it is, a fiat one converted at the rate the
/// request was checked with for its currency (the request's own quote for
/// the request's currency). Zero if no `min` applies.
pub fn min_sats(
    endpoint: &Endpoint,
    method: Method,
    rate_for: impl Fn(Currency) -> Option<Rate>,
) -> Sats {
    endpoint
        .limits
        .iter()
        .filter(|limit| limit.kind == LimitKind::Min && limit.applies_to(method))
        .map(|limit| match &limit.amount {
            Amount::Btc(sats) => Some(*sats),
            Amount::Fiat(fiat) => sats_from_fiat(fiat, rate_for(fiat.currency())?),
        })
        // A limit that can't be converted fails the request at step 11, so
        // this is only a backstop: nothing can reach it.
        .map(|sats| sats.unwrap_or(Sats::new(MAX_SATS).expect("21 million BTC is in range")))
        .max()
        .unwrap_or(Sats::ZERO)
}

/// What a request has been credited so far.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Tally {
    /// The sum of the counted payments.
    pub total: u64,
    /// How many Ark VTXOs counted.
    pub vtxos: u32,
    /// The highest `min` among the methods of the counted payments.
    pub min: u64,
    pub accepted: bool,
}

/// How one payment was credited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    pub counted: bool,
    /// The request's tally after this payment.
    pub tally: Tally,
    /// This payment is the one that first met `min`: deliver the cheer, with
    /// its message.
    pub alert: bool,
}

impl Tally {
    /// Credits a payment of `sats` by `method`, whose `min` is `min`; an
    /// Ark VTXO counts only within `vtxo_limits`.
    pub fn credit(self, method: Method, sats: Sats, min: u64, vtxo_limits: VtxoLimits) -> Decision {
        let counted = match method {
            Method::Lightning => true,
            Method::Ark => vtxo_limits.counts(sats, self.vtxos),
        };
        let sats = sats.get();
        if !counted {
            return Decision {
                counted,
                tally: self,
                alert: false,
            };
        }
        let total = self.total.saturating_add(sats);
        let min = self.min.max(min);
        let accepted = self.accepted || total >= min;
        Decision {
            counted,
            tally: Tally {
                total,
                vtxos: self.vtxos + u32::from(method == Method::Ark),
                min,
                accepted,
            },
            alert: accepted && !self.accepted,
        }
    }

    pub fn status(&self) -> ReceiptStatus {
        if self.accepted {
            ReceiptStatus::Accepted
        } else {
            ReceiptStatus::BelowMin
        }
    }
}

/// What a request is credited as once `paid` of the `invoiced` sats have
/// counted, in its own denomination: as though the viewer had requested
/// that. A fiat amount is `requested × paid / invoiced`, rounded half up to
/// the currency's minor unit (or to the request's own decimals for a
/// currency without one); paid in full, it is exactly what was requested.
/// `None` if the result is out of range.
pub fn credited(requested: &Amount, paid: Sats, invoiced: Sats) -> Option<Amount> {
    let fiat = match requested {
        Amount::Btc(_) => return Some(Amount::Btc(paid)),
        Amount::Fiat(_) if paid == invoiced => return Some(*requested),
        Amount::Fiat(fiat) => fiat,
    };
    let (a, p) = (fiat.value().mantissa(), fiat.value().decimals());
    let m = fiat.currency().minor_units().unwrap_or(p);
    // The result's mantissa at m decimals is a × paid × 10^(m − p) / invoiced.
    let mut numerator = u128::from(a).checked_mul(u128::from(paid.get()))?;
    let mut denominator = u128::from(invoiced.get());
    if m >= p {
        numerator = numerator.checked_mul(10u128.pow(u32::from(m - p)))?;
    } else {
        denominator = denominator.checked_mul(10u128.pow(u32::from(p - m)))?;
    }
    let remainder = numerator % denominator;
    let mantissa = numerator / denominator + u128::from(remainder >= denominator - remainder);
    let value = Decimal::new(u64::try_from(mantissa).ok()?, m)?;
    Some(Amount::Fiat(FiatAmount::new(fiat.currency(), value)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usd(value: &str) -> Amount {
        Amount::parse(value, "USD").unwrap()
    }

    fn sats(sats: u64) -> Sats {
        Sats::new(sats).unwrap()
    }

    #[test]
    fn min_is_the_highest_applicable_in_sats() {
        use cheerflow_proto::amount::Limit;
        use nostr::key::Keys;
        use nostr::types::Timestamp;

        let min = |amount: Amount, method| Limit {
            kind: LimitKind::Min,
            amount,
            method,
        };
        let keys = Keys::generate();
        let mut endpoint = Endpoint {
            identity: keys.public_key(),
            created_at: Timestamp::from_secs(0),
            identifier: String::new(),
            service: keys.public_key(),
            relays: Vec::new(),
            methods: vec![Method::Lightning, Method::Ark],
            limits: vec![
                min(usd("1.00"), None),
                min(Amount::Btc(sats(2000)), Some(Method::Lightning)),
                Limit {
                    kind: LimitKind::Max,
                    amount: Amount::Btc(sats(1)),
                    method: None,
                },
            ],
            min_vtxo: None,
            max_vtxos: None,
            currency: None,
            max_len_message: None,
            max_len_name: None,
            pow: None,
            expiration: None,
            description: String::new(),
        };
        let usd_rate =
            |currency: Currency| (currency.code() == "USD").then(|| Rate::parse("100000").unwrap());
        // $1 at $100,000 is 1,000 sats.
        assert_eq!(min_sats(&endpoint, Method::Ark, usd_rate), sats(1000));
        assert_eq!(min_sats(&endpoint, Method::Lightning, usd_rate), sats(2000));
        assert_eq!(
            min_sats(&endpoint, Method::Ark, |_| None),
            sats(MAX_SATS),
            "unreachable: step 11 refuses it"
        );
        endpoint.limits.clear();
        assert_eq!(min_sats(&endpoint, Method::Ark, usd_rate), Sats::ZERO);
    }

    #[test]
    fn for_the_pilot_every_vtxo_counts() {
        let decision = Tally::default().credit(Method::Ark, sats(1), 0, VTXO_LIMITS);
        assert!(decision.counted);
        assert_eq!(VTXO_LIMITS.max, DESIGNED.max);
    }

    #[test]
    fn lightning_always_counts() {
        let decision = Tally::default().credit(Method::Lightning, sats(1), 0, DESIGNED);
        assert!(decision.counted);
        assert!(decision.alert);
        assert_eq!(decision.tally.total, 1);
        assert_eq!(decision.tally.vtxos, 0);
    }

    #[test]
    fn small_vtxos_dont_count() {
        let tally = Tally::default();
        let small = tally.credit(Method::Ark, sats(999), 0, DESIGNED);
        assert!(!small.counted);
        assert_eq!(small.tally, tally);
        assert!(!small.alert);
        assert_eq!(small.tally.status(), ReceiptStatus::BelowMin);
        assert!(tally.credit(Method::Ark, sats(1000), 0, DESIGNED).counted);
    }

    #[test]
    fn at_most_five_vtxos_count() {
        let mut tally = Tally::default();
        for _ in 0..5 {
            let decision = tally.credit(Method::Ark, sats(2_000), 0, DESIGNED);
            assert!(decision.counted);
            tally = decision.tally;
        }
        assert!(!tally.credit(Method::Ark, sats(2_000), 0, DESIGNED).counted);
        // Lightning still counts.
        assert!(
            tally
                .credit(Method::Lightning, sats(2_000), 0, DESIGNED)
                .counted
        );
    }

    #[test]
    fn the_requests_vtxo_limits_decide() {
        let lax = VtxoLimits {
            min: sats(330),
            max: None,
        };
        let mut tally = Tally::default();
        for _ in 0..10 {
            let decision = tally.credit(Method::Ark, sats(500), 0, lax);
            assert!(decision.counted);
            tally = decision.tally;
        }
        assert_eq!((tally.total, tally.vtxos), (5_000, 10));
        assert!(!tally.credit(Method::Ark, sats(329), 0, lax).counted);
    }

    #[test]
    fn the_cheer_is_delivered_once_on_reaching_min() {
        let first = Tally::default().credit(Method::Ark, sats(2_000), 5_000, DESIGNED);
        assert!(first.counted && !first.alert);
        assert_eq!(first.tally.status(), ReceiptStatus::BelowMin);
        let second = first
            .tally
            .credit(Method::Ark, sats(3_000), 5_000, DESIGNED);
        assert!(second.alert);
        assert_eq!(second.tally.status(), ReceiptStatus::Accepted);
        let third = second
            .tally
            .credit(Method::Ark, sats(3_000), 5_000, DESIGNED);
        assert!(third.counted && !third.alert);
        assert_eq!(third.tally.status(), ReceiptStatus::Accepted);
    }

    #[test]
    fn a_counted_method_raises_the_min_until_accepted() {
        // Lightning's min is higher than Ark's.
        let ark = Tally::default().credit(Method::Ark, sats(2_000), 3_000, DESIGNED);
        let lightning = ark
            .tally
            .credit(Method::Lightning, sats(1_500), 4_000, DESIGNED);
        assert_eq!(lightning.tally.total, 3_500);
        assert!(!lightning.alert, "short of Lightning's min");
        let accepted = lightning
            .tally
            .credit(Method::Ark, sats(1_000), 3_000, DESIGNED);
        assert!(accepted.alert);
        // Accepted is final, whatever min a later payment's method has.
        let later = accepted
            .tally
            .credit(Method::Lightning, sats(1), 1_000_000, DESIGNED);
        assert_eq!(later.tally.status(), ReceiptStatus::Accepted);
        // An ignored payment's method doesn't raise the min.
        let ignored = Tally::default().credit(Method::Ark, sats(10), 1_000_000, DESIGNED);
        assert_eq!(ignored.tally.min, 0);
    }

    #[test]
    fn fiat_is_credited_in_proportion() {
        let requested = usd("5.00");
        let credit = |paid| credited(&requested, sats(paid), sats(4762)).unwrap();
        assert_eq!(credit(4762), requested, "exact");
        assert_eq!(credit(2381), usd("2.50"));
        // 5 × 2000 / 4762 = 2.0999…
        assert_eq!(credit(2000), usd("2.10"));
        // 5 × 9524 / 4762 = 10
        assert_eq!(credit(9524), usd("10"));
        // Half a cent rounds up: 5 × 4763 / 4762 = 5.00105
        assert_eq!(credit(4763), usd("5.00"));
        assert_eq!(
            credited(&usd("1"), sats(1), sats(200)).unwrap(),
            usd("0.01")
        );
        assert_eq!(credited(&usd("1"), sats(1), sats(201)).unwrap(), usd("0"));
    }

    #[test]
    fn fiat_rounds_to_the_currency() {
        let jpy = Amount::parse("750", "JPY").unwrap();
        assert_eq!(
            credited(&jpy, sats(1000), sats(3000)).unwrap(),
            Amount::parse("250", "JPY").unwrap()
        );
        // More decimals than the currency has are kept only when paid in full.
        let fine = usd("5.001");
        assert_eq!(credited(&fine, sats(4762), sats(4762)).unwrap(), fine);
        assert_eq!(
            credited(&fine, sats(4761), sats(4762)).unwrap(),
            usd("5.00")
        );
        // A code with no minor units keeps the request's decimals.
        assert_eq!(Currency::from_code("XAU").unwrap().minor_units(), None);
        let xau = Amount::parse("0.0125", "XAU").unwrap();
        assert_eq!(
            credited(&xau, sats(1), sats(3)).unwrap(),
            Amount::parse("0.0042", "XAU").unwrap()
        );
    }

    #[test]
    fn btc_is_credited_as_paid() {
        let requested = Amount::Btc(sats(2100));
        assert_eq!(
            credited(&requested, sats(1000), sats(2100)).unwrap(),
            Amount::Btc(sats(1000))
        );
    }
}
