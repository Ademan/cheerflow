//! Restoring a wallet from its recovery words and a backup
//! (`restore-proposal.md` §2, §2a): the ledger and the overlay's files from
//! the backup, Bark's funds from the words.
//!
//! A restore is made in a directory of its own, `<datadir>.restoring`,
//! beside the data directory, and only then put in its place:
//!
//! 1. [`prepare`] checks the words and the backup before writing anything,
//!    unpacks the backup, creates Bark from the words (its recovery runs),
//!    stores Bark's keys up to the pool's highest and writes
//!    [`COMPLETE`] last.
//! 2. With a wallet already there, [`check_replaceable`] says whether it may
//!    be replaced: only one that has never received anything.
//! 3. [`install`] puts the restore in place, moving a replaced wallet to
//!    `<datadir>.replaced-<time>`, never deleting it.
//! 4. The service starts as after a crash (`startup`), paused.
//!
//! [`finish_interrupted`] runs before a wallet is opened, so a crash between
//! [`install`]'s two renames is finished.

use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::Context;
use bark::RecoveryStatus;
use nostr::types::Timestamp;
use serde_json::json;

use crate::backup::{self, BackupKey, Manifest, Refused};
use crate::backups;
use crate::host::{ACCOUNT, ROTATION};
use crate::keys;
use crate::ledger::{Identity, Ledger};
use crate::startup::{LEDGER_FILE, Service};
use crate::user_value::{RestoredAt, WordsSavedAt};
use crate::wallet::{self, Setup};

/// Written in the restore's directory once it's complete.
pub const COMPLETE: &str = "restore-complete";
/// Written in the restore's directory as [`install`] starts: the replaced
/// directory's path, or nothing if there was none.
const INSTALLING: &str = "restore-installing";
const RESTORING: &str = "restoring";
const REPLACED: &str = "replaced-";

/// Why a restore didn't happen.
#[derive(Debug)]
pub enum Failed {
    /// The recovery words aren't valid.
    Words(String),
    /// The backup can't be used with these words, here.
    Backup(Refused),
    /// Bark's recovery couldn't run, or failed. Nothing was kept; the
    /// restore can be tried again. (One still in progress isn't a failure:
    /// the restore goes ahead, and the wallet's syncs finish it.)
    Recovery(String),
    Other(anyhow::Error),
}

impl fmt::Display for Failed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failed::Words(why) => write!(f, "These aren't valid recovery words: {why}."),
            Failed::Backup(refused) => refused.fmt(f),
            Failed::Recovery(why) => write!(
                f,
                "Your funds couldn't be recovered from the words just now: {why}. Nothing was changed; try again."
            ),
            Failed::Other(error) => write!(f, "The restore failed: {error:#}"),
        }
    }
}

impl std::error::Error for Failed {}

impl From<anyhow::Error> for Failed {
    fn from(error: anyhow::Error) -> Failed {
        Failed::Other(error)
    }
}

/// What Bark's recovery found, in sats where Bark knows them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recovery {
    /// Spendable VTXOs brought back.
    pub recovered_sats: u64,
    pub recovered: usize,
    /// VTXOs Bark couldn't decide on yet: the server didn't answer, or one
    /// didn't validate. While [`in_progress`](Self::in_progress), the
    /// wallet's syncs try them again; else funds may be missing.
    pub failed_sats: u64,
    pub failed: usize,
    /// VTXOs Bark gave up on after many attempts. Funds may be missing.
    pub abandoned_sats: u64,
    pub abandoned: usize,
    /// VTXOs in the recovery mailbox whose key is beyond Bark's gap limit.
    /// Funds may be missing.
    pub foreign: usize,
    /// VTXOs already exited on-chain.
    pub exited: usize,
    /// Bark's recovery stopped at what it couldn't decide yet, and resumes
    /// on every sync of the restored wallet until it's done (Bark 0.9).
    pub in_progress: bool,
}

impl Recovery {
    /// Whether nothing Bark found is missing for good: every VTXO is
    /// accounted for, or, in progress, left to the wallet's syncs.
    pub fn complete(&self) -> bool {
        (self.in_progress || self.failed == 0) && self.abandoned == 0 && self.foreign == 0
    }

