//! Sending the streamer's funds out: to a Lightning invoice, an Ark address
//! or an on-chain address, or a BIP 321 URI with any of them. Only the
//! streamer's own app calls this, after they confirm a [`Quote`]; nothing
//! reachable from the endpoint or a relay does (`cheerflow-wallet.md`
//! §1.2).
//!
//! On-chain sends are Ark offboards: they spend VTXOs, not the on-chain
//! wallet. Lightning addresses, LNURL and BOLT 12 offers are refused for
//! now: the first two would fetch from whatever domain the destination
//! names.

use std::fmt;

use anyhow::Context;
use bark::Wallet;
use bark::actions::lightning::pay::LightningSendState;
use bark::payment_request::{
    PaymentInitOutput, PaymentMethod, PaymentMethodParsingError, PaymentRequest,
};
use bitcoin::Amount;
use tokio::sync::{mpsc, oneshot};

use crate::run::{Command, WalletReply};

/// How a payment goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Lightning,
    Ark,
    /// An offboard, to an on-chain address.
    Onchain,
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Kind::Lightning => "Lightning",
            Kind::Ark => "Ark",
            Kind::Onchain => "on-chain",
        })
    }
}

/// A payment worked out but not made: what the streamer confirms.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quote {
    pub kind: Kind,
    /// The invoice or address paid, as Bark reads it.
    pub destination: String,
    /// What the recipient gets, in sats.
    pub amount: u64,
    /// The Ark server's fee, in sats; on-chain, the transaction's too.
    pub fee: u64,
    /// `amount` plus `fee`: what leaves the wallet.
    pub total: u64,
    /// The BIP 321 label or message, if any, to show.
    pub note: Option<String>,
    method: PaymentMethod,
    /// The amount to pass Bark: none for an invoice that has its own.
    input: Option<Amount>,
}

/// What [`send`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sent {
    pub kind: Kind,
    pub amount: u64,
    pub fee: u64,
    /// The on-chain transaction's id, the Lightning payment hash, or the Ark
    /// payment's movement id.
    pub reference: String,
}

