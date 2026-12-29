//! What the window shows, made from what the service reports. Kept apart
//! from the Dioxus code so it's tested natively.

use cheerflow_proto::amount::Rate;
use cheerflow_proto::currency::Currency;
use cheerflow_service::delivery;
use cheerflow_service::ledger::{SessionBy, Settled};
use cheerflow_service::overlay::server::Event as OverlayEvent;
use cheerflow_service::pipeline::{Dropped, Outcome};
use cheerflow_service::refresh::Thresholds;
use cheerflow_service::restore::Recovering;
use cheerflow_service::review::{Candidate, Item};
use cheerflow_service::run::{Report, StreamChange};
use cheerflow_service::user_value::BalanceUnit;
use nostr::types::Timestamp;
use serde_json::Value;

use crate::settings::Form;

/// How many events Activity keeps.
pub const ACTIVITY: usize = 50;
/// How many recent cheers it shows.
pub const RECENT: u32 = 10;

/// A cheer, as the recent cheers list shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cheer {
    pub id: String,
    pub name: String,
    pub message: String,
    /// E.g. `2,100 sats (about 1.50 USD)`.
    pub amount: String,
}

impl Cheer {
    /// From a cheer in the overlay's feed (`browser-source.md` §5).
    pub fn from_feed(cheer: &Value) -> Option<Cheer> {
        let id = cheer["id"].as_str()?.to_owned();
        let sats = cheer["sats"].as_u64()?;
        let name = cheer["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("Anonymous")
            .to_owned();
        let message = cheer["message"].as_str().unwrap_or_default().to_owned();
        let mut amount = format!("{} sats", group(sats));
        if let (Some(value), Some(currency)) = (
            cheer["local"]["value"].as_str(),
            cheer["local"]["currency"].as_str(),
        ) {
            amount.push_str(&format!(" (about {value} {currency})"));
        }
        Some(Cheer {
            id,
            name,
            message,
            amount,
        })
    }
}

/// `n` with thousands separators: `1,234,567`.
pub fn group(n: u64) -> String {
    let digits = n.to_string();
    let mut grouped = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// The wallet's balance, in sats: Bark's fields, which never overlap, so
/// each sat is in exactly one of them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Balance {
    /// What can be spent now.
    pub spendable: u64,
    /// Inputs to a round that hasn't completed: a refresh under way.
    pub refreshing: u64,
    /// Lightning payments received but not yet claimed.
    pub incoming: u64,
    /// Expired, or too deep to send, until refreshed.
    pub needs_refresh: u64,
    /// Boards waiting for confirmations.
    pub boarding: u64,
    /// Outgoing payments and offboards not yet complete.
    pub sending: u64,
    /// Exits committed on-chain, not yet claimed.
    pub exiting: u64,
    /// The streamer's currency, if any, and its rate (per BTC) when one
    /// could be had. A balance of 0 needs no rate.
    pub local: Option<(Currency, Option<Rate>)>,
}

impl Balance {
    /// Everything the wallet holds: the headline, so moving funds doesn't
    /// change it (`phase-e-findings.md` E17).
    pub fn total(&self) -> u64 {
        self.spendable
            + self.refreshing
            + self.incoming
            + self.needs_refresh
            + self.boarding
            + self.sending
            + self.exiting
    }

    /// The headline: everything, in `first` if it can be shown in it, else
    /// in sats. "about" unless it's 0.
    pub fn headline(&self, first: BalanceUnit) -> String {
        match self.in_local(first) {
            true => self.about(self.total()).unwrap_or_default(),
            false => format!("{} sats", group(self.total())),
        }
    }

    /// The headline in the other unit, when it can be shown in both.
    pub fn other(&self, first: BalanceUnit) -> Option<String> {
        match first {
            BalanceUnit::Local => self
                .in_local(first)
                .then(|| format!("{} sats", group(self.total()))),
            BalanceUnit::Sats => self.about(self.total()),
        }
    }

    /// The button that switches the headline's unit, and the unit it
    /// switches to; none unless it can be shown in both.
    pub fn switch(&self, first: BalanceUnit) -> Option<(String, BalanceUnit)> {
        let (currency, _) = self.local?;
        self.fiat(self.total())?;
        Some(match first {
            BalanceUnit::Local => ("Show in sats".to_owned(), BalanceUnit::Sats),
            BalanceUnit::Sats => (format!("Show in {}", currency.code()), BalanceUnit::Local),
        })
    }

    /// The breakdown under the headline, in the headline's unit, or nothing
    /// when it's all spendable. Spendable comes first, even at 0; the rest
    /// only when not 0. Each part is rounded on its own, so in a currency
    /// they may not add up to the headline exactly.
    pub fn parts(&self, first: BalanceUnit) -> Vec<String> {
        if self.total() == self.spendable {
            return Vec::new();
        }
        let local = self.in_local(first);
        // Parts never exceed the total, which converts.
        let figure = |sats: u64| match local {
            true => self.fiat(sats).unwrap_or_default(),
            false => group(sats),
        };
        let mut parts = vec![format!("{} immediately spendable", figure(self.spendable))];
        for (sats, what) in [
            (self.refreshing, "refreshing"),
            (self.incoming, "arriving by Lightning"),
            (self.needs_refresh, "to be refreshed before it can be sent"),
            (self.boarding, "confirming on-chain"),
            (self.sending, "being sent"),
            (self.exiting, "being withdrawn on-chain"),
        ] {
            if sats > 0 {
                parts.push(format!("{} {what}", figure(sats)));
            }
        }
        parts
    }

    /// Whether the headline is in the streamer's currency: it comes
    /// `first`, and the total can be shown in it.
    fn in_local(&self, first: BalanceUnit) -> bool {
        first == BalanceUnit::Local && self.fiat(self.total()).is_some()
    }

