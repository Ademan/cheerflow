//! The status strip: what holds now that the streamer should know, each
//! shown while it holds, with its fix. Events go to Activity
//! (`state::Event`); decisions to dialogs. The model is the pilot's, to be
//! reviewed (`open_threads.md`).

use nostr::types::Timestamp;

use crate::review;
use crate::state::{Name, State, group, payments};

/// A backup older than this is warned of: one is taken at least daily
/// while Cheerflow runs.
const BACKUP_AGE: u64 = 24 * 60 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Warning,
    Info,
}

/// Where an entry's fix is, or what it does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fix {
    Review,
    Settings,
    /// The streamer has read what to do after a restore.
    RestoreNoted,
    /// Accept cheers.
    Accept,
    /// Make a continued stream a new one.
    NewStream,
    /// Keep a continued stream as it is.
    KeepStream,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Stable, for the list's keys.
    pub key: String,
    pub severity: Severity,
    pub text: String,
    /// The fixes' buttons: where each goes or what it does, and its label.
    pub fixes: Vec<(Fix, &'static str)>,
}

/// The conditions that hold in `state`, warnings first.
pub fn entries(state: &State) -> Vec<Entry> {
    entries_at(state, Timestamp::now())
}

/// [`entries`], at `now`.
pub fn entries_at(state: &State, now: Timestamp) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut add = |key: String, severity, text: String, fix: Option<(Fix, &'static str)>| {
        entries.push(Entry {
            key,
            severity,
            text,
            fixes: fix.into_iter().collect(),
        })
    };

    // Live while paused: viewers who cheer get no answer, and only the
    // streamer can notice (`stream-sessions-proposal.md` §3).
    if let Some(stream) = &state.stream
        && stream.live()
        && state.accepting == Some(false)
    {
        add(
            "live-paused".to_owned(),
            Severity::Warning,
            "You're live, but cheers are paused: viewers who cheer get no answer.".to_owned(),
            Some((Fix::Accept, "Accept cheers")),
        );
    }

    // Accepting, but cheers wouldn't show on stream (`browser-source.md`
    // §5.4). As of the overlays' last refresh: on Accept and every 30 s.
    if state.accepting == Some(true) {
        for overlay in state.overlays.iter().filter(|o| o.alerts && o.pages == 0) {
            add(
                format!("not-in-obs-{}", overlay.id),
                Severity::Warning,
                format!(
                    "\"{}\" isn't open in OBS, so cheers won't show on stream. Add it as a browser source (Overlays, below).",
                    overlay.name
                ),
                None,
            );
        }
    }
    // `restore-proposal.md` §2, step 8. The backup leaves out the Streamlabs
    // token, so once Streamlabs can be connected in the app, this should
    // also say to connect it again (`phase-e-findings.md` E29).
    if state.restored {
        add(
            "restored".to_owned(),
            Severity::Warning,
            "Restored from a backup. Never run Cheerflow with these recovery words anywhere else again: two wallets on the same words answer the same cheers and spend the same funds."
                .to_owned(),
            Some((Fix::RestoreNoted, "Got it")),
        );
    }
    // Bark resumes a recovery from the words on every sync until the Ark
    // server has answered for every payment it found.
    if let Some(recovering) = &state.recovering {
        let mut text = format!(
            "Still recovering {} from the Ark server: {} back in your balance once it answers.",
            payments(recovering.missing, recovering.missing_sats),
            if recovering.missing == 1 {
                "it comes"
            } else {
                "they come"
            },
        );
        if recovering.abandoned > 0 {
            text.push_str(&format!(
                " It never answered for {}, which may be lost.",
                payments(recovering.abandoned, recovering.abandoned_sats)
            ));
        }
        add(
            "recovering".to_owned(),
            if recovering.abandoned > 0 {
                Severity::Warning
            } else {
                Severity::Info
            },
            text,
            None,
        );
    }
    if let Some(backups) = &state.backups {
        match (&backups.failed, backups.last_ok) {
            (Some(why), _) => add(
                "backups".to_owned(),
                Severity::Warning,
                format!("The last backup failed: {why}"),
                Some((Fix::Settings, "Backups")),
            ),
            (None, Some(at)) if now.as_secs().saturating_sub(at.as_secs()) > BACKUP_AGE => add(
                "backups".to_owned(),
                Severity::Warning,
                format!(
                    "The last backup was {}: cheers and settings since aren't in one.",
                    review::ago(at, now)
                ),
                Some((Fix::Settings, "Backups")),
            ),
            _ => {}
        }
        // No reminder of a second folder: the words alone recover the
        // funds, so it's suggested only in Settings.
    }
    if !state.review.is_empty() {
        let n = state.review.len();
        add(
            "review".to_owned(),
            Severity::Warning,
            if n == 1 {
                "One thing needs your decision.".to_owned()
            } else {
                format!("{n} things need your decision.")
            },
            Some((Fix::Review, "Review")),
        );
    }
    if state.backed_up == Some(false) {
        add(
            "backup".to_owned(),
            Severity::Warning,
            "Save your recovery words: they're the only way to get your money back if this computer breaks or is lost."
                .to_owned(),
            Some((Fix::Settings, "Show the words")),
        );
    }
    match (state.out_of_round, state.thresholds) {
        (Some((_, refreshing)), _) if refreshing > 0 => add(
            "refresh".to_owned(),
            Severity::Info,
            format!(
                "Refreshing {} sats in the next Ark round.",
                group(refreshing)
            ),
            None,
        ),
        (Some((waiting, _)), Some(thresholds)) if waiting > thresholds.on_pause => add(
            "refresh".to_owned(),
            Severity::Warning,
            format!(
                "{} sats you received aren't final until an Ark round refreshes them. Cheerflow refreshes them when you pause, or above {} sats while accepting.",
                group(waiting),
                group(thresholds.while_accepting)
            ),
            None,
        ),
        _ => {}
    }
    if let Some(Name {
        name,
        derived: true,
    }) = &state.name
    {
        add(
            "name".to_owned(),
            Severity::Info,
            format!("Your cheer page says \"Cheer for {name}\", a name made up for you."),
            Some((Fix::Settings, "Set your name")),
        );
    }
    // A start within the gap continued the last stream: offer the other
    // choice.
    if let Some(stream) = &state.stream
        && let Some(ended) = stream.continued_from
    {
        entries.push(Entry {
            key: "stream-continued".to_owned(),
            severity: Severity::Info,
            text: format!(
                "Continuing the stream that ended {}, so \"This stream\" carries on.",
                review::ago(ended, now)
            ),
            fixes: vec![
                (Fix::NewStream, "Start a new stream"),
                (Fix::KeepStream, "Keep it"),
            ],
        });
    }
    entries.sort_by_key(|entry| entry.severity != Severity::Warning);
    entries
}

