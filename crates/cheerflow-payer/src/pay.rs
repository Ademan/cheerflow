//! The pay screen (`cheerflow-spa.md` §3.8): what each tab's QR, copy
//! button and "open in wallet" link carry, the Ark advice, and the
//! countdown that withdraws the QR before the invoice expires.

use cheerflow_proto::amount::{Amount, Sats};
use cheerflow_proto::endpoint::{Endpoint, VtxoLimits};
use cheerflow_proto::reply::{Bolt11, Quote};
use lightning_invoice::Bolt11InvoiceDescriptionRef;
use nostr::types::Timestamp;

use crate::form::describe_amount;
use crate::verify::Checked;

/// How long before its expiry an invoice's QR is withdrawn, in seconds.
pub const WITHDRAW_BEFORE: u64 = 30;

/// A way to pay, one tab of the pay screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    /// The BIP-321 URI with every destination; offered when there is more
    /// than one.
    Combined,
    /// The BOLT11 invoice alone.
    Lightning,
    /// One Ark address, by its place in [`Checked::ark`].
    Ark(usize),
}

/// The tabs for `checked`, the default first: the combined QR while the
/// default waits for the Phase 0 wallet matrix (`cheerflow-spa.md` §4).
pub fn tabs(checked: &Checked) -> Vec<Tab> {
    let mut tabs = Vec::new();
    if usize::from(checked.lightning.is_some()) + checked.ark.len() > 1 {
        tabs.push(Tab::Combined);
    }
    if checked.lightning.is_some() {
        tabs.push(Tab::Lightning);
    }
    tabs.extend((0..checked.ark.len()).map(Tab::Ark));
    tabs
}

impl Tab {
    /// The tab's name. One Ark server in the pilot and MVP, so its label
    /// is only added when there are several.
    pub fn label(&self, checked: &Checked) -> String {
        match self {
            Tab::Combined => "Any wallet".to_owned(),
            Tab::Lightning => "Lightning only".to_owned(),
            Tab::Ark(_) if checked.ark.len() == 1 => "Ark".to_owned(),
            Tab::Ark(i) => match checked.ark.get(*i).and_then(|ark| ark.label.as_ref()) {
                Some(label) => format!("Ark: {label}"),
                None => format!("Ark {}", i + 1),
            },
        }
    }
}

/// What one tab offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destination {
    /// For the QR code.
    pub qr: String,
    /// For the copy button.
    pub copy: String,
    /// The "open in wallet" link.
    pub open: String,
}

/// What `tab` offers, if `checked` has it, for `due`: the invoice's
/// amount, or what is left of it after a partial payment.
pub fn destination(checked: &Checked, tab: Tab, due: Sats) -> Option<Destination> {
    let amount = due;
    match tab {
        Tab::Combined => {
            let ark: Vec<&str> = checked.ark.iter().map(|a| a.address.as_str()).collect();
            // A Lightning invoice is for its own amount: only offered whole.
            let lightning = checked
                .lightning
                .as_ref()
                .filter(|_| due == checked.invoice.amount);
            let uri = bip321_uri(amount, lightning, &ark);
            Some(Destination {
                qr: uri.clone(),
                copy: uri.clone(),
                open: uri,
            })
        }
        Tab::Lightning => {
            let bolt11 = checked.lightning.as_ref()?.as_str();
            Some(Destination {
                // Bech32 is case-insensitive, and upper case fits a QR
                // code's denser alphanumeric mode.
                qr: bolt11.to_uppercase(),
                copy: bolt11.to_owned(),
                open: format!("lightning:{bolt11}"),
            })
        }
        Tab::Ark(i) => {
            let address = checked.ark.get(i)?.address.as_str();
            Some(Destination {
                // The address alone: the amount is shown beside it. Whether
                // Ark wallets read the URI form is for the Phase 0 matrix.
                qr: address.to_owned(),
                copy: address.to_owned(),
                open: bip321_uri(amount, None, &[address]),
            })
        }
    }
}