    /// `sats` in the streamer's currency, prefixed "about" unless 0.
    fn about(&self, sats: u64) -> Option<String> {
        let fiat = self.fiat(sats)?;
        Some(if sats == 0 {
            fiat
        } else {
            format!("about {fiat}")
        })
    }

    /// `sats` in the streamer's currency: `15.20 USD`, with thousands
    /// separators. 0 needs no rate; anything else does.
    fn fiat(&self, sats: u64) -> Option<String> {
        let (currency, rate) = self.local?;
        let minor = match sats {
            0 => 0,
            _ => delivery::convert(sats, rate?, currency)?,
        };
        let value = delivery::format_minor(minor, currency);
        let (integer, fraction) = value
            .split_once('.')
            .map_or((value.as_str(), None), |(i, f)| (i, Some(f)));
        let integer = group(integer.parse().unwrap_or_default());
        Some(match fraction {
            Some(fraction) => format!("{integer}.{fraction} {}", currency.code()),
            None => format!("{integer} {}", currency.code()),
        })
    }
}

/// Something that happened, for Activity. Repeats are grouped into one,
/// moved to the top, with a count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub id: u64,
    pub kind: EventKind,
    /// How many times it happened.
    pub count: u32,
    pub first_at: Timestamp,
    pub last_at: Timestamp,
    /// Not yet seen in Activity.
    pub unread: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventKind {
    /// Something to say, as is.
    Notice(String),
    /// A cheer request arrived while paused and was dropped: its payer gets
    /// no reply, so only the streamer can notice (`cheerflow-wallet.md` §4).
    DroppedWhilePaused,
}

impl Event {
    pub fn text(&self) -> String {
        match &self.kind {
            EventKind::Notice(text) if self.count == 1 => text.clone(),
            EventKind::Notice(text) => format!("{text} ({} times)", self.count),
            EventKind::DroppedWhilePaused if self.count == 1 => {
                "A viewer tried to cheer while cheers were paused, and got no answer. Press Accept cheers to take them."
                    .to_owned()
            }
            EventKind::DroppedWhilePaused => format!(
                "{} cheer requests arrived while cheers were paused, and got no answer. Press Accept cheers to take them.",
                self.count
            ),
        }
    }
}

/// The name the cheer page shows ("Cheer for <name>").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name {
    pub name: String,
    /// Made up from the identity key, not set by the streamer.
    pub derived: bool,
}

/// An overlay instance, with its links for OBS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overlay {
    pub id: String,
    pub name: String,
    /// The widget's suggested size.
    pub size: Option<(u32, u32)>,
    /// The OBS URL, to copy.
    pub url: String,
    /// The OBS URL with OBS's `layer-*` parameters, to drag onto OBS.
    pub drag_url: String,
    /// The widget type's name, e.g. "Alert box".
    pub widget: String,
    /// The widget shows alerts.
    pub alerts: bool,
    /// OBS pages showing it now.
    pub pages: usize,
}

/// A widget type an overlay can be made from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Widget {
    pub id: String,
    pub name: String,
}

/// How saving the settings went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Saving {
    InProgress,
    /// Published and in use; these relays didn't take the new version.
    Saved {
        unreached: Vec<String>,
    },
    /// Nothing changed, for this reason.
    Failed(String),
}

/// The backups, as the window shows them (`restore-proposal.md` §1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Backups {
    /// When the last good backup was taken.
    pub last_ok: Option<Timestamp>,
    /// Why the last attempt failed, if it did.
    pub failed: Option<String>,
    /// The data directory's folder.
    pub local: String,
    /// The streamer's second folder, if set.
    pub second: Option<String>,
}

impl Backups {
    /// When the last backup was, for the main screen.
    pub fn last(&self, now: Timestamp) -> String {
        match self.last_ok {
            Some(at) => format!("Last backup {}", crate::review::ago(at, now)),
            None => "No backup yet: one is taken 5 minutes after a change.".to_owned(),
        }
    }
}

/// The stream, as the service last reported it
/// (`stream-sessions-proposal.md`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stream {
    /// When the open session started; `None` between streams.
    pub started_at: Option<Timestamp>,
    /// Whether OBS says it's streaming.
    pub obs_live: bool,
    /// The open session was continued, having ended at this time.
    pub continued_from: Option<Timestamp>,
}

/// Settings › Streams (`stream-sessions-proposal.md` §6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamSettings {
    /// OBS's streaming starts and ends stream sessions.
    pub follow_obs: bool,
    /// A stream starting accepts cheers.
    pub accept_on_start: bool,
}

impl Stream {
    /// What the main screen says about the stream, at `now`.
    pub fn describe(&self, now: Timestamp) -> Option<String> {
        match self.started_at {
            Some(at) => Some(format!("Stream started {}", crate::review::ago(at, now))),
            None if self.obs_live => Some(
                "OBS is streaming, but streams don't follow it (Settings › Streams).".to_owned(),
            ),
            None => None,
        }
    }

    /// Live: a session is open, or OBS says it's streaming.
    pub fn live(&self) -> bool {
        self.started_at.is_some() || self.obs_live
    }
}

/// Where a restore is (`restore-proposal.md` §2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Restore {
    /// Checking the backup, and recovering the funds from the words.
    InProgress,
    /// Nothing was changed, for this reason.
    Failed(String),
    /// Recovered, but Bark couldn't decide on some funds: their sats and
    /// count, and how many it found beyond its gap limit. Waiting for the
    /// streamer to go ahead or try again.
    Incomplete {
        failed_sats: u64,
        failed: usize,
        foreign: usize,
    },
    /// In place. `replaced`: where the wallet it replaced was moved;
    /// Cheerflow must then be started again.
    Done { replaced: Option<String> },
}