#[cfg(test)]
mod tests {
    use cheerflow_service::refresh::Thresholds;

    use super::*;
    use crate::state::{Backups, Overlay, Stream, Update};
    use cheerflow_service::restore::Recovering;

    fn overlay(alerts: bool, pages: usize) -> Overlay {
        Overlay {
            id: if alerts { "alert" } else { "recent" }.to_owned(),
            name: "Alert box".to_owned(),
            size: None,
            url: String::new(),
            drag_url: String::new(),
            widget: String::new(),
            alerts,
            pages,
        }
    }

    #[test]
    fn warns_of_an_overlay_missing_from_obs_only_while_accepting() {
        let mut state = State::default();
        state.apply(Update::Overlays(vec![overlay(true, 0), overlay(false, 0)]));
        state.apply(Update::Accepting(false));
        assert!(entries(&state).is_empty(), "paused");
        state.apply(Update::Accepting(true));
        let shown = entries(&state);
        assert_eq!(shown.len(), 1, "only widgets that alert: {shown:?}");
        assert_eq!(shown[0].key, "not-in-obs-alert");
        state.apply(Update::Overlays(vec![overlay(true, 1)]));
        assert!(entries(&state).is_empty(), "open in OBS");
    }

    #[test]
    fn shows_conditions_warnings_first() {
        let mut state = State::default();
        state.apply(Update::Name(Name {
            name: "Amber Otter".to_owned(),
            derived: true,
        }));
        state.apply(Update::BackedUp(false));
        state.apply(Update::Thresholds(Thresholds::default()));
        state.apply(Update::OutOfRound {
            waiting: 21_000,
            refreshing: 0,
        });
        let keys: Vec<String> = entries(&state).into_iter().map(|e| e.key).collect();
        assert_eq!(keys, ["backup", "refresh", "name"]);
        state.apply(Update::OutOfRound {
            waiting: 21_000,
            refreshing: 21_000,
        });
        let refresh = entries(&state)
            .into_iter()
            .find(|e| e.key == "refresh")
            .unwrap();
        assert_eq!(refresh.severity, Severity::Info);
    }

    fn backups(last_ok: Option<u64>, failed: Option<&str>, second: bool) -> Backups {
        Backups {
            last_ok: last_ok.map(Timestamp::from_secs),
            failed: failed.map(str::to_owned),
            local: "/data/backups".to_owned(),
            second: second.then(|| "/media/stick".to_owned()),
        }
    }

    fn keys_at(state: &State, now: u64) -> Vec<String> {
        entries_at(state, Timestamp::from_secs(now))
            .into_iter()
            .map(|e| e.key)
            .collect()
    }

