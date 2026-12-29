//! Restoring a wallet from its recovery words and a backup
//! (`restore-proposal.md` §2, §2a): the ledger and the overlay's files from
//! the backup, Bark's funds from the words.
//!
//! Wallets live side by side, and none is ever moved or renamed: on
//! Windows a folder can't be renamed while any program has a file in it
//! open. The data directory, `<base>` (such as `cheerflow/signet`), holds
//! the first wallet; each restore gets a folder of its own beside it,
//! `<base>-1`, `<base>-2` and so on. The live wallet is the highest-numbered
//! folder marked [`INSTALLED`], or `<base>` if none is ([`live`]):
//!
//! 1. [`prepare`] checks the words and the backup before writing anything,
//!    takes the next number, unpacks the backup there, creates Bark from
//!    the words (its recovery runs), stores Bark's keys up to the pool's
//!    highest and writes [`COMPLETE`] last.
//! 2. With a live wallet, [`check_replaceable`] says whether it may be
//!    replaced: only one that has never received anything.
//! 3. [`install`] writes [`INSTALLED`] in the restore's folder, flushed to
//!    disk with the folder's entries before it returns, so the restored
//!    wallet is live from then on, even after a power cut. The replaced
//!    wallet stays where it is, marked [`REPLACED`].
//! 4. The service starts on the live wallet as after a crash (`startup`),
//!    paused.
//!
//! A crash at any point leaves either the old wallet live, beside a folder
//! with no [`INSTALLED`] that the next restore removes, or the new one.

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
use crate::host::{ACCOUNT, ROTATION};
use crate::keys;
use crate::ledger::{Identity, Ledger};
use crate::startup::{LEDGER_FILE, Service};
use crate::user_value::{RestoredAt, WordsSavedAt};
use crate::wallet::{self, Setup};

/// Written in a restore's folder once it's complete.
pub const COMPLETE: &str = "restore-complete";
/// Written in a restore's folder by [`install`]: the highest-numbered
/// folder with it is the live wallet.
pub const INSTALLED: &str = "restore-installed";
/// Written in a wallet's folder once a restore has replaced it, with the
/// replacing folder's name: it's never opened again.
pub const REPLACED: &str = "replaced-by-restore";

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
    /// Its folder, `<base>-<n>`.
    pub dir: PathBuf,
    pub manifest: Manifest,
    pub recovery: Recovery,
    /// Bark's keys were stored up to this index, the pool's highest.
    pub keys_stored_to: Option<u32>,
}

/// The live wallet's folder for the data directory `base`: the
/// highest-numbered one marked [`INSTALLED`], else `base` itself, which may
/// not exist yet. Fails if that wallet was replaced, as when the folder
/// that replaced it was deleted: a replaced wallet is never opened again.
pub fn live(base: &Path) -> anyhow::Result<PathBuf> {
    let live = numbered(base)?
        .into_iter()
        .rev()
        .find(|(_, dir)| dir.join(INSTALLED).is_file())
        .map_or_else(|| base.to_owned(), |(_, dir)| dir);
    anyhow::ensure!(
        !live.join(REPLACED).exists(),
        "the wallet in {} was replaced by a restore, and the restored wallet is missing; Cheerflow never opens a replaced wallet",
        live.display()
    );
    Ok(live)
}

/// The folders numbered after `base`, `<base>-<n>` with n from 1, in order.
fn numbered(base: &Path) -> anyhow::Result<Vec<(u32, PathBuf)>> {
    let name = base
        .file_name()
        .and_then(|name| name.to_str())
        .context("the data directory has no name")?;
    let prefix = format!("{name}-");
    let parent = match base.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
        Some(parent) => parent,
        None => anyhow::bail!("the data directory has no parent"),
    };
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("couldn't list {}", parent.display()));
        }
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(number) = entry
            .file_name()
            .to_str()
            .and_then(|file| file.strip_prefix(&prefix))
            // Digits only, no leading zero: one name per number.
            .filter(|n| !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if entry.file_type()?.is_dir() {
            found.push((number, entry.path()));
        }
    }
    found.sort();
    Ok(found)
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