    fn from_report(report: &bark::RecoveryReport, in_progress: bool) -> Recovery {
        Recovery {
            recovered_sats: report.recovered().total_amount().to_sat(),
            recovered: report.recovered().len(),
            failed_sats: report.failed().total_amount().to_sat(),
            failed: report.failed().len(),
            abandoned_sats: report.abandoned().total_amount().to_sat(),
            abandoned: report.abandoned().len(),
            foreign: report.foreign().len(),
            exited: report.exited().len(),
            in_progress,
        }
    }
}

/// A recovery from the words still in progress in a running wallet: Bark
/// (0.9) resumes it on every sync until the Ark server has decided on
/// every VTXO it found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Recovering {
    /// VTXOs it's still trying, and their sats where Bark knows them.
    pub missing: usize,
    pub missing_sats: u64,
    /// VTXOs it gave up on so far. Funds may be missing.
    pub abandoned: usize,
    pub abandoned_sats: u64,
}

impl Recovering {
    /// The recovery in progress in `wallet`, if any.
    pub async fn read(wallet: &bark::Wallet) -> anyhow::Result<Option<Recovering>> {
        Ok(wallet.pending_recovery().await?.map(|recovery| {
            let report = &recovery.report;
            Recovering {
                missing: report.failed().len(),
                missing_sats: report.failed().total_amount().to_sat(),
                abandoned: report.abandoned().len(),
                abandoned_sats: report.abandoned().total_amount().to_sat(),
            }
        }))
    }
}

/// A restore ready to [`install`].
#[derive(Debug)]
pub struct Prepared {
    /// `<datadir>.restoring`.
    pub dir: PathBuf,
    pub manifest: Manifest,
    pub recovery: Recovery,
    /// Bark's keys were stored up to this index, the pool's highest.
    pub keys_stored_to: Option<u32>,
}

/// The directory a restore of `datadir` is made in.
pub fn restoring_dir(datadir: &Path) -> anyhow::Result<PathBuf> {
    sibling(datadir, RESTORING)
}

fn sibling(datadir: &Path, suffix: &str) -> anyhow::Result<PathBuf> {
    let name = datadir
        .file_name()
        .and_then(|name| name.to_str())
        .context("the data directory has no name")?;
    Ok(datadir.with_file_name(format!("{name}.{suffix}")))
}

/// Recovery words as typed: any case, any spacing.
pub fn parse_words(words: &str) -> Result<bip39::Mnemonic, Failed> {
    let words = words
        .split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ");
    bip39::Mnemonic::from_str(&words).map_err(|error| Failed::Words(error.to_string()))
}

/// Opens `file` with the backup key from `mnemonic`, for `network`: every
/// check a backup has, writing nothing.
pub fn check_backup(
    file: &Path,
    mnemonic: &bip39::Mnemonic,
    network: bitcoin::Network,
) -> Result<backup::Opened, Failed> {
    let keys = keys::derive(mnemonic, network, ACCOUNT, ROTATION)?;
    backup::open(file, &BackupKey::new(keys.backup), network).map_err(Failed::Backup)
}

/// Prepares a restore of `datadir` from `mnemonic` and the backup `file`,
/// in [`restoring_dir`]: §2 steps 1–5. A restore left there before is
/// replaced. On failure nothing is left there, and the live `datadir` is
/// never touched.
pub async fn prepare(
    datadir: &Path,
    setup: &Setup,
    mnemonic: &bip39::Mnemonic,
    file: &Path,
) -> Result<Prepared, Failed> {
    let dir = restoring_dir(datadir)?;
    if dir.join(INSTALLING).exists() {
        return Err(Failed::Other(anyhow::anyhow!(
            "an earlier restore was being installed; restart Cheerflow to finish it"
        )));
    }
    let opened = check_backup(file, mnemonic, setup.network)?;
    if dir.exists() {
        fs::remove_dir_all(&dir)
            .with_context(|| format!("couldn't remove an earlier restore in {}", dir.display()))?;
    }
    let result = prepare_in(&dir, setup, mnemonic, opened).await;
    if result.is_err() {
        let _ = fs::remove_dir_all(&dir);
    }
    result
}