/// A payment out, as the Send screen shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendQuote {
    /// "Lightning", "Ark" or "on-chain".
    pub kind: String,
    pub destination: String,
    /// What the recipient gets, the fee, and both: in sats.
    pub amount: u64,
    pub fee: u64,
    pub total: u64,
    /// The payment request's label or message, if any.
    pub note: Option<String>,
}

/// Where a payment out is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sending {
    /// Working out the fee.
    Quoting,
    /// Worked out, for the streamer to confirm.
    Quoted(SendQuote),
    /// Confirmed and being sent.
    InProgress(SendQuote),
    /// Sent. `reference`: the transaction id, payment hash or Ark movement.
    Sent { quote: SendQuote, reference: String },
    /// Not worked out or not sent, for this reason.
    Failed(String),
}

/// Where the service is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Starting,
    /// The wallet can't be created yet, for this reason; trying again.
    Unreachable(String),
    Running,
    /// Stopped, with why if it failed.
    Stopped(Option<String>),
}

/// What the window shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub phase: Phase,
    /// What the service last published: accepting, or paused. `None`
    /// until its first status.
    pub accepting: Option<bool>,
    /// The cheer link, once the endpoint is published.
    pub link: Option<String>,
    pub balance: Option<Balance>,
    /// The Send screen's payment, if one is under way or just done.
    pub sending: Option<Sending>,
    /// Which unit the balance shows first.
    pub balance_first: BalanceUnit,
    /// Newest first.
    pub cheers: Vec<Cheer>,
    /// What happened that the streamer should know, newest first.
    pub activity: Vec<Event>,
    /// The id the next new event gets.
    pub next_event: u64,
    pub name: Option<Name>,
    /// Whether the streamer said they saved their recovery words; `None`
    /// until known.
    pub backed_up: Option<bool>,
    /// The recovery words, while shown.
    pub words: Option<Vec<String>>,
    pub overlays: Vec<Overlay>,
    /// The settings in use, as the form shows them.
    pub settings: Option<Form>,
    /// The last attempt to save the settings.
    pub saving: Option<Saving>,
    /// The relays in use.
    pub relays: Vec<String>,
    /// The last attempt to change the relays.
    pub relays_saving: Option<Saving>,
    /// The widget types installed.
    pub widgets: Vec<Widget>,
    /// What the last overlay action did: (the overlay's id, what to say).
    pub overlay_note: Option<(String, String)>,
    /// The review queue (`cheerflow-wallet.md` §3.17), oldest first.
    pub review: Vec<Item>,
    /// Requests an unmatched payment could be attached to, once asked for.
    pub candidates: Option<Vec<Candidate>>,
    /// What the last review action did.
    pub review_note: Option<String>,
    /// Sats received out of round: (waiting for a refresh, refreshing).
    pub out_of_round: Option<(u64, u64)>,
    /// When they're refreshed (`cheerflow-wallet.md` §3.12).
    pub thresholds: Option<Thresholds>,
    /// The last attempt to change the thresholds.
    pub refresh_saving: Option<Saving>,
    /// What the last Skip alert did, or why it skipped nothing.
    pub skip_status: Option<Result<String, String>>,
    /// The words hidden in cheers on stream (the word filter).
    pub blocked_words: Option<Vec<String>>,
    /// The last attempt to change them.
    pub blocked_saving: Option<Saving>,
    /// Quit was asked for while something's pending: why to wait.
    pub quitting: Option<Vec<String>>,
    /// Quitting once nothing's pending.
    pub quit_when_done: bool,
    pub backups: Option<Backups>,
    /// What the last change to the backup folder did.
    pub backup_note: Option<String>,
    /// The last restore asked for.
    pub restore: Option<Restore>,
    /// Restored from a backup, and the streamer hasn't yet read what to do
    /// next.
    pub restored: bool,
    /// A recovery from the words still in progress, after a restore.
    pub recovering: Option<Recovering>,
    /// `None` until the service reports it.
    pub stream: Option<Stream>,
    pub stream_settings: Option<StreamSettings>,
}

/// A change to what the window shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Update {
    Started {
        link: String,
    },
    Accepting(bool),
    Balance(Balance),
    Cheers(Vec<Cheer>),
    /// Something happened: an event for Activity.
    Notice(String),
    /// A cheer request was dropped because cheers were paused.
    DroppedWhilePaused,
    Name(Name),
    BackedUp(bool),
    /// Show the recovery words, or hide them (`None`).
    Words(Option<Vec<String>>),
    Overlays(Vec<Overlay>),
    Widgets(Vec<Widget>),
    /// What an overlay action did, for that overlay.
    OverlayNote {
        id: String,
        note: String,
    },
    /// Open this in the system browser.
    Open(String),
    Review(Vec<Item>),
    OutOfRound {
        waiting: u64,
        refreshing: u64,
    },
    Thresholds(Thresholds),
    BalanceFirst(BalanceUnit),
    RefreshSaving(Saving),
    BlockedWords(Vec<String>),
    BlockedSaving(Saving),
    /// What Skip alert did, or why it skipped nothing.
    Skipped(Result<String, String>),
    Candidates(Vec<Candidate>),
    ReviewNote(String),
    Settings(Form),
    Saving(Saving),
    Relays(Vec<String>),
    RelaysSaving(Saving),
    /// The service stopped to start again on other relays.
    Restarting,
    /// Opening the wallet, new or restored.
    Opening,
    /// The Ark server couldn't be reached to create the wallet, for this
    /// reason; trying again.
    Unreachable(String),
    Backups(Backups),
    /// A backup was taken at this time.
    BackupTaken(Timestamp),
    /// A backup failed, for this reason.
    BackupFailed(String),
    /// The second backup folder changed.
    BackupFolder(Option<String>),
    /// What a change to the backup folder did.
    BackupNote(String),
    Restore(Restore),
    /// A payment out, or `None` once it's put away.
    Send(Option<Sending>),
    /// Whether to say what to do after a restore.
    Restored(bool),
    Recovering(Option<Recovering>),
    Stream(Stream),
    StreamSettings(StreamSettings),
    Stopped(Option<String>),
}

