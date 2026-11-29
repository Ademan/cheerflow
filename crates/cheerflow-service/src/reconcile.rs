//! Bringing the ledger into agreement with Bark (`ledger-and-recovery.md`
//! §6). Every step reads Bark's full state, so running one twice changes
//! nothing the second time.

use bark::Wallet;
use bark::movement::{Movement, MovementStatus, PaymentMethod};
use bark::subsystem::Subsystem;
use cheerflow_proto::method::Method;
use nostr::types::Timestamp;

use crate::ledger::{
    BarkStatus, Credit, DestinationState, IncomingMovement, Ledger, ReceivedOn, ReceivedVtxo,
};

/// How long after an invoice's expiry its request expires and its Lightning
/// receive is cancelled (`cheerflow-wallet.md` §3.7; the NIP allows up to
/// 120 s).
pub const EXPIRY_GRACE: u64 = 60;

/// One steady-state pass (`ledger-and-recovery.md` §6 steps 3 to 6, less the
/// pool): record and credit payments, expire requests, then cancel the
/// Lightning receives that leaves unwanted. Returns the new credits.
pub async fn pass(
    wallet: &Wallet,
    ledger: &mut Ledger,
    now: Timestamp,
) -> anyhow::Result<Vec<Credit>> {
    payments(wallet, ledger, now).await?;
    let credits = ledger.credit(now)?;
    ledger.expire(now, EXPIRY_GRACE)?;
    lightning_receives(wallet, ledger, now).await?;
    Ok(credits)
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
/// The ledger knows payments by their own ids, not by movement id
/// ([`Ledger::record_movement`]). An Ark receive it has recorded already
/// isn't read from Bark again. Returns how many payments were new or
/// changed.
pub async fn payments(wallet: &Wallet, ledger: &mut Ledger, now: Timestamp) -> anyhow::Result<u32> {
    let mut changed = 0;
    for movement in wallet.history().await? {
        let vtxos = if is_ark_receive(&movement) {
            let ids: Vec<String> = movement
                .output_vtxos
                .iter()
                .map(ToString::to_string)
                .collect();
            if ledger.ark_receive_recorded(movement.id.0, bark_status(movement.status), &ids)? {
                continue;
            }
            received_vtxos(wallet, &movement).await?
        } else {
            Vec::new()
        };
        if let Some(incoming) = incoming(&movement, vtxos)? {
            changed += ledger.record_movement(&incoming, now)?;
        }
    }
    Ok(changed)
}

fn is_ark_receive(movement: &Movement) -> bool {
    movement.subsystem.name == Subsystem::ARKOOR.as_name() && movement.subsystem.kind == "receive"
}

fn is_lightning_receive(movement: &Movement) -> bool {
    movement.subsystem.name == Subsystem::LIGHTNING_RECEIVE.as_name()
        && movement.subsystem.kind == "receive"
}

fn bark_status(status: MovementStatus) -> BarkStatus {
    match status {
        MovementStatus::Pending => BarkStatus::Pending,
        MovementStatus::Successful => BarkStatus::Successful,
        MovementStatus::Failed => BarkStatus::Failed,
        MovementStatus::Canceled => BarkStatus::Cancelled,
    }
}

/// The VTXOs an Ark receive produced, each with the address it paid if the
/// wallet derived its key, found the way Bark itself fills `received_on`.
async fn received_vtxos(
    wallet: &Wallet,
    movement: &Movement,
) -> anyhow::Result<Vec<(Option<String>, ReceivedVtxo)>> {
    let mut vtxos = Vec::new();
    for &id in &movement.output_vtxos {
        let vtxo = wallet.get_vtxo_by_id(id).await?.vtxo;
        let address = match wallet.pubkey_keypair(&vtxo.user_pubkey()).await? {
            Some((index, _)) => Some(wallet.peek_address(index).await?.to_string()),
            None => None,
        };
        let received = ReceivedVtxo {
            id: id.to_string(),
            sats: vtxo.amount().to_sat(),
        };
        vtxos.push((address, received));
    }
    Ok(vtxos)
}

/// The movement as an incoming payment, or `None` if it isn't one.
///
/// An Ark receive is split by the address each of its `vtxos` paid; one to
/// a key Bark couldn't match to an address is kept in an unattributed part.
/// Otherwise the parts are Bark's `received_on`, which it fills for Ark
/// receives (by address) and Lightning receives (by invoice). An Ark or
/// Lightning receive with neither is kept as one part with no ids, which the
/// ledger records as an anomaly, not a payment: Bark 0.8.0 never makes one.
fn incoming(
    movement: &Movement,
    vtxos: Vec<(Option<String>, ReceivedVtxo)>,
) -> anyhow::Result<Option<IncomingMovement>> {
    let mut received_on: Vec<ReceivedOn> = Vec::new();
    for (on, vtxo) in vtxos {
        let part = match received_on.iter_mut().find(|part| part.on == on) {
            Some(part) => part,
            None => {
                received_on.push(ReceivedOn {
                    method: Method::Ark,
                    on,
                    sats: 0,
                    vtxos: Vec::new(),
                });
                received_on.last_mut().expect("just pushed")
            }
        };
        part.sats += vtxo.sats;
        part.vtxos.push(vtxo);
    }
    if received_on.is_empty() {
        received_on = movement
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
                    vtxos: Vec::new(),
                })
            })
            .collect();
    }
    if received_on.is_empty() {
        let method = if is_ark_receive(movement) {
            Method::Ark
        } else if is_lightning_receive(movement) {
            Method::Lightning
        } else {
            return Ok(None);
        };
        match u64::try_from(movement.effective_balance.to_sat()) {
            Ok(sats) if sats > 0 => received_on.push(ReceivedOn {
                method,
                on: None,
                sats,
                vtxos: Vec::new(),
            }),
            _ => return Ok(None),
        }
    }
    Ok(Some(IncomingMovement {
        id: movement.id.0,
        status: bark_status(movement.status),
        received_on,
        created_at: u64::try_from(movement.time.created_at.timestamp()).ok(),
        json: serde_json::to_string(movement)?,
    }))
}
