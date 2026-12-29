//! Values the app keeps about its streamer and its own setup, typed by the
//! value they name, so a caller can't ask for one that doesn't exist or
//! read it as the wrong type.
//!
//! Each value is a marker type implementing the sealed [`UserValue`]: its
//! [`UserValue::Value`] is what it holds, and where it's stored stays here.
//! Read them from the [`Ledger`] before the service runs, and through the
//! loop ([`crate::run::user_value`], [`crate::run::set_user_value`]) while it
//! does.

use std::path::PathBuf;

use nostr::types::Timestamp;
use rusqlite::params;

use crate::ledger::Ledger;

mod sealed {
    pub trait Sealed {}
}

/// A value the app keeps. Sealed: the values are the ones defined here.
pub trait UserValue: sealed::Sealed + Send + Sync + 'static {
    type Value: Send + Sync + 'static;

    #[doc(hidden)]
    fn read(ledger: &Ledger) -> anyhow::Result<Self::Value>;

    #[doc(hidden)]
    fn write(ledger: &mut Ledger, value: &Self::Value) -> anyhow::Result<()>;
}

/// When the streamer said they saved their recovery words; `None` until
/// then (`cheerflow-wallet.md` §3.1.1).
pub struct WordsSavedAt;

/// When first-run overlay setup ran (the alert box was created, or
/// overlays already existed); `None` until then. Removing the alert box
/// doesn't clear it, so it isn't created again.
pub struct AlertCreatedAt;

/// Out-of-round funds are refreshed once paused above this many sats
/// (`cheerflow-wallet.md` §3.12); [`crate::refresh::ON_PAUSE`] unless set.
pub struct RefreshOnPause;

/// Out-of-round funds are refreshed while accepting above this many sats;
/// [`crate::refresh::WHILE_ACCEPTING`] unless set.
pub struct RefreshWhileAccepting;

/// Which unit the balance shows first: [`BalanceUnit::Local`] (the
/// streamer's currency) unless set.
pub struct BalanceFirst;

/// A second folder backups are written to, besides the data directory's
/// (`backups-proposal.md` §2.5): an absolute path, or `None`.
pub struct BackupFolder;

/// When the streamer said they don't want a second backup folder, so the
/// reminder stops; `None` until then.
pub struct BackupFolderDeclinedAt;

/// When this ledger was restored from a backup ([`crate::restore`]), until
/// the streamer has read what to do next; `None` otherwise.
pub struct RestoredAt;

/// Whether OBS's streaming events start and end stream sessions
/// (`stream-sessions-proposal.md` §3); on unless set.
pub struct SessionsFollowObs;

/// Whether a stream starting accepts cheers; on unless set.
pub struct AcceptOnStreamStart;

/// The words hidden in cheer names and messages on stream
/// ([`crate::filter`]); [`crate::filter::built_in`] unless set.
pub struct BlockedWords;

/// A unit for the balance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BalanceUnit {
    /// The streamer's currency, when there's a rate for it.
    #[default]
    Local,
    Sats,
}

impl sealed::Sealed for WordsSavedAt {}
impl sealed::Sealed for BalanceFirst {}
impl sealed::Sealed for AlertCreatedAt {}
impl sealed::Sealed for RefreshOnPause {}
impl sealed::Sealed for RefreshWhileAccepting {}
impl sealed::Sealed for BackupFolder {}
impl sealed::Sealed for BackupFolderDeclinedAt {}
impl sealed::Sealed for RestoredAt {}
impl sealed::Sealed for SessionsFollowObs {}
impl sealed::Sealed for AcceptOnStreamStart {}
impl sealed::Sealed for BlockedWords {}

impl UserValue for BlockedWords {
    type Value = Vec<String>;

    fn read(ledger: &Ledger) -> anyhow::Result<Self::Value> {
        let words: Option<String> =
            ledger
                .conn
                .query_row("SELECT blocked_words FROM app_settings", [], |row| {
                    row.get(0)
                })?;
        Ok(words.map_or_else(crate::filter::built_in, |words| {
            crate::filter::parse(&words)
        }))
    }

    fn write(ledger: &mut Ledger, value: &Self::Value) -> anyhow::Result<()> {
        // Through `parse`, so what's stored reads back the same.
        let words = crate::filter::parse(&value.join("\n")).join("\n");
        ledger
            .conn
            .execute("UPDATE app_settings SET blocked_words = ?1", params![words])?;
        Ok(())
    }
}

impl UserValue for SessionsFollowObs {
    type Value = bool;

    fn read(ledger: &Ledger) -> anyhow::Result<Self::Value> {
        Ok(read_setting(ledger, "sessions_follow_obs")? != Some(0))
    }

    fn write(ledger: &mut Ledger, value: &Self::Value) -> anyhow::Result<()> {
        write_setting(ledger, "sessions_follow_obs", u64::from(*value))
    }
}