/// Works out paying `destination`: `amount`, in sats, must be given unless the
/// destination carries one, and must match it if both do. Fails, saying
/// why in words for the streamer, for a destination on another network, an
/// unsupported kind, or more than the spendable balance.
pub async fn quote(
    wallet: &Wallet,
    destination: &str,
    amount: Option<u64>,
) -> anyhow::Result<Quote> {
    let amount = amount.map(Amount::from_sat);
    let destination = destination.trim();
    anyhow::ensure!(!destination.is_empty(), "Paste an invoice or an address.");
    let parsed = wallet.parse_payment_request(destination).await;
    let usable_in = |request: &PaymentRequest| {
        request
            .options
            .iter()
            .any(|option| option.errors.is_empty() && kind_of(&option.method).is_some())
    };
    let request = match parsed {
        Ok(request) if usable_in(&request) => request,
        // Bark 0.9 reads a BIP 321 URI's addresses only from its `bc=` and
        // `tb=` parameters, not the usual `bitcoin:<address>?...`.
        parsed => match uri_address(destination) {
            Some((address, params)) => {
                let mut request = wallet
                    .parse_payment_request(address)
                    .await
                    .map_err(|error| unpayable(&error))?;
                request.amount = params.amount;
                request.label = params.label;
                request.message = params.message;
                request
            }
            None => match parsed {
                Ok(request) => request,
                Err(error) => return Err(unpayable(&error)),
            },
        },
    };
    let usable = |kind: Kind| {
        request
            .options
            .iter()
            .filter(|option| option.errors.is_empty())
            .find(|option| kind_of(&option.method) == Some(kind))
    };
    let network = wallet.network().await?;
    // Bark's own preference: Ark, then Lightning, then on-chain.
    let Some(option) = usable(Kind::Ark)
        .or_else(|| usable(Kind::Lightning))
        .or_else(|| usable(Kind::Onchain))
    else {
        let elsewhere = request.options.iter().any(|option| {
            option
                .errors
                .iter()
                .any(|error| matches!(error, PaymentMethodParsingError::NetworkMismatch))
        });
        anyhow::bail!(if elsewhere {
            format!("That's for another network than this wallet's, {network}.")
        } else {
            "Cheerflow can only pay Lightning invoices, Ark addresses and on-chain addresses for now."
                .to_owned()
        });
    };
    let kind = kind_of(&option.method).expect("filtered above");
    if let PaymentMethod::Bitcoin(address) = &option.method {
        address.clone().require_network(network).map_err(|_| {
            anyhow::anyhow!("That's for another network than this wallet's, {network}.")
        })?;
    }

    let given = match (amount, request.amount) {
        (Some(typed), Some(asked)) if typed != asked => anyhow::bail!(
            "The payment request asks for {} sats; leave the amount empty or make it the same.",
            asked.to_sat()
        ),
        (typed, asked) => typed.or(asked),
    };
    let (amount, input) = match &option.method {
        PaymentMethod::Invoice(invoice) => {
            let amount = invoice.get_payment_amount(given).map_err(|error| {
                anyhow::anyhow!("That invoice can't be paid with this amount: {error}.")
            })?;
            // An invoice with an amount of its own takes none.
            let input = invoice.amount_msat().is_none().then_some(amount);
            (amount, input)
        }
        _ => {
            let amount = given.context("Type the amount to send.")?;
            (amount, Some(amount))
        }
    };
    anyhow::ensure!(amount > Amount::ZERO, "The amount must be more than 0.");

    let estimate = wallet
        .estimate_payment_fee(option, amount)
        .await
        .context("Couldn't work out the fee")?;
    let spendable = wallet.balance().await?.spendable;
    anyhow::ensure!(
        estimate.gross_amount <= spendable,
        "That's {} sats with the fee, and {} sats can be spent now.",
        estimate.gross_amount.to_sat(),
        spendable.to_sat()
    );
    Ok(Quote {
        kind,
        destination: describe(&option.method),
        amount: amount.to_sat(),
        fee: estimate.fee.to_sat(),
        total: estimate.gross_amount.to_sat(),
        note: request.label.clone().or_else(|| request.message.clone()),
        method: option.method.clone(),
        input,
    })
}

/// Makes the payment `quote` describes, waiting until a Lightning payment
/// succeeds or fails, which is an error. Bark checks the funds again; the fee may differ a
/// little from the quote's if the wallet changed meanwhile.
pub async fn send(wallet: &Wallet, quote: &Quote) -> anyhow::Result<Sent> {
    let output = wallet
        .send_payment(&quote.method, quote.input, None::<&str>, true)
        .await?;
    let reference = match output {
        PaymentInitOutput::Onchain(txid) => txid.to_string(),
        PaymentInitOutput::Lightning(invoice) => {
            // Bark returns once the payment is done, paid or not: a failed
            // one is revoked, its funds back in the wallet.
            let hash = invoice.payment_hash();
            match wallet.lightning_send_state(hash).await? {
                LightningSendState::Paid(_) => hash.to_string(),
                LightningSendState::InProgress(_) => anyhow::bail!(
                    "The Lightning payment is still going through; check the balance in a while before trying again."
                ),
                LightningSendState::Unknown => anyhow::bail!(
                    "The Lightning payment failed, and its funds are back in the wallet."
                ),
            }
        }
        PaymentInitOutput::Ark(movement) => movement.to_string(),
    };
    Ok(Sent {
        kind: quote.kind,
        amount: quote.amount,
        fee: quote.fee,
        reference,
    })
}

/// The wallet the loop runs ([`Command::Wallet`]), to quote and send beside
/// it.
pub async fn wallet(commands: &mpsc::Sender<Command>) -> anyhow::Result<Wallet> {
    let (reply, answer) = oneshot::channel();
    commands
        .send(Command::Wallet(WalletReply(reply)))
        .await
        .map_err(|_| anyhow::anyhow!("the service has stopped"))?;
    answer
        .await
        .map_err(|_| anyhow::anyhow!("the service has stopped"))
}

