//! Bringing the ledger into agreement with Bark (`ledger-and-recovery.md`
//! §6). Every step reads Bark's full state, so running one twice changes
//! nothing the second time.

use bark::Wallet;
use bark::movement::{Movement, MovementStatus, PaymentMethod};
use bark::subsystem::Subsystem;
use cheerflow_proto::method::Method;
use nostr::types::Timestamp;

use crate::ledger::{BarkStatus, IncomingMovement, Ledger, ReceivedOn};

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
