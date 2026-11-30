//! `cheerflow restore`: a wallet from its recovery words and a backup file
//! (`restore-proposal.md` §2), into a data directory with no wallet yet.
//! For testing; the app's restore is in its Settings, and can also replace
//! a wallet that has never received anything.

use std::path::{Path, PathBuf};

use bitcoin::Network;
use cheerflow_service::restore;
use cheerflow_service::wallet::{RegtestStack, Setup};
use tokio::io::AsyncBufReadExt;

use crate::serve::{DEFAULT_REGTEST_ENV, regtest_datadir};

#[derive(clap::Args)]
pub struct Args {
    /// The backup file (`cheerflow-<network>-<time>.tar`, from a `backups`
    /// folder). The recovery words are read from stdin, so they stay out of
    /// the shell's history
    #[arg(long, value_name = "FILE")]
    backup: PathBuf,
    /// Install the restore even if Bark's recovery couldn't decide on some
    /// funds
    #[arg(long)]
    incomplete_ok: bool,
    /// Restore onto the local regtest stack, into `serve --regtest`'s
    /// wallet directory unless --datadir is given
    #[arg(long)]
    regtest: bool,
    /// The regtest stack's env file, written by `regtest up`
    #[arg(long, default_value = DEFAULT_REGTEST_ENV, value_name = "FILE")]
    regtest_env: PathBuf,
}

impl Args {
    /// The wallet directory when none is given, as for `serve`.
    pub fn default_datadir(&self) -> Option<PathBuf> {
        self.regtest.then(|| regtest_datadir(&self.regtest_env))
    }
}

pub async fn run(datadir: &Path, network: Network, args: Args) -> anyhow::Result<()> {
    let setup = if args.regtest {
        RegtestStack::read(&args.regtest_env)?.setup()
    } else {
        Setup::new(network)?
    };
    // A crash during an earlier install is finished first, so it isn't
    // taken for no wallet.
    restore::finish_interrupted(datadir)?;
    anyhow::ensure!(
        !datadir.exists(),
        "{} already exists; restore into a new --datadir (the app can replace a wallet that has never received anything)",
        datadir.display()
    );

    eprintln!("Type or paste the recovery words, then press Enter:");
    let mut words = String::new();
    tokio::io::BufReader::new(tokio::io::stdin())
        .read_line(&mut words)
        .await?;
    let mnemonic = restore::parse_words(&words)?;
    words.clear();

    println!(
        "Checking {} and recovering the funds from the Ark server…",
        args.backup.display()
    );
    let prepared = restore::prepare(datadir, &setup, &mnemonic, &args.backup).await?;
    let recovery = &prepared.recovery;
    println!(
        "Backup of {} (Cheerflow {}); recovered {} VTXOs, {} sats; keys stored to {:?}",
        prepared.manifest.created_at,
        prepared.manifest.app_version,
        recovery.recovered,
        recovery.recovered_sats,
        prepared.keys_stored_to,
    );
    if recovery.in_progress {
        println!(
            "Still recovering {} VTXOs ({} sats): the restored wallet's syncs carry on until the Ark server decides on them",
            recovery.failed, recovery.failed_sats
        );
    }
    if !recovery.complete() {
        println!(
            "Incomplete: {} VTXOs ({} sats) undecided, {} ({} sats) given up on, {} found beyond the gap limit, {} exited",
            recovery.failed,
            recovery.failed_sats,
            recovery.abandoned,
            recovery.abandoned_sats,
            recovery.foreign,
            recovery.exited
        );
        if !args.incomplete_ok {
            anyhow::bail!(
                "not installed; run again to retry, or pass --incomplete-ok to keep what came back (left in {})",
                prepared.dir.display()
            );
        }
    }
    restore::install(datadir, None)?;
    println!(
        "Restored into {}; start it with `serve`.",
        datadir.display()
    );
    println!(
        "Never run the old installation again: two wallets on these words answer the same cheers and spend the same funds."
    );
    Ok(())
}