async fn prepare_in(
    dir: &Path,
    setup: &Setup,
    mnemonic: &bip39::Mnemonic,
    opened: backup::Opened,
) -> Result<Prepared, Failed> {
    fs::create_dir_all(dir).with_context(|| format!("couldn't create {}", dir.display()))?;
    opened.unpack(dir)?;

    let (wallet, status) = wallet::recover_with(dir, setup, mnemonic)
        .await
        .map_err(|error| Failed::Recovery(format!("{error:#}")))?;
    let recovery = match status {
        RecoveryStatus::Completed(report) => Recovery::from_report(&report, false),
        RecoveryStatus::InProgress(report) => Recovery::from_report(&report, true),
        RecoveryStatus::Failed(error) => return Err(Failed::Recovery(format!("{error:#}"))),
        RecoveryStatus::NotRun => {
            return Err(Failed::Recovery("Bark didn't run its recovery".to_owned()));
        }
    };

    // The backup's ledger must be this wallet's: the words matched its key,
    // so this checks the network, Bark's seed and the service key.
    let keys = keys::derive(mnemonic, setup.network, ACCOUNT, ROTATION)?;
    let identity = Identity {
        network: setup.network,
        bark_fingerprint: wallet.fingerprint(),
        service_pubkey: keys.service.public_key(),
    };
    let mut ledger = Ledger::open(&dir.join(LEDGER_FILE), &identity)?;

    // Before any sync: Bark accepts a payment only to a key it stores, and
    // the pool may have handed out keys past Bark's highest VTXO.
    let keys_stored_to = ledger.highest_pooled_key()?;
    if let Some(highest) = keys_stored_to {
        while wallet.peek_next_keypair().await?.1 <= highest {
            wallet.derive_store_next_keypair().await?;
        }
    }
    let now = Timestamp::now();
    // So the app says what to do next (reconnect Streamlabs, never run the
    // old installation again) until the streamer has read it.
    ledger.set_user_value(RestoredAt, Some(now))?;
    // The streamer has the words: they just typed them in.
    if ledger.user_value(WordsSavedAt)?.is_none() {
        ledger.set_user_value(WordsSavedAt, Some(now))?;
    }
    ledger.log_event(
        "restored",
        None,
        &json!({
            "backup_created_at": opened.manifest.created_at,
            "backup_app_version": opened.manifest.app_version,
            "recovered_sats": recovery.recovered_sats,
            "recovered": recovery.recovered,
            "failed_sats": recovery.failed_sats,
            "failed": recovery.failed,
            "abandoned_sats": recovery.abandoned_sats,
            "abandoned": recovery.abandoned,
            "in_progress": recovery.in_progress,
            "foreign": recovery.foreign,
            "exited": recovery.exited,
            "keys_stored_to": keys_stored_to,
        }),
        now,
    )?;
    drop(ledger);
    drop(wallet);

    write_synced(&dir.join(COMPLETE), b"")?;
    Ok(Prepared {
        dir: dir.to_owned(),
        manifest: opened.manifest,
        recovery,
        keys_stored_to,
    })
}

/// Proof that the wallet in a data directory may be replaced: it has never
/// received anything. Only [`check_replaceable`] makes one.
#[derive(Debug)]
pub struct Replaceable(());

/// Whether the wallet `service` runs may be replaced by a restore: no
/// movement in Bark, no VTXO, nothing on-chain, no payment in the ledger.
/// The service must be stopped first, so nothing arrives between this and
/// [`install`]; `Err` says why not.
pub fn check_replaceable(
    service: &Service,
) -> impl Future<Output = anyhow::Result<Result<Replaceable, String>>> + Send + '_ {
    // The ledger first, so the future holds only the wallet, and can be
    // sent between threads.
    let paid = service.ledger.has_payments();
    let wallet = &service.wallet;
    async move {
        if paid? {
            return Ok(Err("it has received cheers".to_owned()));
        }
        if !wallet.history().await?.is_empty() {
            return Ok(Err("its wallet has a payment history".to_owned()));
        }
        if !wallet.all_vtxos().await?.is_empty() {
            return Ok(Err("its wallet holds funds".to_owned()));
        }
        if let Some(onchain) = wallet.onchain()
            && onchain.read().await.balance().await.to_sat() > 0
        {
            return Ok(Err("its wallet holds on-chain funds".to_owned()));
        }
        Ok(Ok(Replaceable(())))
    }
}

/// What [`install`] did.
#[derive(Debug, PartialEq, Eq)]
pub struct Installed {
    /// Where the replaced wallet was moved, if there was one.
    pub replaced: Option<PathBuf>,
}