/// Prepares a restore for the data directory `base` from `mnemonic` and
/// the backup `file`, in a new folder, the next number up: §2 steps 1–5.
/// Restores left before and never installed are removed first. On failure
/// nothing is left, and no wallet is touched.
pub async fn prepare(
    base: &Path,
    setup: &Setup,
    mnemonic: &bip39::Mnemonic,
    file: &Path,
) -> Result<Prepared, Failed> {
    let opened = check_backup(file, mnemonic, setup.network)?;
    let dir = next_folder(base)?;
    let result = prepare_in(&dir, setup, mnemonic, opened).await;
    if result.is_err() {
        let _ = fs::remove_dir_all(&dir);
    }
    result
}

/// Removes `base`'s numbered folders never installed, then makes the next
/// one up, one above the highest left.
fn next_folder(base: &Path) -> anyhow::Result<PathBuf> {
    let mut last = 0;
    for (number, dir) in numbered(base)? {
        if dir.join(INSTALLED).is_file() {
            last = number;
        } else {
            fs::remove_dir_all(&dir).with_context(|| {
                format!("couldn't remove an earlier restore in {}", dir.display())
            })?;
        }
    }
    let number = last.checked_add(1).context("no restore number left")?;
    let dir = PathBuf::from(format!("{}-{number}", base.display()));
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("couldn't create {}", parent.display()))?;
    }
    // Not create_dir_all: this fails if the folder exists, so two restores
    // never share one.
    fs::create_dir(&dir).with_context(|| format!("couldn't create {}", dir.display()))?;
    Ok(dir)
}

async fn prepare_in(
    dir: &Path,
    setup: &Setup,
    mnemonic: &bip39::Mnemonic,
    opened: backup::Opened,
) -> Result<Prepared, Failed> {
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
    /// The live wallet's folder now: the restore's.
    pub live: PathBuf,
    /// The wallet it replaced, left where it was, if there was one.
    pub replaced: Option<PathBuf>,
}

/// Makes the `prepared` restore the live wallet for the data directory
/// `base`: §2 step 6. With a live wallet, `replace` must say it may go
/// ([`check_replaceable`]); it's left where it is, marked [`REPLACED`].
/// The restore is live, on disk, once this returns `Ok`; nothing is moved,
/// so the old wallet may still be open, but the service must start again on
/// the restored one before anything else happens.
pub fn install(
    base: &Path,
    prepared: &Path,
    replace: Option<Replaceable>,
) -> anyhow::Result<Installed> {
    anyhow::ensure!(
        prepared.join(COMPLETE).is_file(),
        "no complete restore in {}",
        prepared.display()
    );
    let folders = numbered(base)?;
    let (number, _) = folders
        .iter()
        .find(|(_, dir)| dir == prepared)
        .with_context(|| {
            format!(
                "{} isn't a restore of {}",
                prepared.display(),
                base.display()
            )
        })?;
    // Else it wouldn't be the live one.
    anyhow::ensure!(
        !folders
            .iter()
            .any(|(other, dir)| other > number && dir.join(INSTALLED).is_file()),
        "a later restore of {} is installed",
        base.display()
    );
    let current = live(base)?;
    let replaced = if current.exists() {
        anyhow::ensure!(
            replace.is_some(),
            "a wallet is in {}; it may be replaced only if it has never received anything",
            current.display()
        );
        Some(current)
    } else {
        None
    };
    write_synced(&prepared.join(INSTALLED), b"")?;
    sync_dir(prepared)?;
    if let Some(parent) = prepared.parent() {
        sync_dir(parent)?;
    }
    // The restore is live from here on. The mark only keeps a replaced
    // wallet from being opened if the restored one is deleted, so failing
    // to write it doesn't undo the install.
    if let Some(replaced) = &replaced {
        let name = prepared.file_name().unwrap_or_default().to_string_lossy();
        if write_synced(&replaced.join(REPLACED), name.as_bytes())
            .and_then(|()| sync_dir(replaced))
            .is_err()
        {
            eprintln!("couldn't mark {} as replaced", replaced.display());
        }
    }
    Ok(Installed {
        live: prepared.to_owned(),
        replaced,
    })
}

