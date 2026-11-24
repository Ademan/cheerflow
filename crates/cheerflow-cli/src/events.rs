//! `cheerflow events`: the ledger's event log, the pilot's instrumentation
//! (`cheerflow-wallet.md` §3.15), as JSON lines for analysis. Reads the
//! ledger read-only, so it can run beside the service.

use std::path::Path;

use cheerflow_service::instrument;
use cheerflow_service::startup::LEDGER_FILE;

#[derive(clap::Args)]
pub struct Args {
    /// Only events after this row id (the last line's `id`, to continue)
    #[arg(long, default_value_t = 0)]
    after: i64,
    /// Only events at or after this time, in Unix seconds
    #[arg(long, default_value_t = 0)]
    since: u64,
    /// Only events of this kind (repeatable)
    #[arg(long = "kind")]
    kinds: Vec<String>,
    /// Include what viewers wrote, such as a name or message edited in
    /// review; left out by default
    #[arg(long)]
    unredacted: bool,
}

pub fn run(datadir: &Path, args: Args) -> anyhow::Result<()> {
    let events = instrument::read_events(
        &datadir.join(LEDGER_FILE),
        args.after,
        args.since,
        &args.kinds,
    )?;
    for mut event in events {
        if !args.unredacted {
            event.redact();
        }
        println!("{}", event.to_json());
    }
    Ok(())
}