impl State {
    pub fn apply(&mut self, update: Update) {
        self.apply_at(update, Timestamp::now());
    }

    /// [`State::apply`], with events dated `now`.
    pub fn apply_at(&mut self, update: Update, now: Timestamp) {
        match update {
            Update::Started { link } => {
                self.phase = Phase::Running;
                self.link = Some(link);
                if self.relays_saving == Some(Saving::InProgress) {
                    self.relays_saving = Some(Saving::Saved {
                        unreached: Vec::new(),
                    });
                }
            }
            Update::Accepting(accepting) => self.accepting = Some(accepting),
            Update::Balance(balance) => self.balance = Some(balance),
            Update::Cheers(cheers) => self.cheers = cheers,
            Update::Notice(notice) => self.happened(EventKind::Notice(notice), now),
            Update::DroppedWhilePaused => self.happened(EventKind::DroppedWhilePaused, now),
            Update::Name(name) => self.name = Some(name),
            Update::BackedUp(backed_up) => {
                self.backed_up = Some(backed_up);
                if backed_up {
                    self.words = None;
                }
            }
            Update::Words(words) => self.words = words,
            Update::Overlays(overlays) => self.overlays = overlays,
            Update::Widgets(widgets) => self.widgets = widgets,
            Update::OverlayNote { id, note } => self.overlay_note = Some((id, note)),
            // The window acts on it; nothing to keep.
            Update::Open(_) => {}
            Update::Review(items) => self.review = items,
            Update::OutOfRound {
                waiting,
                refreshing,
            } => self.out_of_round = Some((waiting, refreshing)),
            Update::Thresholds(thresholds) => self.thresholds = Some(thresholds),
            Update::BalanceFirst(unit) => self.balance_first = unit,
            Update::RefreshSaving(saving) => self.refresh_saving = Some(saving),
            Update::BlockedWords(words) => self.blocked_words = Some(words),
            Update::BlockedSaving(saving) => self.blocked_saving = Some(saving),
            Update::Skipped(said) => self.skip_status = Some(said),
            Update::Candidates(candidates) => self.candidates = Some(candidates),
            Update::ReviewNote(note) => self.review_note = Some(note),
            Update::Settings(form) => self.settings = Some(form),
            Update::Saving(saving) => self.saving = Some(saving),
            Update::Relays(relays) => self.relays = relays,
            Update::RelaysSaving(saving) => self.relays_saving = Some(saving),
            Update::Restarting => {
                self.phase = Phase::Starting;
                self.accepting = None;
            }
            Update::Opening => {
                self.phase = Phase::Starting;
                self.accepting = None;
            }
            Update::Unreachable(why) => self.phase = Phase::Unreachable(why),
            Update::Backups(backups) => self.backups = Some(backups),
            Update::BackupTaken(at) => {
                if let Some(backups) = &mut self.backups {
                    backups.last_ok = Some(at);
                    backups.failed = None;
                }
            }
            Update::BackupFailed(why) => {
                if let Some(backups) = &mut self.backups {
                    backups.failed = Some(why);
                }
            }
            Update::BackupFolder(second) => {
                if let Some(backups) = &mut self.backups {
                    backups.second = second;
                }
            }
            Update::BackupNote(note) => self.backup_note = Some(note),
            Update::Restore(restore) => self.restore = Some(restore),
            Update::Send(sending) => self.sending = sending,
            Update::Restored(restored) => self.restored = restored,
            Update::Recovering(recovering) => self.recovering = recovering,
            Update::Stream(stream) => self.stream = Some(stream),
            Update::StreamSettings(settings) => self.stream_settings = Some(settings),
            Update::Stopped(error) => {
                self.phase = Phase::Stopped(error);
                self.accepting = None;
            }
        }
    }
}

impl State {
    /// What to tell the streamer before they first press Accept
    /// (`cheerflow-wallet.md` §3.1.1): warnings only, they may go ahead.
    pub fn accept_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.backed_up == Some(false) {
            warnings.push(
                "You haven't saved your recovery words. Without them, the money cheered to you is lost if this computer breaks or is lost."
                    .to_owned(),
            );
        }
        if let Some(Name {
            name,
            derived: true,
        }) = &self.name
        {
            warnings.push(format!(
                "Your cheer page says \"Cheer for {name}\", a name made up for you. Set your own in Settings."
            ));
        }
        warnings
    }
}

impl State {
    /// Adds an event, or counts a repeat of one: a failure repeating at
    /// every retry, or request after request dropped, shows once.
    fn happened(&mut self, kind: EventKind, now: Timestamp) {
        let event = match self.activity.iter().position(|event| event.kind == kind) {
            Some(index) => {
                let mut event = self.activity.remove(index);
                event.count += 1;
                event.last_at = now;
                event.unread = true;
                event
            }
            None => {
                self.next_event += 1;
                Event {
                    id: self.next_event,
                    kind,
                    count: 1,
                    first_at: now,
                    last_at: now,
                    unread: true,
                }
            }
        };
        self.activity.insert(0, event);
        self.activity.truncate(ACTIVITY);
    }

