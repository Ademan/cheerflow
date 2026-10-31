//! Starting the service (`ledger-and-recovery.md` §6): open the wallet and
//! the ledger, check they belong together, and bring the ledger into
//! agreement with Bark before Bark's own background tasks start.

use std::path::Path;

use bark::Wallet;
use nostr::key::PublicKey;
use nostr::types::Timestamp;

use crate::ledger::{Identity, Ledger};
use crate::pool::{self, PoolSize};
use crate::reconcile::{self, Cancels};
use crate::wallet::{self, Setup};

/// The ledger's file, next to Bark's database in the wallet's directory.
pub const LEDGER_FILE: &str = "cheerflow.sqlite3";

pub struct Service {
    pub wallet: Wallet,
    pub ledger: Ledger,
}

/// What startup repaired, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Repairs {
    /// Lightning receives cancelled before the first sync.
    pub cancels: Cancels,
    /// Addresses added to the pool.
    pub pooled: u32,
}

/// Opens the wallet in `datadir` and its ledger, then, in order:
///
/// 1. checks the ledger belongs to this network, wallet and service key;
/// 2. cancels Lightning receives the ledger doesn't want, before a sync can
///    claim them;
/// 3. syncs Bark;
/// 4. tops up the address pool;
/// 5. records payments, expires requests and cancels what that leaves
///    unwanted;
/// 6. starts Bark's background tasks.
///
/// Resending replies and the relay runner come after this.
pub async fn start(
    datadir: &Path,
    setup: &Setup,
    service_pubkey: PublicKey,
    pool_size: PoolSize,
) -> anyhow::Result<(Service, Repairs)> {
    // Without Bark's daemon: opening an existing wallet doesn't sync, and
    // nothing may claim a receive before step 2.
    let wallet = wallet::open_with(datadir, setup, false).await?;
    let identity = Identity {
        network: setup.network,
        bark_fingerprint: wallet.fingerprint(),
        service_pubkey,
    };
    let mut ledger = Ledger::open(&datadir.join(LEDGER_FILE), &identity)?;

    let cancels = reconcile::lightning_receives(&wallet, &mut ledger, Timestamp::now()).await?;
    wallet.sync().await;
    let pooled = pool::top_up(&wallet, &mut ledger, pool_size, Timestamp::now()).await?;
    reconcile::pass(&wallet, &mut ledger, Timestamp::now()).await?;
    wallet.start_daemon()?;

    Ok((Service { wallet, ledger }, Repairs { cancels, pooled }))
}
