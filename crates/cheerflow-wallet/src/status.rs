//! The status strip: what holds now that the streamer should know, each
//! shown while it holds, with its fix. Events go to Activity
//! (`state::Event`); decisions to dialogs. The model is the pilot's, to be
//! reviewed (`open_threads.md`).

use crate::state::{Name, State, group};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Warning,
    Info,
}

/// Where an entry's fix is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fix {
    Review,
    Settings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Stable, for the list's keys.
    pub key: String,
    pub severity: Severity,
    pub text: String,
    /// The fix's button: where it goes, and its label.
    pub fix: Option<(Fix, &'static str)>,
}

/// The conditions that hold in `state`, warnings first.
pub fn entries(state: &State) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut add = |key: String, severity, text: String, fix| {
        entries.push(Entry {
            key,
            severity,
            text,
            fix,
        })
    };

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
    entries.sort_by_key(|entry| entry.severity != Severity::Warning);
    entries
}

#[cfg(test)]
mod tests {
    use cheerflow_service::refresh::Thresholds;

    use super::*;
    use crate::state::{Overlay, Update};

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
}