/// `bitcoin:?amount=<BTC>&lightning=<bolt11>&ark=<address>…`, with no
/// on-chain address.
pub fn bip321_uri(amount: Sats, lightning: Option<&Bolt11>, ark: &[&str]) -> String {
    let mut uri = bip321::Bip321Uri::<ArkParams>::new();
    uri.set_amount(bitcoin::Amount::from_sat(amount.get()))
        .expect("an invoice's amount is at most 21 million BTC");
    if let Some(bolt11) = lightning {
        uri.push_lightning(bolt11.invoice().clone(), false);
    }
    uri.extensions_mut()
        .0
        .extend(ark.iter().map(|address| address.to_string()));
    uri.to_string()
}

/// The `ark=` parameters of a BIP-321 URI.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ArkParams(Vec<String>);

impl bip321::ExtensionHandler for ArkParams {
    fn handle_param(
        &mut self,
        key: &str,
        value: &str,
        _required: bool,
    ) -> Result<bool, bip321::Bip321Error> {
        if key == "ark" {
            self.0.push(value.to_owned());
            return Ok(true);
        }
        Ok(false)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn serialize_params(&self) -> Vec<(String, String)> {
        self.0
            .iter()
            .map(|address| ("ark".to_owned(), address.clone()))
            .collect()
    }
}

/// The description the viewer's wallet shows for the Lightning invoice,
/// e.g. `Cheer for Alice #K3F9Q`, to match it there. `None` for a
/// description hash.
pub fn bolt11_description(bolt11: &Bolt11) -> Option<String> {
    match bolt11.invoice().description() {
        Bolt11InvoiceDescriptionRef::Direct(description) => Some(description.to_string()),
        Bolt11InvoiceDescriptionRef::Hash(_) => None,
    }
}

/// Advice next to an Ark address when the endpoint sets VTXO limits: the
/// payer's wallet decides how it splits a payment, so the page can only
/// advise.
pub fn ark_advice(endpoint: &Endpoint) -> Option<String> {
    if endpoint.min_vtxo.is_none() && endpoint.max_vtxos.is_none() {
        return None;
    }
    let mut advice = "Pay from Ark in one payment.".to_owned();
    if let Some(min) = endpoint
        .min_vtxo
        .filter(|min| *min > VtxoLimits::DEFAULT_MIN)
    {
        let min = describe_amount(&Amount::Btc(min));
        advice.push_str(&format!(
            " If your wallet splits it, pieces under {min} don't count."
        ));
    }
    Some(advice)
}

/// A quote for the viewer: `1 BTC = 100000.00 USD (kraken, 2 min ago)`.
pub fn describe_quote(quote: &Quote, now: Timestamp) -> String {
    let age = now.as_secs().saturating_sub(quote.timestamp.as_secs());
    let age = match age {
        0..60 => "just now".to_owned(),
        60..3600 => format!("{} min ago", age / 60),
        _ => format!("{} h ago", age / 3600),
    };
    let sources = quote.sources.trim();
    let detail = if sources.is_empty() {
        age
    } else {
        format!("{sources}, {age}")
    };
    format!(
        "1 BTC = {} {} ({detail})",
        quote.rate.to_value_string(),
        quote.currency.code()
    )
}

/// The time left to pay, counted from when the invoice arrived on the
/// page's monotonic clock, so a wrong local clock doesn't matter. The
/// invoice's own `expiration − created_at` gives its validity: how long
/// payments count towards the request, Ark ones included. The Lightning
/// invoice in it has an expiry of its own, set by whoever made it (the Ark
/// server, for Bark), measured the same way: when it comes first, only
/// Lightning goes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Countdown {
    validity: u64,
    /// The Lightning invoice's, if there is one.
    lightning_validity: Option<u64>,
    /// Seconds on the page's monotonic clock.
    arrived: f64,
}