    /// Events not yet seen in Activity.
    pub fn unread(&self) -> usize {
        self.activity.iter().filter(|event| event.unread).count()
    }

    /// Activity was looked at.
    pub fn mark_read(&mut self) {
        for event in &mut self.activity {
            event.unread = false;
        }
    }

    pub fn dismiss(&mut self, id: u64) {
        self.activity.retain(|event| event.id != id);
    }
}

/// What a report changes in the window. Reports of credits and new cheers
/// change nothing here: they call for a fresh balance and cheers list
/// ([`refreshes`]).
pub fn from_report(report: &Report) -> Vec<Update> {
    match report {
        Report::Status {
            accepting,
            published,
        } => {
            let mut updates = vec![Update::Accepting(*accepting)];
            if published.accepted.is_empty() {
                updates.push(Update::Notice(format!(
                    "No relay took the {} status, so viewers may not see it.",
                    if *accepting { "accepting" } else { "paused" }
                )));
            }
            updates
        }
        Report::Handled(Outcome::Dropped(Dropped::Paused)) => vec![Update::DroppedWhilePaused],
        Report::Delivered(delivered) if delivered.reconnect => vec![Update::Notice(
            "Streamlabs refused its token: reconnect it.".to_owned(),
        )],
        Report::Review(new) if !new.is_empty() => vec![Update::Notice(format!(
            "{} new to review: open Review to decide what happens to {}.",
            if new.len() == 1 {
                "Something".to_owned()
            } else {
                format!("{} things", new.len())
            },
            if new.len() == 1 { "it" } else { "them" }
        ))],
        Report::OutOfRound {
            waiting,
            refreshing,
        } => vec![Update::OutOfRound {
            waiting: *waiting,
            refreshing: *refreshing,
        }],
        Report::EndpointRefused(rejected) => vec![Update::Notice(format!(
            "{} didn't take the cheer link: {}",
            rejected.relay, rejected.reason
        ))],
        Report::Endpoint { rejected } if !rejected.is_empty() => {
            let relays: Vec<&str> = rejected.iter().map(|r| r.relay.as_str()).collect();
            vec![Update::Notice(format!(
                "Renewed the cheer link, but {} didn't take it.",
                relays.join(", ")
            ))]
        }
        Report::AcknowledgementShort(settled) => vec![Update::Notice(receipt_notice(settled))],
        Report::BackedUp(taken) => vec![Update::BackupTaken(Timestamp::from_secs(taken.at))],
        Report::Recovery(progress) => {
            let mut updates = vec![Update::Recovering(progress.pending)];
            if let Some(last) = progress.finished {
                updates.push(Update::Notice(recovery_finished(&last)));
            }
            updates
        }
        Report::Stream(stream) => {
            let mut updates = vec![Update::Stream(Stream {
                started_at: stream
                    .session
                    .map(|session| Timestamp::from_secs(session.started_at)),
                obs_live: stream.obs_live,
                continued_from: stream.continued_from.map(Timestamp::from_secs),
            })];
            if let Some(happened) = stream.happened {
                updates.push(Update::Notice(stream_notice(happened)));
            }
            updates
        }
        Report::Failed {
            task: "backup",
            error,
        } => vec![
            Update::BackupFailed(error.clone()),
            Update::Notice(format!("The backup failed (will retry): {error}")),
        ],
        Report::Failed { task, error } => {
            vec![Update::Notice(format!(
                "{task} failed (will retry): {error}"
            ))]
        }
        _ => Vec::new(),
    }
}

/// What Activity says when too few relays took a cheer's receipt: which
/// did, and why the others didn't.
fn receipt_notice(settled: &Settled) -> String {
    let mut notice = match settled.accepted.as_slice() {
        [] => "No relay took a cheer's receipt, so the viewer won't find it.".to_owned(),
        [relay] => format!("Only {relay} took a cheer's receipt, so the viewer may not find it."),
        relays => format!("Only {} took a cheer's receipt.", relays.join(", ")),
    };
    for (relay, reason) in &settled.refused {
        notice.push_str(&format!(" {relay} refused it: {reason}."));
    }
    if !settled.unanswered.is_empty() {
        notice.push_str(&format!(
            " {} never answered.",
            settled.unanswered.join(", ")
        ));
    }
    notice
}

/// What a recovery from the words finishing says in Activity: what it last
/// gave up on is missing.
fn recovery_finished(last: &Recovering) -> String {
    if last.abandoned == 0 {
        "The recovery from your words is done: everything the Ark server could find is back."
            .to_owned()
    } else {
        format!(
            "The recovery from your words is done, but the Ark server never answered for {}, which may be lost.",
            funds(last.abandoned_sats)
        )
    }
}

/// "1,200 sats", or "some funds" if Bark doesn't know the amount. Not a
/// count: Bark counts VTXOs, and one payment can be several (a payer's
/// wallet sets dust apart).
pub fn funds(sats: u64) -> String {
    if sats > 0 {
        format!("{} sats", group(sats))
    } else {
        "some funds".to_owned()
    }
}

/// What a change to the stream says in Activity.
fn stream_notice(happened: StreamChange) -> String {
    let accepting = |accepted: bool| if accepted { " Accepting cheers." } else { "" };
    match happened {
        StreamChange::Started {
            by: SessionBy::Obs,
            accepted,
        } => format!(
            "OBS started streaming: a new stream.{}",
            accepting(accepted)
        ),
        StreamChange::Started { accepted, .. } => {
            format!("Stream started.{}", accepting(accepted))
        }
        StreamChange::Continued { accepted, .. } => format!(
            "Stream continued: it had ended less than 15 minutes ago.{}",
            accepting(accepted)
        ),
        StreamChange::Ended { by: SessionBy::Obs } => {
            "OBS stopped streaming: the stream ended.".to_owned()
        }
        StreamChange::Ended {
            by: SessionBy::Startup,
        } => "The stream open when Cheerflow last stopped was ended then.".to_owned(),
        StreamChange::Ended { .. } => "Stream ended.".to_owned(),
        StreamChange::Split => "Started a new stream.".to_owned(),
    }
}

