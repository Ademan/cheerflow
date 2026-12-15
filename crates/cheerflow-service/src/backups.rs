//! Taking backups ([`crate::backup`]) from the service loop: when, where and
//! how many are kept (`restore-proposal.md` §1, `backups-proposal.md` §2.3,
//! §2.5).
//!
//! - **When:** [`QUIET`] after the last change to the ledger that matters
//!   ([`Ledger::backup_changes`]), at most one per [`QUIET`]; on quit, if
//!   anything changed; and at least every [`DAILY`], changed or not, so a
//!   backup's age says how much could be missing. The numbers are a first
//!   pass, to revisit and tune.
//! - **Where:** `backups/` in the data directory, and a second folder the
//!   streamer picks ([`BackupFolder`]), read at each backup (§2.5).
//! - **Kept:** every backup from the last day, then the newest of each day
//!   for 30 days, then the newest of each month. The newest is never
//!   deleted.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use bitcoin::Network;

use crate::backup::{self, BackupKey};
use crate::ledger::{BackupAttempt, BackupWhy, Ledger};
use crate::user_value::BackupFolder;

/// How long the ledger must be quiet before a backup, and the least time
/// between two.
pub const QUIET: u64 = 5 * 60;
/// The most time between two backups.
pub const DAILY: u64 = 24 * 60 * 60;
/// The folder in the data directory.
pub const FOLDER: &str = "backups";
/// Where the ledger is copied before it goes into a backup: in the data
/// directory, not a backup folder, since it isn't encrypted.
const SNAPSHOT: &str = "backup-snapshot.sqlite3";
const DAY: u64 = 24 * 60 * 60;

/// When a backup is due, from what the loop has seen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Schedule {
    /// The change count when last looked at, and when it last moved.
    seen: Option<(i64, u64)>,
    /// The change count the last good backup holds, and when it was taken.
    last_ok: Option<(i64, u64)>,
    /// When the last attempt was, good or not.
    last_attempt: Option<u64>,
}

impl Schedule {
    /// From the ledger's record of backups.
    pub fn new(last_ok: Option<(u64, i64)>, last_attempt: Option<u64>) -> Schedule {
        Schedule {
            seen: None,
            last_ok: last_ok.map(|(at, changes)| (changes, at)),
            last_attempt,
        }
    }

    /// Notes the change count at `now`.
    pub fn observe(&mut self, changes: i64, now: u64) {
        match self.seen {
            Some((seen, _)) if seen == changes => {}
            _ => self.seen = Some((changes, now)),
        }
    }

    /// Whether the ledger holds changes no good backup has.
    pub fn changed(&self) -> bool {
        match (self.seen, self.last_ok) {
            (Some((seen, _)), Some((backed_up, _))) => seen != backed_up,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }

    /// Whether a backup is due at `now`, and why.
    pub fn due(&self, now: u64) -> Option<BackupWhy> {
        let since = |at: Option<u64>| at.map_or(u64::MAX, |at| now.saturating_sub(at));
        if since(self.last_attempt) < QUIET {
            return None;
        }
        if self.changed()
            && self
                .seen
                .is_some_and(|(_, moved)| now.saturating_sub(moved) >= QUIET)
        {
            return Some(BackupWhy::Changed);
        }
        // With no good backup yet, the ledger counts as changed, above.
        if self
            .last_ok
            .is_some_and(|(_, at)| now.saturating_sub(at) >= DAILY)
        {
            return Some(BackupWhy::Daily);
        }
        None
    }

    fn attempted(&mut self, changes: i64, at: u64, ok: bool) {
        self.last_attempt = Some(at);
        if ok {
            self.last_ok = Some((changes, at));
        }
    }
}

/// Backups for one wallet's data directory.
pub struct Backups {
    datadir: PathBuf,
    key: BackupKey,
    network: Network,
    schedule: Schedule,
}

/// What [`Backups::take`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Taken {
    pub at: u64,
    pub why: BackupWhy,
    pub files: Vec<PathBuf>,
    /// Older backups deleted by the retention rules.
    pub pruned: Vec<PathBuf>,
}