/// Puts the prepared restore in place of `datadir`: §2 step 6. With a
/// wallet there, `replace` must say it may go ([`check_replaceable`]), and
/// it's moved to `<datadir>.replaced-<time>` first. Nothing of the old
/// wallet may still be open.
pub fn install(datadir: &Path, replace: Option<Replaceable>) -> anyhow::Result<Installed> {
    let dir = restoring_dir(datadir)?;
    anyhow::ensure!(
        dir.join(COMPLETE).is_file(),
        "no complete restore in {}",
        dir.display()
    );
    let replaced = if datadir.exists() {
        anyhow::ensure!(
            replace.is_some(),
            "a wallet is in {}; it may be replaced only if it has never received anything",
            datadir.display()
        );
        Some(free_replaced_name(datadir, Timestamp::now().as_secs())?)
    } else {
        None
    };
    let to = replaced
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    write_synced(&dir.join(INSTALLING), to.as_bytes())?;
    if let Some(replaced) = &replaced {
        fs::rename(datadir, replaced)
            .with_context(|| format!("couldn't move the wallet to {}", replaced.display()))?;
    }
    fs::rename(&dir, datadir)
        .with_context(|| format!("couldn't move the restore to {}", datadir.display()))?;
    tidy(datadir);
    Ok(Installed { replaced })
}

fn free_replaced_name(datadir: &Path, now: u64) -> anyhow::Result<PathBuf> {
    let base = sibling(datadir, &format!("{REPLACED}{}", backups::utc(now)))?;
    let mut path = base.clone();
    let mut n = 2;
    while path.exists() {
        path = PathBuf::from(format!("{}-{n}", base.display()));
        n += 1;
    }
    Ok(path)
}

/// Removes a finished restore's markers from the data directory.
fn tidy(datadir: &Path) {
    let _ = fs::remove_file(datadir.join(INSTALLING));
    let _ = fs::remove_file(datadir.join(COMPLETE));
}

/// With no data directory, finishes an [`install`] a crash interrupted:
/// a restore that had started installing is put in place. `install` marks
/// that before moving anything, so a crash never leaves a wallet moved aside
/// without it. Anything else, such as a restore never installed, or a
/// wallet replaced before, is left alone. Run before opening a wallet, so a
/// crash never leaves an empty place where one is made anew. Returns
/// whether it finished one.
pub fn finish_interrupted(datadir: &Path) -> anyhow::Result<bool> {
    if datadir.exists() {
        return Ok(false);
    }
    let dir = restoring_dir(datadir)?;
    if dir.join(COMPLETE).is_file() && dir.join(INSTALLING).is_file() {
        fs::rename(&dir, datadir)?;
        tidy(datadir);
        return Ok(true);
    }
    Ok(false)
}