/// What to fetch again after a report: (the balance, the recent cheers).
pub fn refreshes(report: &Report) -> (bool, bool) {
    match report {
        Report::Credited(_) => (true, false),
        Report::Fed(fed) => (false, !fed.versions.is_empty()),
        _ => (false, false),
    }
}

/// What an overlay event tells the streamer.
pub fn from_overlay(event: &OverlayEvent) -> Option<String> {
    match event {
        // The loop hears of it, and the stream's report says what happened
        // (and the status strip, if live while paused).
        OverlayEvent::Streaming { .. } => None,
        OverlayEvent::Failed(error) => Some(format!("The overlay: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use cheerflow_service::relay::Published;
    use serde_json::json;

    use super::*;

    #[test]
    fn a_relay_refusing_the_link_late_is_a_notice() {
        let rejected = cheerflow_service::host::Rejected {
            relay: nostr::types::RelayUrl::parse("wss://relay.example").unwrap(),
            reason: "timeout".to_owned(),
            listed: true,
        };
        assert_eq!(
            from_report(&Report::EndpointRefused(rejected)),
            vec![Update::Notice(
                "wss://relay.example didn't take the cheer link: timeout".to_owned()
            )]
        );
    }

    #[test]
    fn a_receipt_too_few_relays_took_is_a_notice() {
        let settled = Settled {
            outbox_id: 7,
            request_id: "ab".to_owned(),
            accepted: vec!["wss://a.example".to_owned()],
            refused: vec![(
                "wss://b.example".to_owned(),
                "blocked: not trusted".to_owned(),
            )],
            unanswered: vec!["wss://c.example".to_owned()],
        };
        assert_eq!(
            from_report(&Report::AcknowledgementShort(settled)),
            vec![Update::Notice(
                "Only wss://a.example took a cheer's receipt, so the viewer may not find it. \
                 wss://b.example refused it: blocked: not trusted. wss://c.example never answered."
                    .to_owned()
            )]
        );
    }

    #[test]
    fn follows_the_backups() {
        let mut state = State::default();
        // Before the ledger says, reports change nothing.
        state.apply(Update::BackupTaken(Timestamp::from_secs(100)));
        assert_eq!(state.backups, None);
        state.apply(Update::Backups(Backups {
            failed: Some("full".to_owned()),
            local: "/data/backups".to_owned(),
            ..Backups::default()
        }));
        let backups = state.backups.clone().unwrap();
        assert_eq!(
            backups.last(Timestamp::from_secs(100)),
            "No backup yet: one is taken 5 minutes after a change."
        );
        let taken = cheerflow_service::backups::Taken {
            at: 100,
            why: cheerflow_service::ledger::BackupWhy::Changed,
            files: Vec::new(),
            pruned: Vec::new(),
        };
        for update in from_report(&Report::BackedUp(taken)) {
            state.apply(update);
        }
        let backups = state.backups.clone().unwrap();
        assert_eq!(backups.failed, None, "a good one clears the failure");
        assert_eq!(
            backups.last(Timestamp::from_secs(700)),
            "Last backup 10 min ago"
        );

        let failed = from_report(&Report::Failed {
            task: "backup",
            error: "/media/stick isn't there".to_owned(),
        });
        assert_eq!(failed.len(), 2, "the status, and Activity: {failed:?}");
        for update in failed {
            state.apply(update);
        }
        assert_eq!(
            state.backups.as_ref().unwrap().failed.as_deref(),
            Some("/media/stick isn't there")
        );
        assert_eq!(state.unread(), 1);

        state.apply(Update::BackupFolder(Some("/media/stick".to_owned())));
        assert_eq!(
            state.backups.as_ref().unwrap().second.as_deref(),
            Some("/media/stick")
        );
    }

    #[test]
    fn groups_thousands() {
        assert_eq!(group(0), "0");
        assert_eq!(group(999), "999");
        assert_eq!(group(1_000), "1,000");
        assert_eq!(group(1_234_567), "1,234,567");
    }

    #[test]
    fn a_refresh_keeps_the_balance() {
        let before = Balance {
            spendable: 21_000,
            ..Balance::default()
        };
        assert_eq!(before.total(), 21_000);
        assert!(before.parts(BalanceUnit::Sats).is_empty());

        // The round has the whole balance: the headline doesn't move.
        let during = Balance {
            spendable: 0,
            refreshing: 21_000,
            ..Balance::default()
        };
        assert_eq!(during.total(), 21_000);
        assert_eq!(
            during.parts(BalanceUnit::Sats),
            ["0 immediately spendable", "21,000 refreshing"]
        );
    }

    #[test]
    fn breaks_down_every_part() {
        let balance = Balance {
            spendable: 1_000,
            refreshing: 2_000,
            incoming: 3_000,
            needs_refresh: 4_000,
            boarding: 5_000,
            sending: 6_000,
            exiting: 7_000,
            local: None,
        };
        assert_eq!(balance.total(), 28_000);
        assert_eq!(
            balance.parts(BalanceUnit::Local),
            [
                "1,000 immediately spendable",
                "2,000 refreshing",
                "3,000 arriving by Lightning",
                "4,000 to be refreshed before it can be sent",
                "5,000 confirming on-chain",
                "6,000 being sent",
                "7,000 being withdrawn on-chain",
            ]
        );
        // Parts at 0 are left out.
        let lightning = Balance {
            spendable: 500,
            incoming: 2_100,
            ..Balance::default()
        };
        assert_eq!(
            lightning.parts(BalanceUnit::Sats),
            ["500 immediately spendable", "2,100 arriving by Lightning"]
        );
    }

    fn usd(rate: Option<&str>) -> Option<(Currency, Option<Rate>)> {
        let rate = rate.map(|rate| Rate::parse(rate).unwrap());
        Some((Currency::from_code("USD").unwrap(), rate))
    }

    #[test]
    fn shows_the_balance_in_the_streamers_currency() {
        let balance = Balance {
            spendable: 10_000_000,
            refreshing: 11_000_000,
            local: usd(Some("72345.67")),
            ..Balance::default()
        };
        assert_eq!(balance.headline(BalanceUnit::Local), "about 15,192.59 USD");
        assert_eq!(
            balance.other(BalanceUnit::Local).as_deref(),
            Some("21,000,000 sats")
        );
        assert_eq!(
            balance.parts(BalanceUnit::Local),
            [
                "7,234.57 USD immediately spendable",
                "7,958.02 USD refreshing"
            ]
        );
        assert_eq!(
            balance.switch(BalanceUnit::Local),
            Some(("Show in sats".to_owned(), BalanceUnit::Sats))
        );

        // Switched: sats first, the currency under it.
        assert_eq!(balance.headline(BalanceUnit::Sats), "21,000,000 sats");
        assert_eq!(
            balance.other(BalanceUnit::Sats).as_deref(),
            Some("about 15,192.59 USD")
        );
        assert_eq!(
            balance.parts(BalanceUnit::Sats),
            ["10,000,000 immediately spendable", "11,000,000 refreshing"]
        );
        assert_eq!(
            balance.switch(BalanceUnit::Sats),
            Some(("Show in USD".to_owned(), BalanceUnit::Local))
        );
    }

    #[test]
    fn without_a_rate_the_balance_is_in_sats() {
        for local in [None, usd(None)] {
            let balance = Balance {
                spendable: 21_000,
                local,
                ..Balance::default()
            };
            assert_eq!(balance.headline(BalanceUnit::Local), "21,000 sats");
            assert_eq!(balance.other(BalanceUnit::Local), None);
            assert_eq!(balance.other(BalanceUnit::Sats), None);
            assert_eq!(balance.switch(BalanceUnit::Local), None);
        }
        // A currency without minor units.
        let yen = Balance {
            spendable: 100_000,
            local: Some((
                Currency::from_code("JPY").unwrap(),
                Some(Rate::parse("15000000").unwrap()),
            )),
            ..Balance::default()
        };
        assert_eq!(yen.headline(BalanceUnit::Local), "about 15,000 JPY");
        assert_eq!(yen.headline(BalanceUnit::Sats), "100,000 sats");
    }

    #[test]
    fn zero_is_shown_in_the_currency_without_a_rate() {
        let empty = Balance {
            local: usd(None),
            ..Balance::default()
        };
        assert_eq!(empty.headline(BalanceUnit::Local), "0.00 USD");
        assert_eq!(empty.other(BalanceUnit::Local).as_deref(), Some("0 sats"));
        assert_eq!(empty.headline(BalanceUnit::Sats), "0 sats");
        assert_eq!(empty.other(BalanceUnit::Sats).as_deref(), Some("0.00 USD"));
        assert_eq!(
            empty.switch(BalanceUnit::Local),
            Some(("Show in sats".to_owned(), BalanceUnit::Sats))
        );
        // Bitcoin only: sats.
        let bitcoin = Balance::default();
        assert_eq!(bitcoin.headline(BalanceUnit::Local), "0 sats");
        assert_eq!(bitcoin.switch(BalanceUnit::Local), None);
    }

    #[test]
    fn reads_feed_cheers() {
        let cheer = json!({
            "id": "c_4", "name": " ", "message": "gm", "sats": 2100,
            "local": {"value": "1.50", "currency": "USD"},
        });
        assert_eq!(
            Cheer::from_feed(&cheer),
            Some(Cheer {
                id: "c_4".to_owned(),
                name: "Anonymous".to_owned(),
                message: "gm".to_owned(),
                amount: "2,100 sats (about 1.50 USD)".to_owned(),
            })
        );
        let plain =
            json!({"id": "c_5", "name": "moonbeam", "message": "", "sats": 500, "local": null});
        assert_eq!(Cheer::from_feed(&plain).unwrap().amount, "500 sats");
        assert_eq!(Cheer::from_feed(&json!({"name": "x"})), None);
    }

    #[test]
    fn follows_the_status() {
        let mut state = State::default();
        state.apply(Update::Started {
            link: "http://localhost:8080/?e=naddr1".to_owned(),
        });
        assert_eq!(state.phase, Phase::Running);
        let published = Published {
            accepted: vec![],
            rejected: vec![],
        };
        for update in from_report(&Report::Status {
            accepting: true,
            published,
        }) {
            state.apply(update);
        }
        assert_eq!(state.accepting, Some(true));
        assert_eq!(
            state.activity.len(),
            1,
            "no relay took it: {:?}",
            state.activity
        );
        state.apply(Update::Stopped(Some("the relay client stopped".to_owned())));
        assert_eq!(state.accepting, None);
    }

    #[test]
    fn groups_repeats_in_activity() {
        let mut state = State::default();
        let at = Timestamp::from_secs;
        let failed = Report::Failed {
            task: "status",
            error: "timeout".to_owned(),
        };
        for n in 0..3 {
            for update in from_report(&failed) {
                state.apply_at(update, at(100 + n));
            }
        }
        assert_eq!(state.activity.len(), 1);
        assert_eq!(state.activity[0].count, 3);
        assert!(state.activity[0].text().ends_with("(3 times)"));

        // Dropped requests group too, and the newest repeat comes first.
        let dropped = Report::Handled(Outcome::Dropped(Dropped::Paused));
        for n in 0..30 {
            for update in from_report(&dropped) {
                state.apply_at(update, at(200 + n));
            }
        }
        state.apply_at(Update::Notice("other".to_owned()), at(300));
        for update in from_report(&dropped) {
            state.apply_at(update, at(301));
        }
        let newest = &state.activity[0];
        assert_eq!(
            (newest.kind.clone(), newest.count),
            (EventKind::DroppedWhilePaused, 31)
        );
        assert_eq!((newest.first_at, newest.last_at), (at(200), at(301)));
        assert!(newest.text().starts_with("31 cheer requests"));
        assert_eq!(state.unread(), 3);
        state.mark_read();
        assert_eq!(state.unread(), 0);
        let id = state.activity[1].id;
        state.dismiss(id);
        assert_eq!(state.activity.len(), 2);

        for n in 0..ACTIVITY {
            state.apply(Update::Notice(n.to_string()));
        }
        assert_eq!(state.activity.len(), ACTIVITY);
    }

    #[test]
    fn warns_before_accepting_unprepared() {
        let mut state = State::default();
        assert!(state.accept_warnings().is_empty(), "nothing known yet");
        state.apply(Update::BackedUp(false));
        state.apply(Update::Name(Name {
            name: "Amber Otter".to_owned(),
            derived: true,
        }));
        assert_eq!(state.accept_warnings().len(), 2);
        state.apply(Update::Words(Some(vec!["abandon".to_owned(); 12])));
        state.apply(Update::BackedUp(true));
        assert_eq!(state.words, None, "hidden once saved");
        state.apply(Update::Name(Name {
            name: "Ada".to_owned(),
            derived: false,
        }));
        assert!(state.accept_warnings().is_empty());
    }

    #[test]
    fn follows_a_restart() {
        let mut state = State::default();
        state.apply(Update::Started {
            link: "old".to_owned(),
        });
        state.apply(Update::RelaysSaving(Saving::InProgress));
        state.apply(Update::Restarting);
        assert_eq!(state.phase, Phase::Starting);
        state.apply(Update::Started {
            link: "new".to_owned(),
        });
        assert_eq!(state.phase, Phase::Running);
        assert_eq!(state.link.as_deref(), Some("new"));
        assert_eq!(
            state.relays_saving,
            Some(Saving::Saved {
                unreached: Vec::new()
            })
        );
    }

    #[test]
    fn describes_the_stream() {
        let now = Timestamp::from_secs(10_000);
        let open = Stream {
            started_at: Some(Timestamp::from_secs(10_000 - 720)),
            obs_live: true,
            continued_from: None,
        };
        assert_eq!(
            open.describe(now).as_deref(),
            Some("Stream started 12 min ago")
        );
        let not_followed = Stream {
            started_at: None,
            obs_live: true,
            continued_from: None,
        };
        assert!(
            not_followed
                .describe(now)
                .unwrap()
                .starts_with("OBS is streaming")
        );
        assert_eq!(Stream::default().describe(now), None);
    }

    #[test]
    fn follows_the_stream() {
        use cheerflow_service::ledger::StreamSession;
        use cheerflow_service::run::StreamReport;

        // OBS streaming goes to the loop; its report says what happened.
        let started = OverlayEvent::Streaming {
            started: true,
            instance: "alert".to_owned(),
        };
        assert_eq!(from_overlay(&started), None);

        let report = Report::Stream(StreamReport {
            session: Some(StreamSession {
                id: 1,
                started_at: 1_000,
                ended_at: None,
            }),
            obs_live: true,
            continued_from: None,
            happened: Some(StreamChange::Started {
                by: SessionBy::Obs,
                accepted: true,
            }),
        });
        let mut state = State::default();
        for update in from_report(&report) {
            state.apply(update);
        }
        assert_eq!(
            state.stream,
            Some(Stream {
                started_at: Some(Timestamp::from_secs(1_000)),
                obs_live: true,
                continued_from: None,
            })
        );
        assert_eq!(
            state.activity[0].text(),
            "OBS started streaming: a new stream. Accepting cheers."
        );
        // At start, with nothing new: no notice.
        let quiet = Report::Stream(StreamReport {
            session: None,
            obs_live: false,
            continued_from: None,
            happened: None,
        });
        assert_eq!(from_report(&quiet).len(), 1);
    }

    #[test]
    fn says_when_a_recovery_finishes() {
        use cheerflow_service::run::RecoveryProgress;
        let last = |abandoned, abandoned_sats| Recovering {
            missing: 1,
            missing_sats: 500,
            abandoned,
            abandoned_sats,
        };
        let still = from_report(&Report::Recovery(RecoveryProgress {
            pending: Some(last(0, 0)),
            finished: None,
        }));
        assert_eq!(still, [Update::Recovering(Some(last(0, 0)))]);
        let done = from_report(&Report::Recovery(RecoveryProgress {
            pending: None,
            finished: Some(last(0, 0)),
        }));
        assert_eq!(done[0], Update::Recovering(None));
        assert!(
            matches!(&done[1], Update::Notice(text) if text.contains("everything the Ark server could find is back"))
        );
        let lost = from_report(&Report::Recovery(RecoveryProgress {
            pending: None,
            finished: Some(last(3, 2_100)),
        }));
        assert!(
            matches!(&lost[1], Update::Notice(text) if text.contains("never answered for 2,100 sats,"))
        );
    }
}