impl Backups {
    /// Backups of `datadir` into its `backups/` folder, with the schedule
    /// as the ledger records it.
    pub fn new(
        datadir: &Path,
        key: BackupKey,
        network: Network,
        ledger: &Ledger,
    ) -> anyhow::Result<Backups> {
        let status = ledger.backup_status()?;
        Ok(Backups {
            datadir: datadir.to_owned(),
            key,
            network,
            schedule: Schedule::new(status.last_ok, status.last_attempt.map(|(at, _)| at)),
        })
    }

    /// Whether a backup is due at `now`, having looked at the ledger.
    pub fn due(&mut self, ledger: &Ledger, now: u64) -> anyhow::Result<Option<BackupWhy>> {
        self.schedule.observe(ledger.backup_changes()?, now);
        Ok(self.schedule.due(now))
    }

    /// Whether the ledger holds changes no backup has, so one is due on quit.
    pub fn due_on_quit(&mut self, ledger: &Ledger, now: u64) -> anyhow::Result<bool> {
        self.schedule.observe(ledger.backup_changes()?, now);
        Ok(self.schedule.changed())
    }

    /// The folders backups go to now: the data directory's, then the
    /// streamer's, if set and not the same.
    pub fn folders(&self, ledger: &Ledger) -> anyhow::Result<Vec<PathBuf>> {
        let mut folders = vec![self.datadir.join(FOLDER)];
        if let Some(second) = ledger.user_value(BackupFolder)?
            && second != folders[0]
        {
            folders.push(second);
        }
        Ok(folders)
    }

    /// Takes a backup into every folder, prunes each, and records the
    /// attempt in the ledger. A folder that fails doesn't stop the others;
    /// the attempt fails if any did.
    pub fn take(&mut self, ledger: &Ledger, why: BackupWhy, now: u64) -> anyhow::Result<Taken> {
        let snapshot = self.datadir.join(SNAPSHOT);
        let changes = ledger.backup_changes()?;
        let result = self.write_all(ledger, &snapshot, now);
        let _ = fs::remove_file(&snapshot);
        let (files, pruned, error) = match result {
            Ok((files, pruned, errors)) if errors.is_empty() => (files, pruned, None),
            Ok((files, pruned, errors)) => (files, pruned, Some(errors.join("; "))),
            Err(error) => (Vec::new(), Vec::new(), Some(format!("{error:#}"))),
        };
        ledger.record_backup(&BackupAttempt {
            at: now,
            changes,
            why,
            files: files.iter().map(|f| f.display().to_string()).collect(),
            error: error.clone(),
        })?;
        self.schedule.attempted(changes, now, error.is_none());
        match error {
            None => Ok(Taken {
                at: now,
                why,
                files,
                pruned,
            }),
            Some(error) => anyhow::bail!("backup failed: {error}"),
        }
    }

    /// The files written, those pruned, and each folder's failure.
    #[allow(clippy::type_complexity)]
    fn write_all(
        &self,
        ledger: &Ledger,
        snapshot: &Path,
        now: u64,
    ) -> anyhow::Result<(Vec<PathBuf>, Vec<PathBuf>, Vec<String>)> {
        let folders = self.folders(ledger)?;
        // A snapshot left by a crash would make `VACUUM INTO` fail.
        let _ = fs::remove_file(snapshot);
        ledger.snapshot(snapshot)?;
        let overlay = self.datadir.join("overlay");
        let (mut files, mut pruned, mut errors) = (Vec::new(), Vec::new(), Vec::new());
        for (i, folder) in folders.iter().enumerate() {
            // The streamer's folder is never created: on a drive that isn't
            // mounted, that would put it on the system disk instead.
            let ready = match i {
                0 => fs::create_dir_all(folder)
                    .with_context(|| format!("couldn't create {}", folder.display())),
                _ if folder.is_dir() => Ok(()),
                _ => Err(anyhow::anyhow!(
                    "{} isn't there (is its drive connected?)",
                    folder.display()
                )),
            };
            let written = ready.and_then(|()| {
                let out = free_name(folder, self.network, now);
                backup::write(&out, &self.key, self.network, now, snapshot, &overlay)?;
                Ok(out)
            });
            match written {
                Ok(out) => {
                    files.push(out);
                    match prune(folder, self.network, now) {
                        Ok(gone) => pruned.extend(gone),
                        Err(error) => errors.push(format!("{}: {error:#}", folder.display())),
                    }
                }
                Err(error) => errors.push(format!("{}: {error:#}", folder.display())),
            }
        }
        Ok((files, pruned, errors))
    }
}