impl Countdown {
    pub fn new(checked: &Checked, arrived: f64) -> Countdown {
        let created_at = checked.created_at.as_secs();
        let lightning_validity = checked.invoice.bolt11.as_ref().map(|bolt11| {
            let invoice = bolt11.invoice();
            (invoice.duration_since_epoch() + invoice.expiry_time())
                .as_secs()
                .saturating_sub(created_at)
        });
        Countdown {
            validity: checked
                .invoice
                .expiration
                .as_secs()
                .saturating_sub(created_at),
            lightning_validity,
            arrived,
        }
    }

    /// Whole seconds until the invoice expires, at `now` on the same clock
    /// as `arrived`.
    pub fn remaining(&self, now: f64) -> u64 {
        self.left(self.validity, now)
    }

    /// Whether the Lightning invoice is still offered: withdrawn
    /// [`WITHDRAW_BEFORE`] seconds before its own expiry. With none, as the
    /// invoice as a whole ([`Countdown::payable`] decides that).
    pub fn lightning_payable(&self, now: f64) -> bool {
        self.lightning_validity
            .is_none_or(|validity| self.left(validity, now) > WITHDRAW_BEFORE)
    }

    fn left(&self, validity: u64, now: f64) -> u64 {
        let elapsed = (now - self.arrived).max(0.0);
        (validity as f64 - elapsed).max(0.0).ceil() as u64
    }

    /// Whether the QR is still shown: withdrawn [`WITHDRAW_BEFORE`] seconds
    /// before expiry.
    pub fn payable(&self, now: f64) -> bool {
        self.remaining(now) > WITHDRAW_BEFORE
    }

    /// The time left to pay before the QR is withdrawn, as `m:ss`.
    pub fn describe(&self, now: f64) -> String {
        let left = self.remaining(now).saturating_sub(WITHDRAW_BEFORE);
        format!("{}:{:02}", left / 60, left % 60)
    }
}

#[cfg(test)]
mod tests {
    use cheerflow_proto::reply::ArkDestination;

    use super::*;
    use crate::verify::tests::{CREATED, checked, endpoint_with};

    #[test]
    fn the_combined_tab_comes_first_when_there_is_a_choice() {
        let both = checked();
        assert_eq!(tabs(&both), [Tab::Combined, Tab::Lightning, Tab::Ark(0)]);
        let mut lightning = checked();
        lightning.ark.clear();
        assert_eq!(tabs(&lightning), [Tab::Lightning]);
        let mut ark = checked();
        ark.lightning = None;
        assert_eq!(tabs(&ark), [Tab::Ark(0)]);
        ark.ark.push(ArkDestination {
            address: "ark1second".to_owned(),
            label: Some("Second".to_owned()),
        });
        assert_eq!(tabs(&ark), [Tab::Combined, Tab::Ark(0), Tab::Ark(1)]);
        assert_eq!(Tab::Ark(0).label(&ark), "Ark 1");
        assert_eq!(Tab::Ark(1).label(&ark), "Ark: Second");
        assert_eq!(Tab::Ark(0).label(&both), "Ark");
    }

    #[test]
    fn the_combined_uri_carries_every_destination() {
        let checked = checked();
        let bolt11 = checked.lightning.as_ref().unwrap().as_str();
        let combined = destination(&checked, Tab::Combined, checked.invoice.amount).unwrap();
        assert_eq!(
            combined.qr,
            format!("bitcoin:?amount=0.000021&lightning={bolt11}&ark=ark1example")
        );
        assert_eq!(combined.open, combined.qr);
        // It reads back.
        let parsed: bip321::Bip321Uri<ArkParams> = combined.qr.parse().unwrap();
        assert_eq!(parsed.amount().unwrap().to_sat(), 2_100);
        assert_eq!(parsed.lightning()[0].inner().to_string(), bolt11);
        assert_eq!(parsed.extensions().0, ["ark1example"]);
    }

