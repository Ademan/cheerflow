//! What quitting now would leave undone (`cheerflow-wallet.md` §2.4,
//! §3.12): funds received out of round and not yet refreshed, a refresh
//! under way, Lightning cheers still being claimed. The service thread keeps
//! it current in a shared [`Risk`], which the tray's Quit reads even while
//! the window is hidden and Dioxus runs no tasks.

use crate::state::group;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Risk {
    /// Sats received out of round, waiting for a refresh.
    pub waiting: u64,
    /// Sats in a refresh under way.
    pub refreshing: u64,
    /// Sats of Lightning payments received but not yet claimed.
    pub claiming: u64,
    /// Sats of a payment out the streamer confirmed, still being sent.
    pub sending: u64,
    /// Sats of payments out Bark hasn't finished: Lightning, Ark, offboards.
    pub outgoing: u64,
    /// The lower refresh threshold: less than this waiting is no reason to
    /// stay.
    pub lower: u64,
}

impl Risk {
    /// Why the streamer might not want to quit yet; empty if nothing's
    /// pending.
    pub fn reasons(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        if self.claiming > 0 {
            reasons.push(format!(
                "{} sats of Lightning cheers are still being claimed. If Cheerflow stays closed too long, they can be lost.",
                group(self.claiming)
            ));
        }
        let sending = self.sending.max(self.outgoing);
        if sending > 0 {
            reasons.push(format!(
                "A payment of {} sats is still being sent. Quitting now could leave it unfinished until Cheerflow opens again.",
                group(sending)
            ));
        }
        if self.refreshing > 0 {
            reasons.push(format!(
                "A refresh of {} sats is under way. It finishes in the next Ark round, which needs Cheerflow running.",
                group(self.refreshing)
            ));
        } else if self.waiting > self.lower {
            reasons.push(format!(
                "{} sats received from other Ark users or by Lightning aren't refreshed yet. They're fully yours only once an Ark round refreshes them, which needs Cheerflow running.",
                group(self.waiting)
            ));
        }
        reasons
    }

    /// Whether nothing's pending.
    pub fn clear(&self) -> bool {
        self.reasons().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_what_quitting_would_leave() {
        let mut risk = Risk {
            lower: 10_000,
            ..Risk::default()
        };
        assert!(risk.clear());
        risk.waiting = 10_000;
        assert!(risk.clear(), "at the threshold isn't above it");
        risk.waiting = 21_000;
        assert_eq!(risk.reasons().len(), 1);
        assert!(risk.reasons()[0].starts_with("21,000 sats received"));
        // Refreshing: its inputs may still count as waiting; said once.
        risk.refreshing = 21_000;
        assert_eq!(risk.reasons().len(), 1);
        assert!(risk.reasons()[0].starts_with("A refresh of 21,000 sats"));
        risk.claiming = 500;
        assert_eq!(risk.reasons().len(), 2);
        // A payment out, in flight or in Bark: said once, the larger.
        risk.sending = 5_000;
        risk.outgoing = 5_100;
        assert_eq!(risk.reasons().len(), 3);
        assert!(
            risk.reasons()
                .iter()
                .any(|r| r.starts_with("A payment of 5,100 sats"))
        );
    }
}