fn write_synced(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let mut file =
        fs::File::create(path).with_context(|| format!("couldn't write {}", path.display()))?;
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir()
                .join(format!("cheerflow-restore-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A prepared restore of `datadir`, as [`prepare`] leaves it.
    fn prepared(datadir: &Path) -> PathBuf {
        let dir = restoring_dir(datadir).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("mnemonic"), b"restored").unwrap();
        fs::write(dir.join(COMPLETE), b"").unwrap();
        dir
    }

    fn live(datadir: &Path) {
        fs::create_dir_all(datadir).unwrap();
        fs::write(datadir.join("mnemonic"), b"live").unwrap();
    }

    fn words_in(dir: &Path) -> String {
        fs::read_to_string(dir.join("mnemonic")).unwrap()
    }

    const WORDS: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    #[test]
    fn words_are_taken_as_typed() {
        let words = "  Abandon abandon ABANDON abandon abandon abandon\nabandon abandon abandon abandon abandon about ";
        assert!(parse_words(words).is_ok());
        assert!(matches!(
            parse_words("abandon abandon"),
            Err(Failed::Words(_))
        ));
    }

    #[test]
    fn a_first_restore_is_renamed_into_place() {
        let temp = TempDir::new("first");
        let datadir = temp.0.join("regtest");
        prepared(&datadir);
        assert_eq!(
            install(&datadir, None).unwrap(),
            Installed { replaced: None }
        );
        assert_eq!(words_in(&datadir), "restored");
        assert!(!datadir.join(COMPLETE).exists() && !datadir.join(INSTALLING).exists());
        assert!(!restoring_dir(&datadir).unwrap().exists());
    }

    #[test]
    fn an_unfinished_restore_is_never_installed() {
        let temp = TempDir::new("unfinished");
        let datadir = temp.0.join("regtest");
        let dir = prepared(&datadir);
        fs::remove_file(dir.join(COMPLETE)).unwrap();
        assert!(install(&datadir, None).is_err());
        assert!(!datadir.exists());
    }

    #[test]
    fn a_wallet_is_replaced_only_when_allowed_and_is_kept() {
        let temp = TempDir::new("replace");
        let datadir = temp.0.join("regtest");
        live(&datadir);
        prepared(&datadir);
        assert!(install(&datadir, None).is_err());
        assert_eq!(words_in(&datadir), "live");

        let installed = install(&datadir, Some(Replaceable(()))).unwrap();
        let replaced = installed.replaced.unwrap();
        assert_eq!(words_in(&datadir), "restored");
        assert_eq!(words_in(&replaced), "live");
        assert!(
            replaced
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("regtest.replaced-")
        );
    }

    #[test]
    fn a_crash_after_moving_the_wallet_aside_finishes_the_install() {
        let temp = TempDir::new("crash-1");
        let datadir = temp.0.join("regtest");
        live(&datadir);
        let dir = prepared(&datadir);
        // As `install` would, stopped after its first rename.
        let replaced = free_replaced_name(&datadir, 1_764_400_000).unwrap();
        fs::write(dir.join(INSTALLING), replaced.display().to_string()).unwrap();
        fs::rename(&datadir, &replaced).unwrap();
        // A new restore doesn't clear it away.
        let setup = Setup {
            network: bitcoin::Network::Regtest,
            config: bark::Config::network_default(bitcoin::Network::Regtest),
        };
        let words = parse_words(WORDS).unwrap();
        let refused = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(prepare(&datadir, &setup, &words, &temp.0.join("none.tar")));
        assert!(matches!(refused, Err(Failed::Other(_))), "{refused:?}");
        assert!(dir.join(INSTALLING).exists());

        assert!(finish_interrupted(&datadir).unwrap());
        assert_eq!(words_in(&datadir), "restored");
        assert_eq!(words_in(&replaced), "live");
        assert!(!datadir.join(INSTALLING).exists());
        assert!(!finish_interrupted(&datadir).unwrap());
    }

    #[test]
    fn a_crash_after_both_renames_leaves_only_markers_to_tidy() {
        let temp = TempDir::new("crash-2");
        let datadir = temp.0.join("regtest");
        let dir = prepared(&datadir);
        fs::write(dir.join(INSTALLING), b"").unwrap();
        fs::rename(&dir, &datadir).unwrap();
        assert!(!finish_interrupted(&datadir).unwrap());
        // Markers left in a live directory do no harm.
        assert_eq!(words_in(&datadir), "restored");
    }

    #[test]
    fn a_restore_never_installed_or_a_replaced_wallet_is_left_alone() {
        let temp = TempDir::new("abandoned");
        let datadir = temp.0.join("regtest");
        // At first launch, with a complete restore never installed: the app
        // makes a new wallet beside it rather than installing it unasked.
        prepared(&datadir);
        assert!(!finish_interrupted(&datadir).unwrap());
        assert!(!datadir.exists());
        // A wallet replaced before is never brought back on its own.
        let replaced = free_replaced_name(&datadir, 1_764_400_000).unwrap();
        live(&replaced);
        assert!(!finish_interrupted(&datadir).unwrap());
        assert!(!datadir.exists());
        // Beside a live wallet, nothing happens either.
        live(&datadir);
        assert!(!finish_interrupted(&datadir).unwrap());
        assert_eq!(words_in(&datadir), "live");
    }

    #[test]
    fn replaced_names_never_collide() {
        let temp = TempDir::new("names");
        let datadir = temp.0.join("regtest");
        let first = free_replaced_name(&datadir, 1_764_400_000).unwrap();
        fs::create_dir_all(&first).unwrap();
        let second = free_replaced_name(&datadir, 1_764_400_000).unwrap();
        assert_ne!(first, second);
        assert!(second.to_str().unwrap().ends_with("Z-2"));
    }
}