impl UserValue for AcceptOnStreamStart {
    type Value = bool;

    fn read(ledger: &Ledger) -> anyhow::Result<Self::Value> {
        Ok(read_setting(ledger, "accept_on_stream_start")? != Some(0))
    }

    fn write(ledger: &mut Ledger, value: &Self::Value) -> anyhow::Result<()> {
        write_setting(ledger, "accept_on_stream_start", u64::from(*value))
    }
}

impl UserValue for BackupFolder {
    type Value = Option<PathBuf>;

    fn read(ledger: &Ledger) -> anyhow::Result<Self::Value> {
        let folder: Option<String> =
            ledger
                .conn
                .query_row("SELECT backup_folder FROM app_settings", [], |row| {
                    row.get(0)
                })?;
        Ok(folder.map(PathBuf::from))
    }

    fn write(ledger: &mut Ledger, value: &Self::Value) -> anyhow::Result<()> {
        let folder = match value {
            Some(folder) => {
                anyhow::ensure!(
                    folder.is_absolute(),
                    "a backup folder must be an absolute path"
                );
                Some(
                    folder
                        .to_str()
                        .ok_or_else(|| anyhow::anyhow!("the folder's path isn't valid Unicode"))?,
                )
            }
            None => None,
        };
        ledger.conn.execute(
            "UPDATE app_settings SET backup_folder = ?1",
            params![folder],
        )?;
        Ok(())
    }
}

impl UserValue for BackupFolderDeclinedAt {
    type Value = Option<Timestamp>;

    fn read(ledger: &Ledger) -> anyhow::Result<Self::Value> {
        read_setup_time(ledger, "backup_folder_declined_at")
    }

    fn write(ledger: &mut Ledger, value: &Self::Value) -> anyhow::Result<()> {
        write_setup_time(ledger, "backup_folder_declined_at", *value)
    }
}

impl UserValue for RestoredAt {
    type Value = Option<Timestamp>;

    fn read(ledger: &Ledger) -> anyhow::Result<Self::Value> {
        read_setup_time(ledger, "restored_at")
    }

    fn write(ledger: &mut Ledger, value: &Self::Value) -> anyhow::Result<()> {
        write_setup_time(ledger, "restored_at", *value)
    }
}

impl UserValue for RefreshOnPause {
    type Value = u64;

    fn read(ledger: &Ledger) -> anyhow::Result<Self::Value> {
        Ok(read_setting(ledger, "refresh_on_pause_sats")?.unwrap_or(crate::refresh::ON_PAUSE))
    }

    fn write(ledger: &mut Ledger, value: &Self::Value) -> anyhow::Result<()> {
        write_setting(ledger, "refresh_on_pause_sats", *value)
    }
}

impl UserValue for RefreshWhileAccepting {
    type Value = u64;

    fn read(ledger: &Ledger) -> anyhow::Result<Self::Value> {
        Ok(read_setting(ledger, "refresh_while_accepting_sats")?
            .unwrap_or(crate::refresh::WHILE_ACCEPTING))
    }

    fn write(ledger: &mut Ledger, value: &Self::Value) -> anyhow::Result<()> {
        write_setting(ledger, "refresh_while_accepting_sats", *value)
    }
}

impl UserValue for BalanceFirst {
    type Value = BalanceUnit;

    fn read(ledger: &Ledger) -> anyhow::Result<Self::Value> {
        let unit: Option<String> =
            ledger
                .conn
                .query_row("SELECT balance_first FROM app_settings", [], |row| {
                    row.get(0)
                })?;
        Ok(match unit.as_deref() {
            Some("sats") => BalanceUnit::Sats,
            _ => BalanceUnit::Local,
        })
    }

    fn write(ledger: &mut Ledger, value: &Self::Value) -> anyhow::Result<()> {
        let unit = match value {
            BalanceUnit::Local => "local",
            BalanceUnit::Sats => "sats",
        };
        ledger
            .conn
            .execute("UPDATE app_settings SET balance_first = ?1", params![unit])?;
        Ok(())
    }
}

/// `column` of `app_settings`: one of its own, never from a caller.
fn read_setting(ledger: &Ledger, column: &'static str) -> anyhow::Result<Option<u64>> {
    let value: Option<i64> =
        ledger
            .conn
            .query_row(&format!("SELECT {column} FROM app_settings"), [], |row| {
                row.get(0)
            })?;
    Ok(value.map(u64::try_from).transpose()?)
}

fn write_setting(ledger: &mut Ledger, column: &'static str, value: u64) -> anyhow::Result<()> {
    ledger.conn.execute(
        &format!("UPDATE app_settings SET {column} = ?1"),
        params![i64::try_from(value)?],
    )?;
    Ok(())
}

impl UserValue for WordsSavedAt {
    type Value = Option<Timestamp>;

