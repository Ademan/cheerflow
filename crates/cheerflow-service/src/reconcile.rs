//! Bringing the ledger into agreement with Bark (`ledger-and-recovery.md`
//! §6). Every step reads Bark's full state, so running one twice changes
//! nothing the second time.

use bark::Wallet;
use bark::movement::{Movement, MovementStatus, PaymentMethod};
use bark::subsystem::Subsystem;
use cheerflow_proto::method::Method;
use nostr::types::Timestamp;

use crate::ledger::{BarkStatus, DestinationState, IncomingMovement, Ledger, ReceivedOn};

/// How long after an invoice's expiry its request expires and its Lightning
/// receive is cancelled (`cheerflow-wallet.md` §3.7; the NIP allows up to
/// 120 s).
pub const EXPIRY_GRACE: u64 = 60;

/// One steady-state pass (`ledger-and-recovery.md` §6 steps 3 to 6, less the
/// pool): record payments, expire requests, then cancel the Lightning
/// receives that leaves unwanted.
pub async fn pass(wallet: &Wallet, ledger: &mut Ledger, now: Timestamp) -> anyhow::Result<()> {
    payments(wallet, ledger, now).await?;
    ledger.expire(now, EXPIRY_GRACE)?;
    lightning_receives(wallet, ledger, now).await?;
    Ok(())
}

/// What [`lightning_receives`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Cancels {
    pub cancelled: u32,
    /// Bark refused, typically because the payment was already arriving.
    /// Recorded as events; the payment will be recorded when it completes.
    pub refused: u32,
}

/// Cancels Bark's pending Lightning receives that the ledger doesn't know
/// (crash point B) or no longer wants: paid by other means, cancelled or
/// expired (G). Destinations waiting for a cancel whose receive Bark no
/// longer has are marked cancelled.
pub async fn lightning_receives(
    wallet: &Wallet,
    ledger: &mut Ledger,
    now: Timestamp,
) -> anyhow::Result<Cancels> {
    let mut cancels = Cancels::default();
    let mut pending = Vec::new();
    for receive in wallet.pending_lightning_receives().await? {
        let hash = receive.payment_hash.to_string();
        let wanted = matches!(
            ledger.lightning_state(&hash)?,
            Some(DestinationState::Active | DestinationState::Paid)
        );
        if wanted {
            pending.push(hash);
            continue;
        }
        match wallet.cancel_lightning_receive(receive.payment_hash).await {
            Ok(()) => {
                ledger.receive_cancelled(&hash, now)?;
                cancels.cancelled += 1;
            }
            Err(error) => {
                ledger.receive_cancel_failed(&hash, &format!("{error:#}"), now)?;
                pending.push(hash);
                cancels.refused += 1;
            }
        }
    }
    for hash in ledger.cancel_requested()? {
        if !pending.contains(&hash) {
            ledger.receive_cancelled(&hash, now)?;
        }
    }
    Ok(cancels)
}

/// Records every incoming movement in Bark's history in the ledger (step 5).
/// Returns how many payments were new or changed.
pub async fn payments(wallet: &Wallet, ledger: &mut Ledger, now: Timestamp) -> anyhow::Result<u32> {
    let mut changed = 0;
    for movement in wallet.history().await? {
        if let Some(incoming) = incoming(&movement)? {
            changed += ledger.record_movement(&incoming, now)?;
        }
    }
    Ok(changed)
}

/// The movement as an incoming payment, or `None` if it isn't one. Bark
/// fills `received_on` for Ark receives (by address) and Lightning receives
/// (by invoice). An Ark receive to a key Bark couldn't match to an address
/// has none, and is kept as one unattributed part.
fn incoming(movement: &Movement) -> anyhow::Result<Option<IncomingMovement>> {
    let mut received_on: Vec<ReceivedOn> = movement
        .received_on
        .iter()
        .filter_map(|received| {
            let (method, on) = match &received.destination {
                PaymentMethod::Ark(address) => (Method::Ark, address.to_string()),
                PaymentMethod::Invoice(invoice) => {
                    (Method::Lightning, invoice.payment_hash().to_string())
                }
                _ => return None,
            };
            Some(ReceivedOn {
                method,
                on: Some(on),
                sats: received.amount.to_sat(),
            })
        })
        .collect();
    if received_on.is_empty() {
        let is_ark_receive = movement.subsystem.name == Subsystem::ARKOOR.as_name()
            && movement.subsystem.kind == "receive";
        match u64::try_from(movement.effective_balance.to_sat()) {
            Ok(sats) if is_ark_receive && sats > 0 => received_on.push(ReceivedOn {
                method: Method::Ark,
                on: None,
                sats,
            }),
            _ => return Ok(None),
        }
    }
    let status = match movement.status {
        MovementStatus::Pending => BarkStatus::Pending,
        MovementStatus::Successful => BarkStatus::Successful,
        MovementStatus::Failed => BarkStatus::Failed,
        MovementStatus::Canceled => BarkStatus::Cancelled,
    };
    Ok(Some(IncomingMovement {
        id: movement.id.0,
        status,
        received_on,
        json: serde_json::to_string(movement)?,
    }))
}