/// Flushes a folder's entries, such as a file just made in it, to disk.
fn sync_dir(dir: &Path) -> anyhow::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    // A folder opens only with FILE_FLAG_BACKUP_SEMANTICS, and
    // FlushFileBuffers needs write access.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        options.write(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    }
    options
        .open(dir)
        .and_then(|folder| folder.sync_all())
        .with_context(|| format!("couldn't flush {} to disk", dir.display()))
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

    /// A restore prepared in `dir`, as [`prepare`] leaves it.
    fn prepared(dir: &Path) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("mnemonic"), b"restored").unwrap();
        fs::write(dir.join(COMPLETE), b"").unwrap();
        dir.to_owned()
    }

    fn live_wallet(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("mnemonic"), b"live").unwrap();
    }

    fn words_in(dir: &Path) -> String {
        fs::read_to_string(dir.join("mnemonic")).unwrap()
    }

    /// The folder numbered `n` after `base`.
    fn nth(base: &Path, n: u32) -> PathBuf {
        PathBuf::from(format!("{}-{n}", base.display()))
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
    fn the_live_wallet_is_the_highest_installed_folder() {
        let temp = TempDir::new("live");
        let base = temp.0.join("regtest");
        // Nothing yet: the first wallet goes in the base.
        assert_eq!(live(&base).unwrap(), base);
        live_wallet(&base);
        assert_eq!(live(&base).unwrap(), base);
        // Folders without the mark, and other names, don't count.
        prepared(&nth(&base, 3));
        for other in ["regtest-01", "regtest-x", "regtest.restoring", "regtest-"] {
            fs::create_dir_all(temp.0.join(other)).unwrap();
            fs::write(temp.0.join(other).join(INSTALLED), b"").unwrap();
        }
        fs::write(temp.0.join("regtest-9"), b"a file").unwrap();
        assert_eq!(live(&base).unwrap(), base);
        fs::write(nth(&base, 3).join(INSTALLED), b"").unwrap();
        prepared(&nth(&base, 2));
        fs::write(nth(&base, 2).join(INSTALLED), b"").unwrap();
        assert_eq!(live(&base).unwrap(), nth(&base, 3));
        // Numbers compare as numbers.
        prepared(&nth(&base, 10));
        fs::write(nth(&base, 10).join(INSTALLED), b"").unwrap();
        assert_eq!(live(&base).unwrap(), nth(&base, 10));
    }

    #[test]
    fn a_first_restore_is_installed_where_it_was_made() {
        let temp = TempDir::new("first");
        let base = temp.0.join("regtest");
        let dir = prepared(&nth(&base, 1));
        assert_eq!(
            install(&base, &dir, None).unwrap(),
            Installed {
                live: dir.clone(),
                replaced: None
            }
        );
        assert_eq!(live(&base).unwrap(), dir);
        assert_eq!(words_in(&dir), "restored");
        assert!(!base.exists());
    }

    #[test]
    fn an_unfinished_restore_is_never_installed() {
        let temp = TempDir::new("unfinished");
        let base = temp.0.join("regtest");
        let dir = prepared(&nth(&base, 1));
        fs::remove_file(dir.join(COMPLETE)).unwrap();
        assert!(install(&base, &dir, None).is_err());
        assert_eq!(live(&base).unwrap(), base);
        // Nor one that isn't this data directory's.
        let elsewhere = prepared(&temp.0.join("other-1"));
        assert!(install(&base, &elsewhere, None).is_err());
        assert_eq!(live(&base).unwrap(), base);
    }

    #[test]
    fn a_wallet_is_replaced_only_when_allowed_and_stays_where_it_was() {
        let temp = TempDir::new("replace");
        let base = temp.0.join("regtest");
        live_wallet(&base);
        let dir = prepared(&nth(&base, 1));
        assert!(install(&base, &dir, None).is_err());
        assert_eq!(live(&base).unwrap(), base);

        let installed = install(&base, &dir, Some(Replaceable(()))).unwrap();
        assert_eq!(installed.replaced.as_deref(), Some(base.as_path()));
        assert_eq!(live(&base).unwrap(), dir);
        assert_eq!(words_in(&base), "live");
        assert_eq!(
            fs::read_to_string(base.join(REPLACED)).unwrap(),
            "regtest-1"
        );

        // A replaced wallet is never opened again, even with the restored
        // one gone.
        fs::remove_dir_all(&dir).unwrap();
        let error = live(&base).unwrap_err();
        assert!(error.to_string().contains("never opens a replaced wallet"));
    }

    /// What a folder rename can't do on Windows: install with files open in
    /// both wallets, as the service and the overlay hold them.
    #[test]
    fn installs_with_files_open_in_both_wallets() {
        let temp = TempDir::new("open-files");
        let base = temp.0.join("regtest");
        live_wallet(&base);
        let dir = prepared(&nth(&base, 1));
        let _old = fs::File::open(base.join("mnemonic")).unwrap();
        let _new = fs::File::open(dir.join("mnemonic")).unwrap();
        install(&base, &dir, Some(Replaceable(()))).unwrap();
        assert_eq!(live(&base).unwrap(), dir);
    }

    #[test]
    fn an_older_restore_never_displaces_a_later_one() {
        let temp = TempDir::new("order");
        let base = temp.0.join("regtest");
        let older = prepared(&nth(&base, 1));
        let later = prepared(&nth(&base, 2));
        install(&base, &later, None).unwrap();
        assert!(install(&base, &older, Some(Replaceable(()))).is_err());
        assert_eq!(live(&base).unwrap(), later);
    }

    #[test]
    fn a_restore_takes_the_next_number_and_clears_abandoned_ones() {
        let temp = TempDir::new("numbers");
        let base = temp.0.join("regtest");
        // The first restore of a data directory that doesn't exist yet.
        assert_eq!(next_folder(&base).unwrap(), nth(&base, 1));
        assert!(nth(&base, 1).is_dir() && !base.exists());
        // Left unfinished: cleared, and its number taken again.
        assert_eq!(next_folder(&base).unwrap(), nth(&base, 1));

        live_wallet(&base);
        let installed = prepared(&nth(&base, 3));
        fs::write(installed.join(INSTALLED), b"").unwrap();
        // Left by restores never installed, or crashes while preparing.
        prepared(&nth(&base, 2));
        fs::create_dir_all(nth(&base, 7)).unwrap();
        assert_eq!(next_folder(&base).unwrap(), nth(&base, 4));
        assert!(!nth(&base, 1).exists() && !nth(&base, 2).exists() && !nth(&base, 7).exists());
        assert_eq!(words_in(&base), "live");
        assert_eq!(words_in(&installed), "restored");
        assert_eq!(live(&base).unwrap(), installed);
    }

    #[test]
    fn a_bad_backup_writes_nothing() {
        let temp = TempDir::new("bad-backup");
        let base = temp.0.join("regtest");
        prepared(&nth(&base, 1));
        let setup = Setup {
            network: bitcoin::Network::Regtest,
            config: bark::Config::network_default(bitcoin::Network::Regtest),
        };
        let words = parse_words(WORDS).unwrap();
        let refused = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(prepare(&base, &setup, &words, &temp.0.join("none.tar")));
        assert!(matches!(refused, Err(Failed::Backup(_))), "{refused:?}");
        // Not even the clearing up.
        assert!(nth(&base, 1).exists() && !nth(&base, 2).exists());
    }

    #[test]
    fn folders_flush_to_disk() {
        let temp = TempDir::new("sync");
        sync_dir(&temp.0).unwrap();
        fs::write(temp.0.join("file"), b"").unwrap();
        sync_dir(&temp.0).unwrap();
        assert!(sync_dir(&temp.0.join("missing")).is_err());
    }
}