    fn read(ledger: &Ledger) -> anyhow::Result<Self::Value> {
        read_setup_time(ledger, "words_saved_at")
    }

    fn write(ledger: &mut Ledger, value: &Self::Value) -> anyhow::Result<()> {
        write_setup_time(ledger, "words_saved_at", *value)
    }
}

impl UserValue for AlertCreatedAt {
    type Value = Option<Timestamp>;

    fn read(ledger: &Ledger) -> anyhow::Result<Self::Value> {
        read_setup_time(ledger, "alert_created_at")
    }

    fn write(ledger: &mut Ledger, value: &Self::Value) -> anyhow::Result<()> {
        write_setup_time(ledger, "alert_created_at", *value)
    }
}

/// `column` of `app_setup`: one of its own, never from a caller.
fn read_setup_time(ledger: &Ledger, column: &'static str) -> anyhow::Result<Option<Timestamp>> {
    let secs: Option<i64> =
        ledger
            .conn
            .query_row(&format!("SELECT {column} FROM app_setup"), [], |row| {
                row.get(0)
            })?;
    Ok(secs
        .map(u64::try_from)
        .transpose()?
        .map(Timestamp::from_secs))
}

fn write_setup_time(
    ledger: &mut Ledger,
    column: &'static str,
    value: Option<Timestamp>,
) -> anyhow::Result<()> {
    let secs = value.map(|at| i64::try_from(at.as_secs())).transpose()?;
    ledger.conn.execute(
        &format!("UPDATE app_setup SET {column} = ?1"),
        params![secs],
    )?;
    Ok(())
}

impl Ledger {
    /// The value `_which` names.
    pub fn user_value<V: UserValue>(&self, _which: V) -> anyhow::Result<V::Value> {
        V::read(self)
    }

    /// Sets the value `_which` names.
    pub fn set_user_value<V: UserValue>(
        &mut self,
        _which: V,
        value: V::Value,
    ) -> anyhow::Result<()> {
        V::write(self, &value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::tests::{TempLedger, identity};

    #[test]
    fn keeps_the_setup_marks() {
        let temp = TempLedger::new("user-values");
        let mut ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(ledger.user_value(WordsSavedAt).unwrap(), None);
        assert_eq!(ledger.user_value(AlertCreatedAt).unwrap(), None);
        let at = Timestamp::from_secs(1_700_000_000);
        ledger.set_user_value(WordsSavedAt, Some(at)).unwrap();
        drop(ledger);
        let mut ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(ledger.user_value(WordsSavedAt).unwrap(), Some(at));
        assert_eq!(ledger.user_value(AlertCreatedAt).unwrap(), None);
        ledger.set_user_value(WordsSavedAt, None).unwrap();
        assert_eq!(ledger.user_value(WordsSavedAt).unwrap(), None);
    }

    #[test]
    fn the_balance_shows_the_local_currency_first_until_set() {
        let temp = TempLedger::new("balance-first");
        let mut ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(ledger.user_value(BalanceFirst).unwrap(), BalanceUnit::Local);
        ledger
            .set_user_value(BalanceFirst, BalanceUnit::Sats)
            .unwrap();
        drop(ledger);
        let mut ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(ledger.user_value(BalanceFirst).unwrap(), BalanceUnit::Sats);
        ledger
            .set_user_value(BalanceFirst, BalanceUnit::Local)
            .unwrap();
        assert_eq!(ledger.user_value(BalanceFirst).unwrap(), BalanceUnit::Local);
    }

    #[test]
    fn blocked_words_are_the_built_in_list_until_set() {
        let temp = TempLedger::new("blocked-words");
        let mut ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        let built_in = crate::filter::built_in();
        assert_eq!(ledger.user_value(BlockedWords).unwrap(), built_in);
        // Fewer, and one more.
        let mut fewer = built_in[2..].to_vec();
        fewer.push("Darn".to_owned());
        ledger.set_user_value(BlockedWords, fewer.clone()).unwrap();
        drop(ledger);
        let mut ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        fewer.last_mut().unwrap().make_ascii_lowercase();
        assert_eq!(ledger.user_value(BlockedWords).unwrap(), fewer);
        // None at all stays none, not the built-in list.
        ledger.set_user_value(BlockedWords, Vec::new()).unwrap();
        assert_eq!(
            ledger.user_value(BlockedWords).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn refresh_thresholds_default_until_set() {
        let temp = TempLedger::new("user-settings");
        let mut ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(
            ledger.user_value(RefreshOnPause).unwrap(),
            crate::refresh::ON_PAUSE
        );
        ledger
            .set_user_value(RefreshWhileAccepting, 100_000)
            .unwrap();
        assert_eq!(ledger.user_value(RefreshWhileAccepting).unwrap(), 100_000);
        assert!(
            ledger.set_user_value(RefreshOnPause, 0).is_err(),
            "the schema refuses zero"
        );
    }
}