    #[test]
    fn single_tabs_carry_their_destination() {
        let checked = checked();
        let bolt11 = checked.lightning.as_ref().unwrap().as_str();
        let lightning = destination(&checked, Tab::Lightning, checked.invoice.amount).unwrap();
        assert_eq!(lightning.qr, bolt11.to_uppercase());
        assert_eq!(lightning.copy, bolt11);
        assert_eq!(lightning.open, format!("lightning:{bolt11}"));
        let ark = destination(&checked, Tab::Ark(0), checked.invoice.amount).unwrap();
        assert_eq!(ark.qr, "ark1example");
        assert_eq!(ark.open, "bitcoin:?amount=0.000021&ark=ark1example");
        assert_eq!(
            destination(&checked, Tab::Ark(1), checked.invoice.amount),
            None
        );
    }

    #[test]
    fn shows_the_lightning_description() {
        let checked = checked();
        assert_eq!(
            bolt11_description(checked.lightning.as_ref().unwrap()).as_deref(),
            Some("cheer")
        );
    }

    #[test]
    fn advises_on_ark_only_when_the_endpoint_sets_limits() {
        let ark = ["method", "ark"];
        assert_eq!(ark_advice(&endpoint_with(&[&ark])), None);
        // The pilot's limits.
        assert_eq!(
            ark_advice(&endpoint_with(&[
                &ark,
                &["max_vtxos", "5"],
                &["min_vtxo", "0", "BTC"]
            ]))
            .as_deref(),
            Some("Pay from Ark in one payment.")
        );
        assert_eq!(
            ark_advice(&endpoint_with(&[&ark, &["min_vtxo", "0.00001", "BTC"]])).as_deref(),
            Some(
                "Pay from Ark in one payment. If your wallet splits it, pieces under 1,000 \
                 sats don't count."
            )
        );
    }

    #[test]
    fn describes_a_quote() {
        let quote = checked().invoice.quotes[0].clone();
        assert_eq!(
            describe_quote(&quote, Timestamp::from_secs(CREATED + 150)),
            "1 BTC = 100000 USD (fixed, 2 min ago)"
        );
        assert_eq!(
            describe_quote(&quote, Timestamp::from_secs(CREATED - 5)),
            "1 BTC = 100000 USD (fixed, just now)"
        );
    }

    #[test]
    fn the_qr_is_withdrawn_30_seconds_before_expiry() {
        // Valid for 600 s, arriving at 1,000 s on the page's clock.
        let countdown = Countdown::new(&checked(), 1_000.0);
        assert_eq!(countdown.remaining(1_000.0), 600);
        assert_eq!(countdown.describe(1_000.0), "9:30");
        assert!(countdown.payable(1_569.5));
        assert_eq!(countdown.describe(1_569.5), "0:01");
        assert!(!countdown.payable(1_570.0));
        assert_eq!(countdown.describe(1_570.0), "0:00");
        assert_eq!(countdown.remaining(5_000.0), 0);
        // A clock that steps back doesn't add time.
        assert_eq!(countdown.remaining(900.0), 600);
        // The Lightning invoice's own expiry, an hour, comes later: it's
        // offered as long as the invoice is.
        assert!(countdown.lightning_payable(1_570.0));
    }

    #[test]
    fn lightning_goes_alone_when_its_own_invoice_expires_first() {
        use lightning_invoice::Currency as LnNetwork;

        let mut short = checked();
        short.invoice.bolt11 = Some(crate::verify::tests::bolt11_expiring(
            LnNetwork::Bitcoin,
            2_100,
            Some(300),
        ));
        let countdown = Countdown::new(&short, 1_000.0);
        assert!(countdown.lightning_payable(1_269.5));
        assert!(
            !countdown.lightning_payable(1_270.0),
            "30 s before its expiry"
        );
        assert!(
            countdown.payable(1_270.0),
            "Ark still counts until the invoice expires"
        );
        assert_eq!(countdown.remaining(1_270.0), 330);

        let mut none = checked();
        none.invoice.bolt11 = None;
        assert!(Countdown::new(&none, 1_000.0).lightning_payable(5_000.0));
    }
}