/// A backup's file name: `cheerflow-<network>-<UTC time>.tar`, with `-2`,
/// `-3`... if a backup already has that second.
fn free_name(folder: &Path, network: Network, at: u64) -> PathBuf {
    let base = format!("cheerflow-{network}-{}", utc(at));
    let mut path = folder.join(format!("{base}.tar"));
    let mut n = 2;
    while path.exists() {
        path = folder.join(format!("{base}-{n}.tar"));
        n += 1;
    }
    path
}

/// The backups for `network` in `folder`, by the time in their names.
fn listed(folder: &Path, network: Network) -> anyhow::Result<Vec<(u64, PathBuf)>> {
    let prefix = format!("cheerflow-{network}-");
    let mut found = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(rest) = name
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(".tar"))
        else {
            continue;
        };
        // `<time>` or `<time>-<n>`.
        let time = rest.split('-').next().unwrap_or(rest);
        if let Some(at) = parse_utc(time)
            && entry.file_type()?.is_file()
        {
            found.push((at, entry.path()));
        }
    }
    found.sort();
    Ok(found)
}

/// Deletes the backups for `network` in `folder` that the retention rules
/// don't keep, and returns them.
fn prune(folder: &Path, network: Network, now: u64) -> anyhow::Result<Vec<PathBuf>> {
    let found = listed(folder, network)?;
    let times: Vec<u64> = found.iter().map(|(at, _)| *at).collect();
    let keep = kept(&times, now);
    let mut gone = Vec::new();
    for (i, (_, path)) in found.into_iter().enumerate() {
        if !keep[i] {
            fs::remove_file(&path)
                .with_context(|| format!("couldn't delete {}", path.display()))?;
            gone.push(path);
        }
    }
    Ok(gone)
}

/// Which of `times` (sorted, oldest first) to keep at `now`: all from the
/// last day; the newest of each day for 30 days; the newest of each month
/// before that; and always the newest of all.
fn kept(times: &[u64], now: u64) -> Vec<bool> {
    let mut keep = vec![false; times.len()];
    // The newest in each bucket, by index; later indices are newer.
    let mut newest: BTreeMap<(u8, i64), usize> = BTreeMap::new();
    for (i, &at) in times.iter().enumerate() {
        let age = now.saturating_sub(at);
        if age < DAY {
            keep[i] = true;
        } else if age < 30 * DAY {
            newest.insert((0, (at / DAY) as i64), i);
        } else {
            let (year, month, _) = civil(at / DAY);
            newest.insert((1, year * 12 + month as i64), i);
        }
    }
    for i in newest.into_values() {
        keep[i] = true;
    }
    if let Some(last) = keep.last_mut() {
        *last = true;
    }
    keep
}

