//! Refreshing out-of-round funds (`cheerflow-wallet.md` §3.12), a local
//! policy. VTXOs received out of round (arkoor: Ark payments from other
//! users, and Lightning receives) depend on their earlier holders and the
//! server until a round refreshes them. The service refreshes them once
//! paused ("end of stream") above a lower threshold, and while accepting
//! above a higher one, and tells the app how much is waiting.

use std::collections::HashMap;

use bark::Wallet;
use bark::ark::VtxoId;
use bark::vtxo::WalletVtxo;

use crate::ledger::Ledger;
use crate::user_value::{RefreshOnPause, RefreshWhileAccepting};

/// The default lower threshold, in sats: refresh once paused above it, and
/// warn about waiting funds above it.
pub const ON_PAUSE: u64 = 10_000;
/// The default higher threshold: refresh while accepting above it.
pub const WHILE_ACCEPTING: u64 = 250_000;
/// The least a threshold can be: below it a refresh would cost about as
/// much as it secures.
pub const LEAST: u64 = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Thresholds {
    pub on_pause: u64,
    pub while_accepting: u64,
}

impl Default for Thresholds {
    fn default() -> Thresholds {
        Thresholds {
            on_pause: ON_PAUSE,
            while_accepting: WHILE_ACCEPTING,
        }
    }
}

impl Thresholds {
    pub fn read(ledger: &Ledger) -> anyhow::Result<Thresholds> {
        Ok(Thresholds {
            on_pause: ledger.user_value(RefreshOnPause)?,
            while_accepting: ledger.user_value(RefreshWhileAccepting)?,
        })
    }

    /// Whether `waiting` sats out of round are due for a refresh now.
    pub fn due(&self, waiting: u64, accepting: bool) -> bool {
        waiting
            > if accepting {
                self.while_accepting
            } else {
                self.on_pause
            }
    }

    /// What's wrong with these thresholds, for the streamer.
    pub fn check(&self) -> Result<(), String> {
        if self.on_pause < LEAST || self.while_accepting < LEAST {
            return Err(format!("A threshold is at least {LEAST} sats."));
        }
        if self.on_pause > self.while_accepting {
            return Err("The threshold when paused is at most the one while accepting.".to_owned());
        }
        Ok(())
    }
}

/// Which of the wallet's spendable VTXOs came out of round: any with an
/// arkoor step in their history. A VTXO's history never changes, so each is
/// looked at once.
#[derive(Default)]
pub struct OutOfRound {
    known: HashMap<VtxoId, bool>,
}

impl OutOfRound {
    pub async fn vtxos(&mut self, wallet: &Wallet) -> anyhow::Result<Vec<WalletVtxo>> {
        let spendable = wallet.spendable_vtxos().await?;
        let mut out = Vec::new();
        let mut known = HashMap::with_capacity(spendable.len());
        for vtxo in spendable {
            let id = vtxo.vtxo.id();
            let oor = match self.known.get(&id) {
                Some(oor) => *oor,
                None => !wallet
                    .get_full_vtxo(id)
                    .await?
                    .past_arkoor_pubkeys()
                    .is_empty(),
            };
            known.insert(id, oor);
            if oor {
                out.push(vtxo);
            }
        }
        // Spent ones go.
        self.known = known;
        Ok(out)
    }
}

/// Sats in `vtxos`.
pub fn total(vtxos: &[WalletVtxo]) -> u64 {
    vtxos.iter().map(|vtxo| vtxo.vtxo.amount().to_sat()).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refreshes_above_the_moment_s_threshold() {
        let thresholds = Thresholds::default();
        assert!(!thresholds.due(ON_PAUSE, false));
        assert!(thresholds.due(ON_PAUSE + 1, false));
        assert!(
            !thresholds.due(ON_PAUSE + 1, true),
            "accepting: the higher one"
        );
        assert!(thresholds.due(WHILE_ACCEPTING + 1, true));
    }

    #[test]
    fn checks_thresholds() {
        assert!(Thresholds::default().check().is_ok());
        let low = Thresholds {
            on_pause: 999,
            while_accepting: 250_000,
        };
        assert!(low.check().is_err());
        let backwards = Thresholds {
            on_pause: 300_000,
            while_accepting: 250_000,
        };
        assert!(backwards.check().is_err());
    }
}