    #[test]
    fn warns_of_a_failed_or_old_backup() {
        const NOW: u64 = 1_764_400_000;
        let mut state = State::default();
        assert!(keys_at(&state, NOW).is_empty(), "not known yet");

        state.apply(Update::Backups(backups(Some(NOW - 600), None, true)));
        assert!(keys_at(&state, NOW).is_empty(), "recent, two folders");
        let old = NOW - 600 + BACKUP_AGE + 1;
        assert_eq!(keys_at(&state, old), ["backups"]);
        let text = &entries_at(&state, Timestamp::from_secs(old))[0].text;
        assert!(text.contains("1 day ago"), "{text}");

        state.apply(Update::BackupFailed("/media/stick isn't there".to_owned()));
        let shown = entries_at(&state, Timestamp::from_secs(NOW));
        assert_eq!(shown[0].severity, Severity::Warning);
        assert!(shown[0].text.contains("isn't there"), "{shown:?}");
        // A good one clears it.
        state.apply(Update::BackupTaken(Timestamp::from_secs(NOW)));
        assert!(keys_at(&state, NOW).is_empty());
    }

    #[test]
    fn says_nothing_of_a_missing_second_folder_or_no_backup_yet() {
        let mut state = State::default();
        state.apply(Update::Backups(backups(None, None, false)));
        assert!(keys_at(&state, 1_764_400_000).is_empty());
    }

    fn stream(session: bool, obs_live: bool, continued_from: Option<u64>) -> Stream {
        Stream {
            started_at: session.then(|| Timestamp::from_secs(1_000)),
            obs_live,
            continued_from: continued_from.map(Timestamp::from_secs),
        }
    }

    #[test]
    fn warns_while_live_and_paused() {
        let mut state = State::default();
        state.apply(Update::Accepting(false));
        state.apply(Update::Stream(stream(false, false, None)));
        assert!(entries(&state).is_empty(), "not live");
        for live in [stream(true, false, None), stream(false, true, None)] {
            state.apply(Update::Stream(live));
            let shown = entries(&state);
            assert_eq!(shown[0].key, "live-paused", "a session, or OBS live");
            assert_eq!(shown[0].fixes, [(Fix::Accept, "Accept cheers")]);
        }
        state.apply(Update::Accepting(true));
        assert!(entries(&state).is_empty(), "accepting");
    }

    #[test]
    fn offers_a_new_stream_when_one_was_continued() {
        const NOW: u64 = 1_764_400_000;
        let mut state = State::default();
        state.apply(Update::Accepting(true));
        state.apply(Update::Stream(stream(true, true, Some(NOW - 720))));
        let shown = entries_at(&state, Timestamp::from_secs(NOW));
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert_eq!(shown[0].key, "stream-continued");
        assert!(
            shown[0].text.contains("ended 12 min ago"),
            "{}",
            shown[0].text
        );
        assert_eq!(
            shown[0].fixes,
            [
                (Fix::NewStream, "Start a new stream"),
                (Fix::KeepStream, "Keep it")
            ]
        );
        state.apply(Update::Stream(stream(true, true, None)));
        assert!(entries(&state).is_empty(), "chosen");
    }

    #[test]
    fn says_what_to_do_after_a_restore() {
        let mut state = State::default();
        state.apply(Update::Restored(true));
        let shown = entries(&state);
        assert_eq!(shown[0].key, "restored");
        assert_eq!(shown[0].fixes, [(Fix::RestoreNoted, "Got it")]);
        state.apply(Update::Restored(false));
        assert!(entries(&state).is_empty());
    }

    #[test]
    fn says_a_recovery_is_still_in_progress() {
        let mut state = State::default();
        state.apply(Update::Recovering(Some(Recovering {
            missing: 2,
            missing_sats: 1_500,
            abandoned: 0,
            abandoned_sats: 0,
        })));
        let shown = entries(&state);
        assert_eq!(shown[0].key, "recovering");
        assert_eq!(shown[0].severity, Severity::Info);
        assert_eq!(
            shown[0].text,
            "Still recovering 2 payments worth 1,500 sats from the Ark server: they come back in your balance once it answers."
        );
        state.apply(Update::Recovering(Some(Recovering {
            missing: 1,
            missing_sats: 0,
            abandoned: 1,
            abandoned_sats: 700,
        })));
        let shown = entries(&state);
        assert_eq!(shown[0].severity, Severity::Warning);
        assert_eq!(
            shown[0].text,
            "Still recovering one payment from the Ark server: it comes back in your balance once it answers. It never answered for one payment worth 700 sats, which may be lost."
        );
        state.apply(Update::Recovering(None));
        assert!(entries(&state).is_empty());
    }
}