/// `YYYYMMDDTHHMMSSZ`.
pub(crate) fn utc(at: u64) -> String {
    let (year, month, day) = civil(at / DAY);
    let secs = at % DAY;
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

fn parse_utc(text: &str) -> Option<u64> {
    let b = text.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let num = |range: std::ops::Range<usize>| -> Option<u64> {
        let part = text.get(range)?;
        part.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    let (year, month, day) = (num(0..4)?, num(4..6)?, num(6..8)?);
    let (hour, minute, second) = (num(9..11)?, num(11..13)?, num(13..15)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let days = days_from_civil(year as i64, month as u32, day as u32);
    let at = days.checked_mul(DAY as i64)? + (hour * 3600 + minute * 60 + second) as i64;
    let at = u64::try_from(at).ok()?;
    // Reject dates like 0231 that don't round-trip.
    (utc(at) == text).then_some(at)
}

/// The date of day `days` since 1970-01-01 (Howard Hinnant's algorithm).
fn civil(days: u64) -> (i64, u32, u32) {
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let mp = (month as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::tests::{TempLedger, identity};

    const NOW: u64 = 1_764_400_000; // 2025-11-29T07:06:40Z

    #[test]
    fn times_name_files_and_read_back() {
        assert_eq!(utc(0), "19700101T000000Z");
        assert_eq!(utc(NOW), "20251129T070640Z");
        assert_eq!(utc(951_782_400), "20000229T000000Z");
        for at in [0, NOW, 951_782_400, 4_102_444_799] {
            assert_eq!(parse_utc(&utc(at)), Some(at));
        }
        for bad in [
            "20251129T070640",
            "20250231T000000Z",
            "20251329T000000Z",
            "2025112xT070640Z",
            "+0251129T070640Z",
        ] {
            assert_eq!(parse_utc(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_backup_waits_for_the_ledger_to_be_quiet() {
        let mut schedule = Schedule::new(Some((NOW - 600, 10)), Some(NOW - 600));
        schedule.observe(10, NOW);
        assert!(!schedule.changed());
        assert_eq!(schedule.due(NOW), None);

        schedule.observe(11, NOW);
        assert_eq!(schedule.due(NOW + QUIET - 1), None);
        // Still changing: the wait starts again.
        schedule.observe(12, NOW + 200);
        assert_eq!(schedule.due(NOW + QUIET), None);
        assert_eq!(schedule.due(NOW + 200 + QUIET), Some(BackupWhy::Changed));

        schedule.attempted(12, NOW + 500, true);
        assert!(!schedule.changed());
        assert_eq!(schedule.due(NOW + 500 + QUIET), None);
    }

    #[test]
    fn at_most_one_per_quiet_period_even_after_a_failure() {
        let mut schedule = Schedule::new(None, None);
        schedule.observe(1, NOW);
        assert_eq!(schedule.due(NOW + QUIET), Some(BackupWhy::Changed));
        schedule.attempted(1, NOW + QUIET, false);
        assert!(schedule.changed(), "a failed backup holds nothing");
        assert_eq!(schedule.due(NOW + 2 * QUIET - 1), None);
        assert_eq!(schedule.due(NOW + 2 * QUIET), Some(BackupWhy::Changed));
    }

    #[test]
    fn a_day_without_a_backup_takes_one_unchanged() {
        let mut schedule = Schedule::new(Some((NOW, 5)), Some(NOW));
        schedule.observe(5, NOW + 10);
        assert_eq!(schedule.due(NOW + DAILY - 1), None);
        assert_eq!(schedule.due(NOW + DAILY), Some(BackupWhy::Daily));
    }

    #[test]
    fn retention_keeps_the_last_day_then_days_then_months() {
        let hour = 3600;
        let times = [
            NOW - 400 * DAY,        // a month: kept
            NOW - 400 * DAY + hour, // same month, newer: kept instead
            NOW - 60 * DAY,
            NOW - 10 * DAY - 2 * hour, // a day: superseded
            NOW - 10 * DAY - hour,     // same day, newer: kept
            NOW - 2 * hour,
            NOW - hour,
        ];
        let mut sorted = times.to_vec();
        sorted.sort();
        let keep = kept(&sorted, NOW);
        let kept_times: Vec<u64> = sorted
            .iter()
            .zip(&keep)
            .filter(|(_, k)| **k)
            .map(|(t, _)| *t)
            .collect();
        assert_eq!(
            kept_times,
            [
                NOW - 400 * DAY + hour,
                NOW - 60 * DAY,
                NOW - 10 * DAY - hour,
                NOW - 2 * hour,
                NOW - hour
            ]
        );
        // The newest is kept however old.
        assert_eq!(kept(&[NOW - 100 * DAY], NOW), [true]);
        assert!(kept(&[], NOW).is_empty());
    }

    fn key() -> BackupKey {
        BackupKey::new([9; 32])
    }

    #[test]
    fn taking_a_backup_writes_records_and_prunes() {
        let temp = TempLedger::new("backups-take");
        let ledger = &Ledger::open(&temp.path(), &identity()).unwrap();
        let datadir = temp.path().parent().unwrap().to_owned();
        let mut backups = Backups::new(&datadir, key(), Network::Regtest, ledger).unwrap();

        // A fresh ledger has changes no backup holds.
        assert!(backups.due_on_quit(ledger, NOW).unwrap());
        assert_eq!(backups.due(ledger, NOW).unwrap(), None);
        assert_eq!(
            backups.due(ledger, NOW + QUIET).unwrap(),
            Some(BackupWhy::Changed)
        );

        // An old backup to prune, and another network's, left alone.
        let folder = datadir.join(FOLDER);
        fs::create_dir_all(&folder).unwrap();
        let old = folder.join(format!("cheerflow-regtest-{}.tar", utc(NOW - 40 * DAY)));
        let older = folder.join(format!("cheerflow-regtest-{}.tar", utc(NOW - 41 * DAY)));
        let other = folder.join(format!("cheerflow-bitcoin-{}.tar", utc(NOW - 41 * DAY)));
        for file in [&old, &older, &other] {
            fs::write(file, b"x").unwrap();
        }

        let taken = backups
            .take(ledger, BackupWhy::Changed, NOW + QUIET)
            .unwrap();
        assert_eq!(taken.files.len(), 1);
        assert_eq!(
            taken.files[0].file_name().unwrap().to_str().unwrap(),
            format!("cheerflow-regtest-{}.tar", utc(NOW + QUIET))
        );
        assert_eq!(taken.pruned, std::slice::from_ref(&older));
        assert!(old.exists() && other.exists() && !older.exists());
        assert!(!datadir.join(SNAPSHOT).exists());
        // The snapshot is private while it exists.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let probe = datadir.join("probe.sqlite3");
            ledger.snapshot(&probe).unwrap();
            assert_eq!(
                fs::metadata(&probe).unwrap().permissions().mode() & 0o777,
                0o600
            );
            fs::remove_file(&probe).unwrap();
        }

        // It opens, and holds the ledger as it was.
        let opened = backup::open(&taken.files[0], &key(), Network::Regtest).unwrap();
        let restored = datadir.join("restored");
        fs::create_dir_all(&restored).unwrap();
        opened.unpack(&restored).unwrap();
        let copy = Ledger::open(&restored.join(crate::startup::LEDGER_FILE), &identity()).unwrap();
        assert_eq!(copy.backup_changes().unwrap(), taken_changes(ledger));

        // Recorded, so the schedule survives a restart; nothing new is due.
        let status = ledger.backup_status().unwrap();
        assert_eq!(status.last_ok.map(|(at, _)| at), Some(NOW + QUIET));
        assert_eq!(status.last_attempt, Some((NOW + QUIET, None)));
        let mut again = Backups::new(&datadir, key(), Network::Regtest, ledger).unwrap();
        assert!(!again.due_on_quit(ledger, NOW + 2 * QUIET).unwrap());
        assert_eq!(again.due(ledger, NOW + 3 * QUIET).unwrap(), None);

        // Recording it changed nothing that counts.
        assert!(!backups.due_on_quit(ledger, NOW + 2 * QUIET).unwrap());

        // A second in the same second gets a name of its own.
        let second = backups.take(ledger, BackupWhy::Quit, NOW + QUIET).unwrap();
        assert!(second.files[0].to_str().unwrap().ends_with("Z-2.tar"));
    }

    fn taken_changes(ledger: &Ledger) -> i64 {
        ledger.backup_status().unwrap().last_ok.unwrap().1
    }

    #[test]
    fn changes_count_but_the_log_does_not() {
        let temp = TempLedger::new("backups-count");
        let ledger = &Ledger::open(&temp.path(), &identity()).unwrap();
        let before = ledger.backup_changes().unwrap();
        ledger
            .log_event(
                "status",
                None,
                &serde_json::json!({}),
                nostr::types::Timestamp::from_secs(NOW),
            )
            .unwrap();
        assert_eq!(ledger.backup_changes().unwrap(), before);
        ledger
            .add_to_pool(1, "tark1", nostr::types::Timestamp::from_secs(NOW))
            .unwrap();
        assert_eq!(ledger.backup_changes().unwrap(), before + 1);
    }

    #[test]
    fn a_folder_that_fails_is_recorded() {
        let temp = TempLedger::new("backups-fail");
        let ledger = &Ledger::open(&temp.path(), &identity()).unwrap();
        let datadir = temp.path().parent().unwrap().to_owned();
        // A file where the folder should be.
        fs::write(datadir.join(FOLDER), b"not a folder").unwrap();
        let mut backups = Backups::new(&datadir, key(), Network::Regtest, ledger).unwrap();
        assert!(backups.take(ledger, BackupWhy::Quit, NOW).is_err());
        let status = ledger.backup_status().unwrap();
        assert_eq!(status.last_ok, None);
        assert!(
            status
                .last_attempt
                .unwrap()
                .1
                .unwrap()
                .contains("couldn't create")
        );
    }

    #[test]
    fn a_second_folder_gets_every_backup_too() {
        let temp = TempLedger::new("backups-second");
        let ledger = &mut Ledger::open(&temp.path(), &identity()).unwrap();
        let datadir = temp.path().parent().unwrap().to_owned();
        let mut backups = Backups::new(&datadir, key(), Network::Regtest, ledger).unwrap();
        assert_eq!(backups.folders(ledger).unwrap(), [datadir.join(FOLDER)]);

        // The same folder as the data directory's counts once.
        ledger
            .set_user_value(BackupFolder, Some(datadir.join(FOLDER)))
            .unwrap();
        assert_eq!(backups.folders(ledger).unwrap().len(), 1);

        let second = datadir.join("stick").join("cheerflow");
        fs::create_dir_all(&second).unwrap();
        ledger
            .set_user_value(BackupFolder, Some(second.clone()))
            .unwrap();
        let taken = backups.take(ledger, BackupWhy::Quit, NOW).unwrap();
        assert_eq!(taken.files.len(), 2, "{:?}", taken.files);
        assert!(taken.files[1].starts_with(&second), "{:?}", taken.files);
        for file in &taken.files {
            backup::open(file, &key(), Network::Regtest).unwrap();
        }

        // The stick is gone: the data directory still gets its copy, and
        // the attempt fails, saying which folder.
        fs::remove_dir_all(datadir.join("stick")).unwrap();
        let error = backups
            .take(ledger, BackupWhy::Quit, NOW + QUIET)
            .unwrap_err()
            .to_string();
        assert!(error.contains("isn't there"), "{error}");
        assert!(!second.exists(), "not created");
        let status = ledger.backup_status().unwrap();
        assert_eq!(status.last_ok.map(|(at, _)| at), Some(NOW));
        assert_eq!(
            listed(&datadir.join(FOLDER), Network::Regtest)
                .unwrap()
                .len(),
            2
        );
    }
}
