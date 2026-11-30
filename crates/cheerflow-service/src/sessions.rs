//! Stream sessions: when one starts, continues and ends
//! (`stream-sessions-proposal.md` §3). The loop applies these to its ledger
//! when OBS reports streaming or the streamer presses a button.
//!
//! - **A start within [`GAP`] of the last end continues that session,** so
//!   a dropped connection or a quick restart doesn't split "this stream".
//!   The streamer can split it again ([`split`]): the old one ends as it
//!   had, and a new one starts when it was continued.
//! - **Quitting or a crash doesn't end a session.** At startup, one left
//!   open is ended when the service was last active, if that's more than
//!   [`GAP`] ago ([`at_startup`]).

use nostr::types::Timestamp;

pub use crate::ledger::ContinuedSession as Continued;
use crate::ledger::{Ledger, SessionBy, StreamSession};

/// How long after a session ends a new start continues it. A first pass.
pub const GAP: u64 = 15 * 60;

/// What starting a stream did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Started {
    /// A new session.
    New(StreamSession),
    /// The last session, ended less than [`GAP`] ago, open again.
    Continued(Continued),
    /// One was open already.
    AlreadyOpen(StreamSession),
}

/// Starts a stream at `now`: continues the last session if it ended less
/// than [`GAP`] ago, else starts a new one.
pub fn start(ledger: &Ledger, now: Timestamp, by: SessionBy) -> anyhow::Result<Started> {
    if let Some(open) = ledger.current_session()? {
        return Ok(Started::AlreadyOpen(open));
    }
    let now_secs = now.as_secs();
    let last = ledger.sessions(1)?.into_iter().next();
    if let Some(last) = last
        && let Some(ended_at) = last.ended_at
        && now_secs >= ended_at
        && now_secs - ended_at < GAP
    {
        return Ok(Started::Continued(
            ledger.resume_session(last.id, now_secs)?,
        ));
    }
    Ok(Started::New(ledger.start_session(now, by)?))
}

/// Ends the open session at `now`, if one is.
pub fn end(
    ledger: &Ledger,
    now: Timestamp,
    by: SessionBy,
) -> anyhow::Result<Option<StreamSession>> {
    ledger.end_session(now, by)
}

/// Splits a continued session again: it ends as it had, and a new one
/// starts when it was continued, so nothing paid since moves out of "this
/// stream". `None` if none is waiting (ended, kept, or split already).
pub fn split(ledger: &mut Ledger, by: SessionBy) -> anyhow::Result<Option<StreamSession>> {
    ledger.split_session(by)
}

/// Keeps a continued session as it is; whether one was waiting.
pub fn keep(ledger: &Ledger) -> anyhow::Result<bool> {
    ledger.keep_session()
}

/// At startup: ends a session left open if the service was last active
/// more than [`GAP`] before `now`, at that time. Returns it if so.
pub fn at_startup(ledger: &Ledger, now: Timestamp) -> anyhow::Result<Option<StreamSession>> {
    let Some(open) = ledger.current_session()? else {
        return Ok(None);
    };
    let last = ledger
        .last_activity()?
        .unwrap_or(open.started_at)
        .max(open.started_at);
    if now.as_secs().saturating_sub(last) <= GAP {
        return Ok(None);
    }
    ledger.end_session(Timestamp::from_secs(last), SessionBy::Startup)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::tests::{TempLedger, identity};

    const NOW: u64 = 1_764_400_000;

    fn at(secs: u64) -> Timestamp {
        Timestamp::from_secs(secs)
    }

    #[test]
    fn a_start_within_the_gap_continues_the_last_session() {
        let temp = TempLedger::new("sessions-gap");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        let Started::New(first) = start(&ledger, at(NOW), SessionBy::Obs).unwrap() else {
            panic!("a new session")
        };
        assert!(matches!(
            start(&ledger, at(NOW + 10), SessionBy::App).unwrap(),
            Started::AlreadyOpen(open) if open == first
        ));
        end(&ledger, at(NOW + 3600), SessionBy::Obs).unwrap();

        // Back within 15 minutes: the same session, open again.
        let Started::Continued(continued) =
            start(&ledger, at(NOW + 3600 + GAP - 1), SessionBy::Obs).unwrap()
        else {
            panic!("continued")
        };
        assert_eq!(continued.session.id, first.id);
        assert_eq!(continued.session.ended_at, None);
        assert_eq!(
            (continued.ended_at, continued.ended_by.as_str()),
            (NOW + 3600, "obs")
        );

        // It's in the ledger, so it survives a restart.
        drop(ledger);
        let mut ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(ledger.continued_session().unwrap(), Some(continued.clone()));

        // The streamer splits it: the old one ends as it had, and a new
        // one starts when it was continued.
        let new = split(&mut ledger, SessionBy::App).unwrap().unwrap();
        assert_ne!(new.id, first.id);
        assert_eq!(new.started_at, NOW + 3600 + GAP - 1);
        let listed = ledger.sessions(2).unwrap();
        assert_eq!(listed[1].ended_at, Some(NOW + 3600));
        // Splitting twice does nothing.
        assert_eq!(split(&mut ledger, SessionBy::App).unwrap(), None);
        assert_eq!(ledger.continued_session().unwrap(), None);

        // Continued again, then kept: nothing left to choose.
        end(&ledger, at(NOW + 5000), SessionBy::Obs).unwrap();
        assert!(matches!(
            start(&ledger, at(NOW + 5060), SessionBy::Obs).unwrap(),
            Started::Continued(_)
        ));
        assert!(keep(&ledger).unwrap());
        assert!(!keep(&ledger).unwrap());
        assert_eq!(ledger.continued_session().unwrap(), None);
        // Continued again, then ended: the choice goes with it.
        end(&ledger, at(NOW + 6000), SessionBy::Obs).unwrap();
        start(&ledger, at(NOW + 6060), SessionBy::Obs).unwrap();
        end(&ledger, at(NOW + 6500), SessionBy::App).unwrap();
        assert_eq!(ledger.continued_session().unwrap(), None);

        // Back after the gap: a new session.
        end(&ledger, at(NOW + 7200), SessionBy::App).unwrap();
        assert!(matches!(
            start(&ledger, at(NOW + 7200 + GAP), SessionBy::Obs).unwrap(),
            Started::New(_)
        ));
    }

    #[test]
    fn a_session_left_open_ends_at_startup_only_after_the_gap() {
        let temp = TempLedger::new("sessions-startup");
        let ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(at_startup(&ledger, at(NOW)).unwrap(), None, "none open");
        start(&ledger, at(NOW), SessionBy::Obs).unwrap();
        ledger
            .log_event("status", None, &serde_json::json!({}), at(NOW + 600))
            .unwrap();
        // A crash and a quick restart: still open.
        assert_eq!(at_startup(&ledger, at(NOW + 600 + GAP)).unwrap(), None);
        assert!(ledger.current_session().unwrap().is_some());
        // Back the next day: ended when the service was last active.
        let ended = at_startup(&ledger, at(NOW + 86_400)).unwrap().unwrap();
        assert_eq!(ended.ended_at, Some(NOW + 600));
        assert_eq!(ledger.current_session().unwrap(), None);
    }
}
