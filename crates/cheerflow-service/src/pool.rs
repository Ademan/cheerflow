//! The Ark address pool (`cheerflow-wallet.md` §3.6): addresses derived in
//! Bark ahead of use, each recorded in the ledger as soon as Bark returns it.
//!
//! Bark takes keys from the same sequence for its own use (boards, refreshes,
//! Lightning), so the pool never adopts an index the ledger didn't record. An
//! address lost to a crash between Bark and the ledger is never used.

use std::future::Future;

use anyhow::bail;
use nostr::types::Timestamp;

use crate::ledger::Ledger;

/// Where new addresses come from: Bark, outside tests.
pub trait AddressSource {
    /// Derives the next address, returning its key index and the address.
    fn next_address(&self) -> impl Future<Output = anyhow::Result<(u32, String)>> + Send;
}

impl AddressSource for bark::Wallet {
    async fn next_address(&self) -> anyhow::Result<(u32, String)> {
        let (address, key_index) = self.new_address_with_index().await?;
        Ok((key_index, address.to_string()))
    }
}

/// How many free addresses the pool keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolSize {
    target_free: u32,
    batch: u32,
}

impl PoolSize {
    /// Keeps `target_free` addresses free, deriving at most `batch` per top
    /// up. Free addresses are unused keys, so `target_free` may be at most
    /// half of Bark's `gap_limit`, leaving the rest for Lightning receives
    /// (`phase-c-findings.md` C5).
    pub fn new(target_free: u32, batch: u32, gap_limit: u32) -> anyhow::Result<PoolSize> {
        if target_free > gap_limit / 2 {
            bail!("a pool of {target_free} free addresses is over half the gap limit {gap_limit}");
        }
        if batch == 0 {
            bail!("the pool's batch must be at least 1");
        }
        Ok(PoolSize { target_free, batch })
    }
}

/// Derives addresses until the pool has its target of free ones, or a batch
/// has been derived. Returns how many were added; those are recorded even if
/// a later one fails. Takes the ledger mutably only so the future is
/// `Send`: SQLite's connection isn't `Sync`.
pub async fn top_up(
    source: &impl AddressSource,
    ledger: &mut Ledger,
    size: PoolSize,
    now: Timestamp,
) -> anyhow::Result<u32> {
    let wanted = size
        .target_free
        .saturating_sub(ledger.free_count()?)
        .min(size.batch);
    for added in 0..wanted {
        let (key_index, address) = match source.next_address().await {
            Ok(next) => next,
            Err(error) if added > 0 => return Err(error.context(format!("after adding {added}"))),
            Err(error) => return Err(error),
        };
        ledger.add_to_pool(key_index, &address, now)?;
    }
    Ok(wanted)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::str::FromStr;
    use std::sync::Mutex;

    use bitcoin::Network;
    use bitcoin::bip32::Fingerprint;
    use nostr::key::PublicKey;

    use super::*;
    use crate::ledger::Identity;

    /// Hands out the given key indices in order, then fails.
    struct FakeSource {
        indices: Mutex<Vec<u32>>,
    }

    impl FakeSource {
        fn new(indices: &[u32]) -> FakeSource {
            let mut indices = indices.to_vec();
            indices.reverse();
            FakeSource {
                indices: Mutex::new(indices),
            }
        }
    }

    impl AddressSource for FakeSource {
        fn next_address(&self) -> impl Future<Output = anyhow::Result<(u32, String)>> + Send {
            let next = self.indices.lock().unwrap().pop();
            async move {
                match next {
                    Some(index) => Ok((index, format!("tark-{index}"))),
                    None => bail!("no more addresses"),
                }
            }
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir =
                std::env::temp_dir().join(format!("cheerflow-pool-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn ledger(dir: &TempDir) -> Ledger {
        let identity = Identity {
            network: Network::Regtest,
            bark_fingerprint: Fingerprint::from_str("0a1b2c3d").unwrap(),
            service_pubkey: PublicKey::from_hex(
                "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
            )
            .unwrap(),
        };
        Ledger::open(&dir.0.join("cheerflow.sqlite3"), &identity).unwrap()
    }

    const NOW: Timestamp = Timestamp::from_secs(1_761_068_702);

    #[test]
    fn at_most_half_the_gap_limit() {
        assert!(PoolSize::new(125, 10, 250).is_ok());
        assert!(PoolSize::new(126, 10, 250).is_err());
        assert!(PoolSize::new(10, 0, 250).is_err());
    }

    #[tokio::test]
    async fn fills_in_batches_up_to_the_target() {
        let dir = TempDir::new("batches");
        let mut ledger = ledger(&dir);
        // Bark's own keys take some indices in between.
        let source = FakeSource::new(&[0, 1, 3, 4, 7, 8, 9]);
        let size = PoolSize::new(5, 3, 250).unwrap();

        assert_eq!(top_up(&source, &mut ledger, size, NOW).await.unwrap(), 3);
        assert_eq!(top_up(&source, &mut ledger, size, NOW).await.unwrap(), 2);
        assert_eq!(top_up(&source, &mut ledger, size, NOW).await.unwrap(), 0);
        assert_eq!(ledger.free_count().unwrap(), 5);
        assert_eq!(ledger.free_address().unwrap().unwrap().key_index, 0);
    }

    #[tokio::test]
    async fn keeps_what_it_added_before_a_failure() {
        let dir = TempDir::new("failure");
        let mut ledger = ledger(&dir);
        let source = FakeSource::new(&[2, 5]);
        let size = PoolSize::new(10, 10, 250).unwrap();

        assert!(top_up(&source, &mut ledger, size, NOW).await.is_err());
        assert_eq!(ledger.free_count().unwrap(), 2);
    }
}