/// Typed sats, as a whole number with any grouping (`21,000`); `None` if
/// empty.
pub fn parse_sats(typed: &str) -> anyhow::Result<Option<u64>> {
    let digits: String = typed
        .chars()
        .filter(|c| !matches!(c, ',' | '_' | ' ' | '\u{a0}'))
        .collect();
    if digits.is_empty() {
        return Ok(None);
    }
    digits
        .parse::<u64>()
        .map(Some)
        .map_err(|_| anyhow::anyhow!("Type the amount in sats, as a whole number."))
}

fn unpayable(error: &anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!(
        "That isn't an invoice or address Cheerflow can pay on this network ({error:#})."
    )
}

/// A BIP 321 URI's parameters that matter for paying its address.
#[derive(Debug, Default, PartialEq, Eq)]
struct UriParams {
    amount: Option<Amount>,
    label: Option<String>,
    message: Option<String>,
}

/// The address in a `bitcoin:<address>?...` URI, and its amount (in BTC),
/// label and message; `None` if it isn't one, or has no address there.
fn uri_address(uri: &str) -> Option<(&str, UriParams)> {
    let scheme = uri.get(..8)?;
    if !scheme.eq_ignore_ascii_case("bitcoin:") {
        return None;
    }
    let rest = &uri[8..];
    let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
    if address.is_empty() {
        return None;
    }
    let mut params = UriParams::default();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decode(value);
        match key.to_ascii_lowercase().as_str() {
            "amount" => {
                params.amount =
                    Some(Amount::from_str_in(&value, bitcoin::Denomination::Bitcoin).ok()?);
            }
            "label" => params.label = Some(value),
            "message" => params.message = Some(value),
            _ => {}
        }
    }
    Some((address, params))
}

/// `%XX` escapes decoded, and `+` left as it is (BIP 321 uses `%20`).
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn kind_of(method: &PaymentMethod) -> Option<Kind> {
    match method {
        PaymentMethod::Invoice(_) => Some(Kind::Lightning),
        PaymentMethod::Ark(_) => Some(Kind::Ark),
        PaymentMethod::Bitcoin(_) => Some(Kind::Onchain),
        _ => None,
    }
}

fn describe(method: &PaymentMethod) -> String {
    match method {
        PaymentMethod::Invoice(invoice) => invoice.to_string(),
        PaymentMethod::Ark(address) => address.to_string(),
        PaymentMethod::Bitcoin(address) => address.clone().assume_checked().to_string(),
        other => other.type_str().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_uris_own_address() {
        let (address, params) =
            uri_address("BITCOIN:bc1qexample?amount=0.0004&label=Savings%20jar&message=hi&ark=x")
                .unwrap();
        assert_eq!(address, "bc1qexample");
        assert_eq!(
            params,
            UriParams {
                amount: Some(Amount::from_sat(40_000)),
                label: Some("Savings jar".to_owned()),
                message: Some("hi".to_owned()),
            }
        );
        assert_eq!(
            uri_address("bitcoin:bc1qexample").unwrap().1,
            UriParams::default()
        );
        // Only the parameters, or not a URI: left to Bark.
        assert!(uri_address("bitcoin:?lightning=lnbc1").is_none());
        assert!(uri_address("bc1qexample").is_none());
        assert!(uri_address("bitcoin:bc1q?amount=lots").is_none());
    }

    #[test]
    fn reads_typed_sats() {
        assert_eq!(parse_sats("").unwrap(), None);
        assert_eq!(parse_sats("  ").unwrap(), None);
        assert_eq!(parse_sats("21000").unwrap(), Some(21_000));
        assert_eq!(parse_sats("21,000").unwrap(), Some(21_000));
        assert_eq!(parse_sats(" 1 000 000 ").unwrap(), Some(1_000_000));
        assert!(parse_sats("0.5").is_err());
        assert!(parse_sats("-5").is_err());
        assert!(parse_sats("5k").is_err());
    }
}
