//! The streamer's app (`cheerflow-wallet.md`): the cheer service with its
//! wallet, in a Dioxus desktop window with a tray icon. The service runs on
//! its own thread and runtime (`service.rs`); what the window shows comes
//! from its reports (`state.rs`). Closing the window hides it while the tray
//! is there; Quit pauses cheers and stops the service.
//!
//! Dioxus runs no tasks (`use_future`, signal updates) while the window can't
//! be seen: it applies each render in a `requestAnimationFrame` callback and
//! waits for that before polling again, and WebKitGTK runs none for a hidden
//! or covered window. Anything that must work then, like the tray's Quit, runs
//! in an event handler instead (spike A2).
//!
//! Usage: `cheerflow-wallet [--datadir DIR] [--regtest] [--spa-url URL]`.

// On Windows a release build opens no console window beside the app's (its
// output, and `--help`, then go nowhere); a debug build keeps one.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod quit;
mod review;
mod sending;
mod service;
mod settings;
mod state;
mod status;

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use clap::Parser;
use cheerflow_service::run::StreamCommand;
use cheerflow_service::wallet::{self, Network, RegtestStack, Setup};
use dioxus::desktop::tao::event::{Event, WindowEvent};
use dioxus::desktop::trayicon::menu::{Menu, MenuId, MenuItem};
use dioxus::desktop::trayicon::{TrayIcon, TrayIconBuilder};
use dioxus::desktop::{
    Config, WindowBuilder, WindowCloseBehaviour, use_muda_event_handler,
    use_tray_icon_event_handler, use_wry_event_handler, window,
};
use dioxus::prelude::*;
use nostr::types::RelayUrl;
use tokio::sync::mpsc;

use crate::quit::Risk;
use crate::service::{OnFailure, Options, Request, STOP_TIMEOUT};
use crate::settings::{BTC, Form, MAX_NAME, currency_choices};
use crate::status::{Fix, Severity};
use crate::state::{Backups, Phase, Restore, Saving, State, StreamSettings, Update, group};

static STARTED: OnceLock<Instant> = OnceLock::new();

/// Where `contrib/regtest/regtest up` describes the stack.
const DEFAULT_REGTEST_ENV: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/regtest/env");

/// The window's styles, after the theme (`cheerflow-theme`), whose
/// variables they use.
const STYLE: &str = "
body { margin: 0; font-family: var(--cf-font); background: var(--cf-bg); color: var(--cf-text); line-height: 1.5; }
html { scrollbar-gutter: stable; }
main { padding: 1.25rem; max-width: 40rem; margin: 0 auto; }
header { display: flex; align-items: center; gap: .75rem; }
h1 { font-size: 1.4rem; letter-spacing: -.03em; margin: 0; }
h2 { font-size: 1rem; margin: 1.5rem 0 .5rem; }
:focus-visible { outline: 2px solid var(--cf-primary); outline-offset: 2px; }
.muted { color: var(--cf-muted); }
.error { color: var(--cf-danger); }
.pill { font-size: .75rem; font-weight: 700; letter-spacing: .06em; text-transform: uppercase; border: 1px solid var(--cf-border); border-radius: 100px; padding: .125rem .625rem; color: var(--cf-muted); }
.pill.on { color: var(--cf-primary); border-color: var(--cf-primary); }
.pill.live { color: var(--cf-on-primary); background: var(--cf-danger); border-color: transparent; }
.settings label.check { display: flex; gap: .5rem; align-items: baseline; font-weight: 400; }
.settings label.check input { width: auto; flex: none; margin: 0; }
.card { background: var(--cf-surface); border: 1px solid var(--cf-border); border-radius: .75rem; padding: 1rem; margin: 1rem 0; }
.label { font-size: .8rem; color: var(--cf-muted); }
.balance { font-size: 1.4rem; font-weight: 700; letter-spacing: -.02em; font-variant-numeric: tabular-nums; }
.controls { display: flex; flex-wrap: wrap; gap: .5rem; align-items: center; margin-top: 1rem; }
button { font: inherit; font-weight: 600; color: var(--cf-text); background: var(--cf-surface); border: 1px solid var(--cf-border-strong); border-radius: .375rem; padding: .375rem .75rem; cursor: pointer; }
button:hover { background: var(--cf-raised); }
button:disabled { opacity: .5; cursor: default; }
button.primary { background: var(--cf-primary); color: var(--cf-on-primary); border-color: transparent; }
button.primary:hover { filter: brightness(1.08); }
.link { word-break: break-all; font-size: .9rem; }
.status { list-style: none; margin: 1rem 0; padding: 0; }
.status li { display: flex; flex-wrap: wrap; gap: .5rem; align-items: center; justify-content: space-between; background: var(--cf-surface); border: 1px solid var(--cf-border); border-left: .25rem solid var(--cf-primary); border-radius: .5rem; padding: .5rem .75rem; margin-bottom: .5rem; }
.status li.warning { border-left-color: var(--cf-warning); }
.status li span { flex: 1 1 16rem; }
.activity { list-style: none; margin: 0; padding: 0; }
.activity li { display: flex; flex-wrap: wrap; gap: .5rem; align-items: baseline; border-top: 1px solid var(--cf-border); padding: .5rem 0; }
.activity li:first-child { border-top: 0; }
.activity li span:first-child { flex: 1 1 16rem; }
.cheers { list-style: none; margin: 0; padding: 0; }
.cheers li { border-top: 1px solid var(--cf-border); padding: .5rem 0; }
.cheers .amount { float: right; color: var(--cf-primary); font-weight: 700; font-variant-numeric: tabular-nums; }
.cheers p { margin: .125rem 0 0; color: var(--cf-muted); }
.cheers .show { margin-top: .25rem; font-size: .85em; }
.settings label { display: block; font-size: .85rem; font-weight: 600; margin-top: 1rem; }
.settings label:first-of-type { margin-top: .5rem; }
.settings input, .settings select, .settings textarea { display: block; width: 100%; box-sizing: border-box; margin-top: .25rem; }
textarea { font: inherit; font-size: .9rem; color: var(--cf-text); background: var(--cf-bg); border: 1px solid var(--cf-border-strong); border-radius: .375rem; padding: .375rem .5rem; resize: vertical; }
select { font: inherit; color: var(--cf-text); background: var(--cf-bg); border: 1px solid var(--cf-border-strong); border-radius: .375rem; padding: .375rem .5rem; }
.warning-text { color: var(--cf-warning); }
.hint { font-size: .8rem; color: var(--cf-muted); margin: .25rem 0 0; }
.wrap { word-break: break-all; }
.summary { display: grid; grid-template-columns: max-content 1fr; gap: .25rem .75rem; margin: .5rem 0; }
.summary dt { color: var(--cf-muted); }
.summary dd { margin: 0; }
.header-action { margin-left: auto; margin-top: 0; }
button.attention { border-color: var(--cf-warning); color: var(--cf-warning); }
.review { list-style: none; margin: 0; padding: 0; }
.review > li { border-top: 1px solid var(--cf-border); padding: .75rem 0; }
.review > li:first-child { border-top: 0; }
.review p { margin: .25rem 0; }
.candidates { margin: .5rem 0; padding-left: 1.25rem; }
.candidates li { margin: .25rem 0; }
.card.attention { border-left: .25rem solid var(--cf-warning); }
.card h2 { margin-top: 0; }
.warnings { margin: .5rem 0; padding-left: 1.25rem; }
input { font: inherit; color: var(--cf-text); background: var(--cf-bg); border: 1px solid var(--cf-border-strong); border-radius: .375rem; padding: .375rem .5rem; min-width: 0; flex: 1 1 12rem; }
.restore textarea, .restore input { display: block; width: 100%; box-sizing: border-box; margin-top: .25rem; }
.restore label { display: block; font-size: .85rem; font-weight: 600; margin-top: 1rem; }
.folders { margin: .5rem 0; padding-left: 1.25rem; word-break: break-all; }
details summary { cursor: pointer; font-weight: 600; margin-top: 1rem; }
.words { columns: 3 8rem; margin: .75rem 0; padding-left: 2rem; font-variant-numeric: tabular-nums; }
.overlays { list-style: none; margin: 0; padding: 0; }
.overlays li { border-top: 1px solid var(--cf-border); padding: .5rem 0; }
.overlays li:first-child { border-top: 0; }
.obs { color: var(--cf-muted); }
.obs.on { color: var(--cf-secondary); }
button.danger { color: var(--cf-danger); border-color: var(--cf-danger); }
label.button { display: inline-block; font-weight: 600; background: var(--cf-surface); border: 1px solid var(--cf-border-strong); border-radius: .375rem; padding: .375rem .75rem; cursor: pointer; }
label.button:hover { background: var(--cf-raised); }
a.drag { display: inline-block; font-weight: 600; color: var(--cf-on-primary); background: var(--cf-secondary); border-radius: .375rem; padding: .375rem .75rem; text-decoration: none; cursor: grab; }
";

/// Prints a line prefixed with the time since launch.
/// Prints what the libraries log (Bark's especially: its daemon's sync,
/// Lightning claims, reconnects) to stdout beside the app's own lines.
/// `CHEERFLOW_LOG` sets the level: `off`, `error`, `warn`, `info` (the
/// default: Bark's info and every crate's warnings), `debug` or `trace`
/// (every crate's, at that level).
struct Logger {
    /// The level for every crate, if `CHEERFLOW_LOG` set one.
    all: Option<log::LevelFilter>,
}

impl Logger {
    fn install() {
        let all = std::env::var("CHEERFLOW_LOG").ok().and_then(|level| level.parse().ok());
        let logger = Box::leak(Box::new(Logger { all }));
        if log::set_logger(logger).is_ok() {
            log::set_max_level(all.unwrap_or(log::LevelFilter::Info));
        }
    }
}

impl log::Log for Logger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        match self.all {
            Some(all) => metadata.level() <= all,
            None if metadata.target().starts_with("bark") => metadata.level() <= log::Level::Info,
            None => metadata.level() <= log::Level::Warn,
        }
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            log(format!("{} {}: {}", record.level(), record.target(), record.args()));
        }
    }

    fn flush(&self) {}
}

fn log(line: impl std::fmt::Display) {
    let started = STARTED.get_or_init(Instant::now);
    println!("[{:>8.3}s] {line}", started.elapsed().as_secs_f64());
}

#[derive(Parser)]
struct Cli {
    /// Wallet directory [default: the platform's data directory, then
    /// cheerflow/<network>; with --regtest, one in the stack's data directory]
    #[arg(long)]
    datadir: Option<PathBuf>,
    /// The network: signet or bitcoin (mainnet). Everything network-specific
    /// (Ark server, chain source, data directory, cheer page) follows from it
    #[arg(long, default_value_t = wallet::DEFAULT_NETWORK, conflicts_with = "regtest")]
    network: Network,
    /// Run on the local regtest stack (`contrib/regtest`), with its relay
    #[arg(long)]
    regtest: bool,
    /// The regtest stack's env file, written by `regtest up`
    #[arg(long, default_value = DEFAULT_REGTEST_ENV, value_name = "FILE")]
    regtest_env: PathBuf,
    /// Where the cheer page is hosted, for the cheer link, built for the same
    /// network [default: the network's; `dx serve`'s with --regtest]
    #[arg(long)]
    spa_url: Option<String>,
}

/// Shared with the UI through Dioxus's context. The update receiver is taken
/// once, by the task that drains it.
#[derive(Clone)]
struct Channels {
    requests: mpsc::UnboundedSender<Request>,
    updates: Arc<Mutex<Option<mpsc::UnboundedReceiver<Update>>>>,
    /// What quitting now would leave undone, kept current by the service
    /// thread.
    risk: Arc<Mutex<Risk>>,
    /// Set once the window can be shown from the service thread.
    on_failure: OnFailure,
    /// Likewise: brings the window forward, for what the streamer must see.
    on_attention: OnFailure,
    /// Whether the service stopped with an error: the window then shows
    /// only that, and closing it quits.
    failed: Arc<AtomicBool>,
}

fn main() -> anyhow::Result<()> {
    STARTED.get_or_init(Instant::now);
    Logger::install();
    // The lines count seconds from here; this ties them to the clock.
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    log(format!("Started at {unix} (Unix seconds, UTC)"));
    // Bark's gRPC client uses rustls, which needs a crypto provider chosen
    // before the first connection.
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("a rustls crypto provider is already installed"))?;

    let cli = Cli::parse();
    let options = options(cli)?;
    log(format!("Opening the wallet in {}", options.datadir.display()));
    let risk = options.risk.clone();
    let on_failure = options.on_failure.clone();
    let on_attention = options.on_attention.clone();
    let (requests, updates) = service::start(options);
    let channels = Channels {
        requests,
        updates: Arc::new(Mutex::new(Some(updates))),
        risk,
        on_failure,
        on_attention,
        failed: Arc::default(),
    };

    // Always hide on close; the close handler in `App` quits instead when
    // there is no tray icon to bring the window back.
    let config = Config::new()
        .with_window(WindowBuilder::new().with_title("Cheerflow"))
        // The theme's background, so the window isn't white before the page draws.
        .with_background_color({
            let (r, g, b) = cheerflow_theme::BACKGROUND;
            (r, g, b, 255)
        })
        .with_close_behaviour(WindowCloseBehaviour::WindowHides);
    dioxus::LaunchBuilder::desktop()
        .with_cfg(config)
        .with_context(channels)
        .launch(App);
    Ok(())
}

/// What the service runs on, from the command line.
fn options(cli: Cli) -> anyhow::Result<Options> {
    let (setup, relays, default_datadir) = if cli.regtest {
        let stack = RegtestStack::read(&cli.regtest_env)?;
        let env = std::fs::canonicalize(&cli.regtest_env).unwrap_or(cli.regtest_env.clone());
        let datadir = env.parent().unwrap_or(Path::new(".")).join("data").join("cheerflow-app");
        (stack.setup(), Some(vec![RelayUrl::parse(&stack.relay)?]), datadir)
    } else {
        (Setup::new(cli.network)?, None, wallet::default_datadir(cli.network)?)
    };
    let spa_url = match cli.spa_url {
        Some(url) => url,
        None => wallet::profile(setup.network)?.spa_url.to_owned(),
    };
    Ok(Options {
        datadir: cli.datadir.unwrap_or(default_datadir),
        setup,
        relays,
        spa_url,
        risk: Arc::default(),
        on_failure: OnFailure::default(),
        on_attention: OnFailure::default(),
    })
}

/// The tray icon and its menu item ids.
struct Tray {
    _icon: TrayIcon,
    skip: MenuId,
    show: MenuId,
    quit: MenuId,
}

/// Fails where the platform has no tray. On Linux that means no
/// libappindicator, which `libappindicator-sys` reports by panicking while the
/// tray is built, so the panic is caught here (its message still prints).
/// Uncaught, Dioxus would catch it and render nothing, and the window, set to
/// hide on close, could then never quit.
fn build_tray() -> anyhow::Result<Tray> {
    let skip = MenuItem::new("Skip alert", true, None);
    let show = MenuItem::new("Show", true, None);
    let quit = MenuItem::new("Quit", true, None);
    let menu = Menu::new();
    menu.append_items(&[&skip, &show, &quit])?;
    let mut builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Cheerflow");
    if let Ok(icon) = dioxus::desktop::default_icon() {
        builder = builder.with_icon(icon);
    }
    let icon = std::panic::catch_unwind(AssertUnwindSafe(|| builder.build()))
        .map_err(|_| anyhow::anyhow!("libappindicator couldn't be loaded"))??;
    Ok(Tray {
        _icon: icon,
        skip: skip.id().clone(),
        show: show.id().clone(),
        quit: quit.id().clone(),
    })
}

/// Pauses cheers and stops the service, then exits the process. `launch`
/// never returns, so this is the only orderly way out. Blocks the UI thread
/// while the service stops; called from event handlers, which run even while
/// Dioxus tasks don't.
fn quit(requests: &mpsc::UnboundedSender<Request>) -> ! {
    log("Quitting: pausing cheers and stopping the service");
    let (done, stopped) = std_mpsc::channel();
    let _ = requests.send(Request::Shutdown(done));
    // A little longer than the service gives itself, so its own answer wins.
    match stopped.recv_timeout(STOP_TIMEOUT + std::time::Duration::from_secs(2)) {
        Ok(()) => log("Stopped"),
        Err(std_mpsc::RecvTimeoutError::Disconnected) => log("The service wasn't running"),
        Err(std_mpsc::RecvTimeoutError::Timeout) => log("The service didn't stop in time; exiting anyway"),
    }
    std::process::exit(0);
}

/// [`quit`] for an event handler, which must return `()`, not `!`.
fn quit_now(requests: &mpsc::UnboundedSender<Request>) {
    quit(requests)
}

/// What the window shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    Main,
    Settings,
    Review,
    Activity,
    Send,
}

#[component]
fn App() -> Element {
    let channels = use_context::<Channels>();
    let mut state = use_signal(State::default);
    let mut copied = use_signal(|| None::<bool>);
    // The warnings before Accept are shown once per run (§3.1.1).
    let mut confirming = use_signal(|| false);
    let mut warned = use_signal(|| false);
    let mut view = use_signal(|| View::Main);

    let tray = use_hook(|| match build_tray() {
        Ok(tray) => {
            log("Tray icon created; closing the window hides it");
            Some(Rc::new(tray))
        }
        Err(error) => {
            log(format!("No tray icon ({error}); closing the window quits"));
            None
        }
    });
    // Set by Show; the window is focused once it is visible. tao's
    // `set_visible` only queues a request, and its `set_focus` does nothing
    // while the window is still hidden, so focusing straight after showing
    // never reaches the window manager.
    let focus_pending = use_hook(|| Arc::new(AtomicBool::new(false)));
    {
        let desktop = window();
        let focus_pending = focus_pending.clone();
        use_wry_event_handler(move |event, _| {
            if matches!(event, Event::MainEventsCleared)
                && focus_pending.load(Ordering::SeqCst)
                && desktop.window.is_visible()
            {
                focus_pending.store(false, Ordering::SeqCst);
                desktop.window.set_focus();
            }
        });
    }
    // Quit, unless something's pending: then the window shows why, and
    // the streamer chooses (§2.4). Read from the service thread's copy,
    // current even while the window is hidden and Dioxus runs no tasks.
    let ask_to_quit = {
        let (risk, requests, desktop) = (channels.risk.clone(), channels.requests.clone(), window());
        let focus_pending = focus_pending.clone();
        let failed = channels.failed.clone();
        Rc::new(move || {
            let reasons = risk.lock().unwrap().reasons();
            // Once the service has failed, nothing it was doing can finish.
            if reasons.is_empty() || failed.load(Ordering::SeqCst) {
                quit(&requests);
            }
            log("Quit asked while something's pending; asking first");
            desktop.window.set_visible(true);
            focus_pending.store(true, Ordering::SeqCst);
            // A copy: signals are handles, and this keeps the closure `Fn`.
            let mut state = state;
            state.write().quitting = Some(reasons);
        })
    };
    {
        let (tray, desktop) = (tray.clone(), window());
        let requests = channels.requests.clone();
        let ask_to_quit = ask_to_quit.clone();
        let focus_pending = focus_pending.clone();
        // Not use_tray_menu_event_handler: muda keeps only the first event
        // handler set, and Dioxus sets its menu bar's first, so tray menu
        // clicks arrive as muda menu events (Dioxus 0.7.10).
        use_muda_event_handler(move |event| {
            let Some(tray) = &tray else { return };
            if event.id == tray.skip {
                // The window stays where it is unless nothing was skipped.
                let _ = requests.send(Request::SkipAlert { from_tray: true, asked: Instant::now() });
            } else if event.id == tray.show {
                desktop.window.set_visible(true);
                focus_pending.store(true, Ordering::SeqCst);
            } else if event.id == tray.quit {
                ask_to_quit();
            }
        });
        use_tray_icon_event_handler(|_| {});
    }
    // A failed service shows its error, with the window brought up from the
    // tray if it was hidden there: no window may look as if it still works.
    use_hook(|| {
        let (failed, desktop) = (channels.failed.clone(), window());
        let (attention_focus, attention_window) = (focus_pending.clone(), desktop.window.clone());
        let focus_pending = focus_pending.clone();
        let window = desktop.window.clone();
        let _ = channels.on_failure.set(Box::new(move || {
            failed.store(true, Ordering::SeqCst);
            window.set_visible(true);
            focus_pending.store(true, Ordering::SeqCst);
        }));
        let _ = channels.on_attention.set(Box::new(move || {
            attention_window.set_visible(true);
            attention_focus.store(true, Ordering::SeqCst);
        }));
    });
    {
        let has_tray = tray.is_some();
        let (failed, requests) = (channels.failed.clone(), channels.requests.clone());
        use_wry_event_handler(move |event, _| {
            if let Event::WindowEvent { event: WindowEvent::CloseRequested, .. } = event {
                if failed.load(Ordering::SeqCst) {
                    quit(&requests);
                } else if has_tray {
                    log("Window hidden; the service keeps running");
                } else {
                    ask_to_quit();
                }
            }
        });
    }

    // Updates from the service thread.
    let updates = channels.updates.clone();
    use_future(move || {
        let updates = updates.clone();
        async move {
            let mut updates = updates.lock().unwrap().take().expect("update receiver taken twice");
            while let Some(update) = updates.recv().await {
                match &update {
                    // Never the words themselves.
                    Update::Words(Some(_)) => log("Showing the recovery words"),
                    _ => log(format!("{update:?}")),
                }
                if let Update::Open(url) = &update {
                    // Dioxus opens any http(s) page the window navigates to
                    // in the system browser, and stays where it is.
                    let quoted = serde_json::to_string(url).unwrap_or_default();
                    let _ = document::eval(&format!("window.location.assign({quoted})"));
                }
                state.write().apply(update);
            }
        }
    });

    let requests = channels.requests.clone();
    let current = state.read().clone();
    // Only the error, and the way out.
    if let Phase::Stopped(Some(error)) = &current.phase {
        return rsx! {
            style { {cheerflow_theme::CSS} }
            style { {STYLE} }
            main {
                header { h1 { "Cheerflow" } }
                section { class: "card attention", role: "alertdialog", aria_label: "Cheerflow stopped",
                    h2 { "Cheerflow stopped" }
                    p { "Something went wrong, and Cheerflow can't take cheers until it's opened again. Your wallet and your cheers are kept as they are." }
                    p { class: "error", "{error}" }
                    div { class: "controls",
                        button {
                            class: "primary",
                            autofocus: true,
                            onclick: move |_| quit_now(&requests),
                            "Quit"
                        }
                    }
                }
            }
        };
    }
    let running = current.phase == Phase::Running;
    let (pill, pill_class) = match (&current.phase, current.accepting) {
        (Phase::Starting | Phase::Unreachable(_), _) => ("Starting", "pill"),
        (Phase::Stopped(_), _) => ("Stopped", "pill"),
        (Phase::Running, Some(true)) => ("Accepting cheers", "pill on"),
        (Phase::Running, _) => ("Paused", "pill"),
    };
    let link = current.link.clone().unwrap_or_default();
    let copy = move |_| {
        let link = link.clone();
        spawn(async move {
            let quoted = serde_json::to_string(&link).unwrap_or_default();
            let mut eval = document::eval(&format!(
                "navigator.clipboard.writeText({quoted}).then(() => dioxus.send(true), () => dioxus.send(false))"
            ));
            copied.set(Some(eval.recv::<bool>().await.unwrap_or(false)));
        });
    };

    let warnings = current.accept_warnings();
    let entries = status::entries(&current);
    let unread = current.unread();
    let now = nostr::types::Timestamp::now();
    let accept = {
        let (requests, has_warnings) = (requests.clone(), !warnings.is_empty());
        move |_| {
            if has_warnings && !warned() {
                confirming.set(true);
            } else {
                let _ = requests.send(Request::Accept);
            }
        }
    };
    let accept_anyway = {
        let requests = requests.clone();
        move |_| {
            warned.set(true);
            confirming.set(false);
            let _ = requests.send(Request::Accept);
        }
    };
    rsx! {
        style { {cheerflow_theme::CSS} }
        style { {STYLE} }
        main {
            header {
                h1 { "Cheerflow" }
                span { class: pill_class, "{pill}" }
                if running && current.stream.as_ref().is_some_and(|stream| stream.started_at.is_some()) {
                    span { class: "pill live", "Live" }
                }
                div { class: "header-action controls",
                    if view() != View::Main {
                        button {
                            onclick: move |_| {
                                if view() == View::Activity {
                                    state.write().mark_read();
                                }
                                view.set(View::Main);
                            },
                            "Back"
                        }
                    } else {
                        button {
                            class: if unread > 0 { "attention" } else { "" },
                            onclick: move |_| {
                                state.write().mark_read();
                                view.set(View::Activity);
                            },
                            if unread > 0 { "Activity ({unread})" } else { "Activity" }
                        }
                        button { onclick: move |_| view.set(View::Send), "Send" }
                        button { onclick: move |_| view.set(View::Settings), "Settings" }
                    }
                }
            }
            if let Some(reasons) = &current.quitting {
                section { class: "card attention", role: "alertdialog", aria_label: "Quit Cheerflow?",
                    h2 { "Quit Cheerflow?" }
                    ul { class: "warnings",
                        for reason in reasons.iter() {
                            li { "{reason}" }
                        }
                    }
                    p { "If you quit now, these stay as they are until you open Cheerflow again, and until then the payments aren't final." }
                    p { class: "muted", "\"Quit when done\" pauses cheers and quits by itself once nothing's pending." }
                    div { class: "controls",
                        button {
                            class: "primary",
                            onclick: { let requests = requests.clone(); move |_| {
                                let _ = requests.send(Request::QuitWhenDone);
                                let mut current = state.write();
                                current.quitting = None;
                                current.quit_when_done = true;
                            } },
                            "Quit when done"
                        }
                        button {
                            class: "danger",
                            onclick: { let requests = requests.clone(); move |_| quit_now(&requests) },
                            "Quit now"
                        }
                        button { onclick: move |_| state.write().quitting = None, "Keep running" }
                    }
                }
            }
            if let Some(Restore::Done { replaced: Some(dir) }) = &current.restore {
                section { class: "card", role: "status",
                    p { "Restored. The wallet it replaced is kept in {dir}, with its own recovery words, in case you need it." }
                    div { class: "controls",
                        button { onclick: move |_| state.write().restore = None, "OK" }
                    }
                }
            }
            if current.quit_when_done {
                section { class: "card attention", role: "status",
                    p { "Cheers are paused, and Cheerflow quits once nothing's pending." }
                    div { class: "controls",
                        button {
                            onclick: { let requests = requests.clone(); move |_| quit_now(&requests) },
                            "Quit now"
                        }
                    }
                }
            }
            if view() == View::Activity {
                section { class: "card",
                    h2 { "Activity" }
                    if current.activity.is_empty() {
                        p { class: "muted", "Nothing has happened yet." }
                    } else {
                        ul { class: "activity",
                            for event in current.activity.iter() {
                                li { key: "{event.id}",
                                    span { "{event.text()}" }
                                    span { class: "muted", " · {review::ago(event.last_at, now)}" }
                                    button {
                                        onclick: { let id = event.id; move |_| state.write().dismiss(id) },
                                        "Dismiss"
                                    }
                                }
                            }
                        }
                        div { class: "controls",
                            button { onclick: move |_| state.write().activity.clear(), "Clear all" }
                        }
                    }
                }
            }
            if view() == View::Review {
                ReviewView {
                    items: current.review.clone(),
                    candidates: current.candidates.clone(),
                    note: current.review_note.clone(),
                    running,
                }
            }
            if view() == View::Send {
                sending::SendView {
                    sending: current.sending.clone(),
                    balance: current.balance,
                    running,
                }
            }
            if view() == View::Settings {
                RecoveryView {
                    backed_up: current.backed_up,
                    words: current.words.clone(),
                }
                BackupsView {
                    backups: current.backups.clone(),
                    note: current.backup_note.clone(),
                    running,
                }
                SettingsView {
                    settings: current.settings.clone(),
                    saving: current.saving.clone(),
                    running,
                }
                StreamsView { settings: current.stream_settings, running }
                RefreshView {
                    thresholds: current.thresholds,
                    saving: current.refresh_saving.clone(),
                    running,
                }
                WordFilterView {
                    words: current.blocked_words.clone(),
                    saving: current.blocked_saving.clone(),
                    running,
                }
                RelaysView {
                    relays: current.relays.clone(),
                    saving: current.relays_saving.clone(),
                    running,
                    accepting: current.accepting == Some(true),
                }
                section { class: "card",
                    h2 { "Restore from a backup" }
                    p { "Moving to a new computer? Restore here before you take any cheers, with your recovery words and a backup file from your last installation. Your funds come back from the words; the backup brings back your cheers, settings and overlays." }
                    p { class: "muted", "Only a wallet that has never received anything, like the one Cheerflow made when it first started, can be replaced. It's kept in a folder beside the new one." }
                    if running && !matches!(current.restore, Some(Restore::Done { .. })) {
                        RestoreForm { restore: current.restore.clone() }
                    }
                }
            }
            div { hidden: view() != View::Main,
            match &current.phase {
                Phase::Starting => rsx! {
                    p { class: "muted", "Opening your wallet and publishing your cheer link…" }
                },
                Phase::Unreachable(why) => rsx! {
                    p { class: "error", role: "alert",
                        "Cheerflow couldn't reach the Ark server to set up your wallet. Check your internet connection; it keeps trying until it gets through."
                    }
                    p { class: "muted", "{why}" }
                },
                // Shown alone, above.
                Phase::Stopped(Some(_)) => rsx! {},
                Phase::Stopped(None) => rsx! { p { class: "muted", "The service has stopped." } },
                Phase::Running => rsx! {},
            }
            div { class: "controls",
                if current.accepting == Some(true) {
                    button {
                        onclick: { let requests = requests.clone(); move |_| { let _ = requests.send(Request::Pause); } },
                        "Pause"
                    }
                } else {
                    button {
                        class: "primary",
                        disabled: !running || confirming(),
                        onclick: accept,
                        "Accept cheers"
                    }
                }
                // Streams (stream-sessions-proposal.md §6): by hand, beside
                // OBS following them.
                if let Some(stream) = &current.stream {
                    if stream.started_at.is_some() {
                        button {
                            disabled: !running,
                            onclick: { let requests = requests.clone(); move |_| { let _ = requests.send(Request::Stream(StreamCommand::End)); } },
                            "End stream"
                        }
                    } else {
                        button {
                            disabled: !running,
                            onclick: { let requests = requests.clone(); move |_| { let _ = requests.send(Request::Stream(StreamCommand::Start)); } },
                            "Start stream"
                        }
                    }
                }
                // Ends the alert showing on every alert overlay, as the
                // tray's Skip alert does.
                button {
                    disabled: !running,
                    title: "End the alert showing now, on every alert overlay. Alerts waiting still play.",
                    onclick: { let requests = requests.clone(); move |_| { let _ = requests.send(Request::SkipAlert { from_tray: false, asked: Instant::now() }); } },
                    "Skip alert"
                }
                match &current.skip_status {
                    Some(Ok(said)) => rsx! { output { role: "status", "{said}" } },
                    Some(Err(why)) => rsx! { output { role: "status", class: "error", "{why}" } },
                    None => rsx! {},
                }
            }
            if let Some(text) = current.stream.as_ref().filter(|_| running).and_then(|stream| stream.describe(now)) {
                p { class: "hint", "{text}" }
            }
            if confirming() {
                section { class: "card attention", role: "alertdialog", aria_label: "Before you accept cheers",
                    h2 { "Before you accept cheers" }
                    ul { class: "warnings",
                        for warning in warnings.iter() {
                            li { "{warning}" }
                        }
                    }
                    div { class: "controls",
                        button { class: "primary", onclick: accept_anyway, "Accept anyway" }
                        button { onclick: move |_| confirming.set(false), "Not yet" }
                    }
                }
            }
            if running && !entries.is_empty() {
                ul { class: "status", role: "status",
                    for entry in entries.iter() {
                        li {
                            key: "{entry.key}",
                            class: if entry.severity == Severity::Warning { "warning" } else { "info" },
                            span { "{entry.text}" }
                            for (fix, label) in entry.fixes.iter().copied() {
                                button {
                                    onclick: {
                                        let requests = requests.clone();
                                        move |_| match fix {
                                            Fix::Review => view.set(View::Review),
                                            Fix::Settings => view.set(View::Settings),
                                            Fix::RestoreNoted => {
                                                let _ = requests.send(Request::RestoreNoted);
                                            }
                                            Fix::Accept => {
                                                let _ = requests.send(Request::Accept);
                                            }
                                            Fix::NewStream => {
                                                let _ = requests.send(Request::Stream(StreamCommand::NewStream));
                                            }
                                            Fix::KeepStream => {
                                                let _ = requests.send(Request::Stream(StreamCommand::KeepStream));
                                            }
                                        }
                                    },
                                    "{label}"
                                }
                            }
                        }
                    }
                }
            }
            if let Some(backups) = current.backups.as_ref().filter(|_| running) {
                p { class: "hint", {backups.last(now)} }
            }
            if let Some(link) = &current.link {
                section { class: "card",
                    div { class: "label", "Your cheer link" }
                    p { class: "link", "{link}" }
                    div { class: "controls",
                        button { onclick: copy, "Copy" }
                        output {
                            match copied() {
                                Some(true) => "Copied.",
                                Some(false) => "Couldn't copy: select the link and copy it.",
                                None => "",
                            }
                        }
                    }
                }
            }
            if let Some(balance) = current.balance {
                section { class: "card",
                    div { class: "label", "Balance" }
                    // All of it, so a refresh doesn't change it (E17), in
                    // the unit the streamer chose, then in the other.
                    div { class: "balance", {balance.headline(current.balance_first)} }
                    if let Some(other) = balance.other(current.balance_first) {
                        div { class: "muted", "{other}" }
                    }
                    if !balance.parts(current.balance_first).is_empty() {
                        div { class: "muted", {balance.parts(current.balance_first).join(", ")} }
                    }
                    // Out of round, but spendable. Above the lower
                    // threshold, the status strip says more.
                    if let Some((waiting, 0)) = current.out_of_round && waiting > 0 {
                        div { class: "muted", "{group(waiting)} sats of what's spendable wait for a refresh" }
                    }
                    if let Some((label, unit)) = balance.switch(current.balance_first) {
                        div { class: "controls",
                            button {
                                disabled: !running,
                                onclick: { let requests = requests.clone(); move |_| { let _ = requests.send(Request::SetBalanceFirst(unit)); } },
                                "{label}"
                            }
                        }
                    }
                }
            }
            OverlaysCard {
                overlays: current.overlays.clone(),
                widgets: current.widgets.clone(),
                note: current.overlay_note.clone(),
                running,
            }
            h2 { "Recent cheers" }
            if current.cheers.is_empty() {
                p { class: "muted", "No cheers yet." }
            } else {
                ol { class: "cheers",
                    for cheer in current.cheers.iter() {
                        li { key: "{cheer.id}",
                            span { class: "amount", "{cheer.amount}" }
                            strong { "{cheer.name}" }
                            if !cheer.message.is_empty() {
                                p { "{cheer.message}" }
                            }
                            // Whatever the rules made of it (browser-source.md §5.4.3).
                            button {
                                class: "show",
                                disabled: !running,
                                onclick: {
                                    let (requests, id) = (requests.clone(), cheer.id.clone());
                                    move |_| { let _ = requests.send(Request::ShowCheer(id.clone())); }
                                },
                                "Show on stream"
                            }
                        }
                    }
                }
            }
            }
        }
    }
}

/// The settings the streamer can change while the service runs
/// (`settings.rs`), applied live.
#[component]
fn SettingsView(settings: Option<Form>, saving: Option<Saving>, running: bool) -> Element {
    let channels = use_context::<Channels>();
    // What the streamer is editing, from the settings in use when opened.
    let mut draft = use_signal(|| settings.clone().unwrap_or_default());
    let Some(saved) = settings else {
        return rsx! { p { class: "muted", "The settings appear once the service has started." } };
    };
    let requests = channels.requests.clone();
    let save = move |event: FormEvent| {
        event.prevent_default();
        let _ = requests.send(Request::ApplySettings(draft()));
    };
    let in_progress = saving == Some(Saving::InProgress);
    let changed = draft() != saved;
    let code = draft.read().currency.clone();
    rsx! {
        form { class: "card settings", onsubmit: save,
            h2 { "Settings" }
            label { r#for: "name", "Your name" }
            input {
                id: "name",
                r#type: "text",
                maxlength: "{MAX_NAME}",
                placeholder: "Empty: a name made up for you",
                value: "{draft.read().name}",
                oninput: move |event| draft.write().name = event.value(),
            }
            p { class: "hint", "Your cheer page says \"Cheer for\" this name." }
            label { r#for: "currency", "Currency" }
            select {
                id: "currency",
                value: "{code}",
                onchange: move |event| draft.write().currency = event.value(),
                for choice in currency_choices() {
                    option {
                        value: "{choice}",
                        selected: choice == code,
                        if choice == BTC { "BTC (bitcoin only)" } else { "{choice}" }
                    }
                }
            }
            p { class: "hint", "Cheer amounts are shown and asked for in this currency, as well as in bitcoin." }
            label { r#for: "min", "Smallest cheer ({code})" }
            input {
                id: "min",
                inputmode: "decimal",
                placeholder: "No minimum",
                value: "{draft.read().min}",
                oninput: move |event| draft.write().min = event.value(),
            }
            label { r#for: "max", "Largest cheer ({code})" }
            input {
                id: "max",
                inputmode: "decimal",
                placeholder: "No maximum",
                value: "{draft.read().max}",
                oninput: move |event| draft.write().max = event.value(),
            }
            div { class: "controls",
                button { class: "primary", r#type: "submit", disabled: !running || in_progress || !changed, "Save" }
                button {
                    r#type: "button",
                    disabled: in_progress || !changed,
                    onclick: { let saved = saved.clone(); move |_| draft.set(saved.clone()) },
                    "Undo changes"
                }
                output { role: "status",
                    {saving_status(&saving, "Saved. Your cheer page shows the new settings.")}
                }
            }
        }
    }
}

/// What the saving of a form says, for its status line.
fn saving_status(saving: &Option<Saving>, saved: &str) -> Element {
    match saving {
        Some(Saving::InProgress) => rsx! { "Saving…" },
        Some(Saving::Saved { unreached }) if unreached.is_empty() => rsx! { "{saved}" },
        Some(Saving::Saved { unreached }) => {
            rsx! { "Saved, but {unreached.join(\", \")} didn't take the update." }
        }
        Some(Saving::Failed(why)) => rsx! { span { class: "error", "Not saved: {why}" } },
        None => rsx! {},
    }
}

/// The relays: changing them restarts the service, so only while paused.
#[component]
fn RelaysView(relays: Vec<String>, saving: Option<Saving>, running: bool, accepting: bool) -> Element {
    let channels = use_context::<Channels>();
    let in_use = relays.join("\n");
    let mut draft = use_signal(|| in_use.clone());
    let requests = channels.requests.clone();
    let save = move |event: FormEvent| {
        event.prevent_default();
        let _ = requests.send(Request::SetRelays(draft()));
    };
    let in_progress = saving == Some(Saving::InProgress);
    let changed = draft.read().trim() != in_use;
    rsx! {
        form { class: "card settings", onsubmit: save,
            h2 { "Relays" }
            p { class: "hint",
                "Your cheer link names these Nostr relays, and viewers reach Cheerflow through them. One address per line. "
                "Cheerflow connects only to these. A relay you remove still gets your cheer settings, for links that name it."
            }
            label { r#for: "relays", "Relays" }
            textarea {
                id: "relays",
                rows: "{relays.len().max(3)}",
                spellcheck: "false",
                value: "{draft}",
                oninput: move |event| draft.set(event.value()),
            }
            if accepting {
                p { class: "hint", "Changing relays restarts Cheerflow, so pause cheers first." }
            }
            div { class: "controls",
                button {
                    class: "primary",
                    r#type: "submit",
                    disabled: !running || accepting || in_progress || !changed,
                    "Save and restart"
                }
                button {
                    r#type: "button",
                    disabled: in_progress || !changed,
                    onclick: move |_| draft.set(in_use.clone()),
                    "Undo changes"
                }
                output { role: "status",
                    {saving_status(&saving, "Saved. Your cheer link changed: copy it again.")}
                }
            }
        }
    }
}

/// The overlays for OBS: their links, whether OBS shows them, and adding,
/// removing, setting up and testing them.
#[component]
fn OverlaysCard(
    overlays: Vec<state::Overlay>,
    widgets: Vec<state::Widget>,
    note: Option<(String, String)>,
    running: bool,
) -> Element {
    let channels = use_context::<Channels>();
    let mut copied = use_signal(|| None::<(String, bool)>);
    // The overlay whose removal is being confirmed.
    let mut removing = use_signal(|| None::<String>);
    let mut widget = use_signal(|| "cheerflow.alert".to_owned());
    let copy = move |id: String, url: String| {
        spawn(async move {
            let quoted = serde_json::to_string(&url).unwrap_or_default();
            let mut eval = document::eval(&format!(
                "navigator.clipboard.writeText({quoted}).then(() => dioxus.send(true), () => dioxus.send(false))"
            ));
            copied.set(Some((id, eval.recv::<bool>().await.unwrap_or(false))));
        });
    };
    let send = {
        let requests = channels.requests.clone();
        move |request: Request| {
            let _ = requests.send(request);
        }
    };
    rsx! {
        section { class: "card",
            div { class: "label", "Overlays for OBS" }
            if overlays.is_empty() {
                p { class: "muted", "No overlays yet: add one below." }
            } else {
                p { class: "muted", "Drag a button onto OBS to add it to the current scene, or copy its URL into a new Browser source." }
            }
            ul { class: "overlays",
                for overlay in overlays.iter() {
                    li { key: "{overlay.id}",
                        strong { "{overlay.name}" }
                        if overlay.name != overlay.widget {
                            span { class: "muted", " ({overlay.widget})" }
                        }
                        if let Some((width, height)) = overlay.size {
                            span { class: "muted", " · {width}×{height}" }
                        }
                        span { class: if overlay.pages > 0 { "obs on" } else { "obs" },
                            match overlay.pages {
                                0 => " · not open in OBS".to_owned(),
                                1 => " · open in OBS".to_owned(),
                                n => format!(" · open in {n} places"),
                            }
                        }
                        div { class: "controls",
                            a {
                                class: "drag",
                                href: "{overlay.drag_url}",
                                draggable: "true",
                                title: "Drag onto OBS",
                                // A click would leave this window for the overlay.
                                onclick: move |event| event.prevent_default(),
                                "Drag into OBS"
                            }
                            button {
                                onclick: {
                                    let (id, url) = (overlay.id.clone(), overlay.url.clone());
                                    move |_| copy(id.clone(), url.clone())
                                },
                                "Copy URL"
                            }
                            button {
                                disabled: !running,
                                onclick: {
                                    let (send, id) = (send.clone(), overlay.id.clone());
                                    move |_| send(Request::OverlaySettings(id.clone()))
                                },
                                "Settings…"
                            }
                            button {
                                disabled: !running,
                                onclick: {
                                    let (send, id) = (send.clone(), overlay.id.clone());
                                    move |_| send(Request::TestAlert(id.clone()))
                                },
                                "Test"
                            }
                            if removing() == Some(overlay.id.clone()) {
                                span { "Remove it? OBS stops showing it. " }
                                button {
                                    class: "danger",
                                    onclick: {
                                        let (send, id) = (send.clone(), overlay.id.clone());
                                        move |_| {
                                            removing.set(None);
                                            send(Request::RemoveOverlay(id.clone()));
                                        }
                                    },
                                    "Remove"
                                }
                                button { onclick: move |_| removing.set(None), "Keep" }
                            } else {
                                button {
                                    disabled: !running,
                                    onclick: {
                                        let id = overlay.id.clone();
                                        move |_| removing.set(Some(id.clone()))
                                    },
                                    "Remove…"
                                }
                            }
                            output {
                                match (copied(), &note) {
                                    (Some((id, true)), _) if id == overlay.id => "Copied.".to_owned(),
                                    (Some((id, false)), _) if id == overlay.id => "Couldn't copy.".to_owned(),
                                    (_, Some((id, note))) if *id == overlay.id => note.clone(),
                                    _ => String::new(),
                                }
                            }
                        }
                    }
                }
            }
            if !widgets.is_empty() {
                div { class: "controls",
                    label { r#for: "widget", "Add" }
                    select {
                        id: "widget",
                        onchange: move |event| widget.set(event.value()),
                        for choice in widgets.iter() {
                            option { value: "{choice.id}", selected: choice.id == widget(), "{choice.name}" }
                        }
                    }
                    button {
                        disabled: !running,
                        onclick: move |_| send(Request::AddOverlay(widget())),
                        "Add overlay"
                    }
                }
            }
        }
    }
}

/// The review queue (§3.17): what Cheerflow couldn't settle on its own,
/// and the streamer's choices for each.
#[component]
fn ReviewView(
    items: Vec<cheerflow_service::review::Item>,
    candidates: Option<Vec<cheerflow_service::review::Candidate>>,
    note: Option<String>,
    running: bool,
) -> Element {
    use cheerflow_service::review::{Action, Field, Item};

    let channels = use_context::<Channels>();
    // The payment being attached, whose candidates are shown.
    let mut attaching = use_signal(|| None::<i64>);
    // A refused cheer's field being edited, and its new text.
    let mut editing = use_signal(|| None::<(i64, Field, String)>);
    let send = {
        let requests = channels.requests.clone();
        move |action: Action| {
            let _ = requests.send(Request::Review(action));
        }
    };
    let now = nostr::types::Timestamp::now();
    rsx! {
        section { class: "card",
            h2 { "Review" }
            if items.is_empty() {
                p { class: "muted", "Nothing to review." }
            }
            if let Some(note) = &note {
                output { role: "status", p { "{note}" } }
            }
            ul { class: "review",
                for item in items.iter() {
                    li { key: "{item.label()}",
                        strong { "{review::title(item)}" }
                        for line in review::details(item, now) {
                            p { class: "muted", "{line}" }
                        }
                        match item.clone() {
                            Item::Unmatched { id, .. } => rsx! {
                                div { class: "controls",
                                    button {
                                        disabled: !running,
                                        onclick: { let send = send.clone(); move |_| { attaching.set(Some(id)); send(Action::Candidates); } },
                                        "Attach to a cheer…"
                                    }
                                    button {
                                        disabled: !running,
                                        onclick: { let send = send.clone(); move |_| send(Action::Keep { payment: id }) },
                                        "Keep without a cheer"
                                    }
                                }
                                if attaching() == Some(id) {
                                    match &candidates {
                                        None => rsx! { p { class: "muted", "Finding recent requests…" } },
                                        Some(list) if list.is_empty() => rsx! { p { class: "muted", "No recent requests to attach it to." } },
                                        Some(list) => rsx! {
                                            p { "Which cheer was it for? Requests that expired unpaid or paid too little are listed, newest first." }
                                            ol { class: "candidates",
                                                for candidate in list.iter() {
                                                    li { key: "{candidate.request_id}",
                                                        "{review::candidate(candidate, now)} "
                                                        button {
                                                            disabled: !running,
                                                            onclick: {
                                                                let (send, request) = (send.clone(), candidate.request_id.clone());
                                                                move |_| {
                                                                    attaching.set(None);
                                                                    send(Action::Attach { payment: id, request: request.clone() });
                                                                }
                                                            },
                                                            "Attach"
                                                        }
                                                    }
                                                }
                                            }
                                        },
                                    }
                                }
                            },
                            Item::Delivery { id, sink, name, message, .. } => rsx! {
                                if let Some((editing_id, field, text)) = editing() && editing_id == id {
                                    div { class: "controls",
                                        input {
                                            aria_label: if field == Field::Name { "Name" } else { "Message" },
                                            value: "{text}",
                                            oninput: move |event| editing.set(Some((id, field, event.value()))),
                                        }
                                        button {
                                            class: "primary",
                                            onclick: { let send = send.clone(); move |_| {
                                                if let Some((_, field, text)) = editing() {
                                                    send(Action::Edit { delivery: id, field, text });
                                                }
                                                editing.set(None);
                                            } },
                                            "Save"
                                        }
                                        button { onclick: move |_| editing.set(None), "Cancel" }
                                    }
                                }
                                div { class: "controls",
                                    button {
                                        class: "primary",
                                        disabled: !running,
                                        onclick: { let send = send.clone(); move |_| send(Action::Retry { delivery: id }) },
                                        "Post again"
                                    }
                                    button {
                                        disabled: !running,
                                        onclick: { let name = name.clone(); move |_| editing.set(Some((id, Field::Name, name.clone()))) },
                                        "Edit name"
                                    }
                                    button {
                                        disabled: !running,
                                        onclick: { let message = message.clone(); move |_| editing.set(Some((id, Field::Message, message.clone()))) },
                                        "Edit message"
                                    }
                                    button {
                                        disabled: !running,
                                        onclick: { let send = send.clone(); move |_| send(Action::Settle { delivery: id, posted: true }) },
                                        "It's already on {sink}"
                                    }
                                    button {
                                        disabled: !running,
                                        onclick: { let send = send.clone(); move |_| send(Action::Settle { delivery: id, posted: false }) },
                                        "Don't post it"
                                    }
                                }
                            },
                            Item::Waiting { id, .. } => rsx! {
                                div { class: "controls",
                                    button {
                                        disabled: !running,
                                        onclick: { let send = send.clone(); move |_| send(Action::DropWaiting { credit: id }) },
                                        "Don't post it"
                                    }
                                }
                            },
                        }
                    }
                }
            }
        }
    }
}

/// When funds received out of round are refreshed (§3.12).
#[component]
fn RefreshView(
    thresholds: Option<cheerflow_service::refresh::Thresholds>,
    saving: Option<Saving>,
    running: bool,
) -> Element {
    let channels = use_context::<Channels>();
    let Some(thresholds) = thresholds else {
        return rsx! {};
    };
    let mut on_pause = use_signal(|| thresholds.on_pause.to_string());
    let mut while_accepting = use_signal(|| thresholds.while_accepting.to_string());
    let requests = channels.requests.clone();
    let save = move |event: FormEvent| {
        event.prevent_default();
        let _ = requests.send(Request::SetRefresh(on_pause(), while_accepting()));
    };
    let changed = on_pause() != thresholds.on_pause.to_string()
        || while_accepting() != thresholds.while_accepting.to_string();
    let in_progress = saving == Some(Saving::InProgress);
    rsx! {
        form { class: "card settings", onsubmit: save,
            h2 { "Refreshing" }
            p { class: "hint",
                "Payments from other Ark users and Lightning payments are fully yours once an Ark round refreshes them, which costs a fee. "
                "Cheerflow refreshes them when you pause above the first amount, and while you accept cheers above the second."
            }
            label { r#for: "on-pause", "When paused, above (sats)" }
            input {
                id: "on-pause",
                inputmode: "numeric",
                value: "{on_pause}",
                oninput: move |event| on_pause.set(event.value()),
            }
            label { r#for: "while-accepting", "While accepting, above (sats)" }
            input {
                id: "while-accepting",
                inputmode: "numeric",
                value: "{while_accepting}",
                oninput: move |event| while_accepting.set(event.value()),
            }
            div { class: "controls",
                button { class: "primary", r#type: "submit", disabled: !running || in_progress || !changed, "Save" }
                output { role: "status", {saving_status(&saving, "Saved.")} }
            }
        }
    }
}

/// The word filter: words hidden in cheer names and messages on stream,
/// starting from the built-in list.
#[component]
fn WordFilterView(words: Option<Vec<String>>, saving: Option<Saving>, running: bool) -> Element {
    let channels = use_context::<Channels>();
    let Some(words) = words else {
        return rsx! {};
    };
    let saved = words.join("\n");
    let mut text = use_signal(|| saved.clone());
    let requests = channels.requests.clone();
    let save = move |event: FormEvent| {
        event.prevent_default();
        let _ = requests.send(Request::SetBlockedWords(text()));
    };
    let changed = cheerflow_service::filter::parse(&text()) != words;
    let in_progress = saving == Some(Saving::InProgress);
    rsx! {
        form { class: "card settings", onsubmit: save,
            h2 { "Word filter" }
            p { class: "hint",
                "Cheerflow hides these words in cheer names and messages on stream, with asterisks; you still see the cheer as written here. "
                "One word per line, matched whole, whatever its case; a word ending in * also hides any word it starts. "
                "It's simple: a misspelled word, or one broken up with dots or spaces, gets through. "
                "The list starts with common slurs. Add words, or remove any your platform allows."
            }
            textarea {
                id: "blocked-words",
                rows: "8",
                spellcheck: "false",
                aria_label: "Hidden words, one per line",
                value: "{text}",
                oninput: move |event| text.set(event.value()),
            }
            div { class: "controls",
                button { class: "primary", r#type: "submit", disabled: !running || in_progress || !changed, "Save" }
                button {
                    r#type: "button",
                    onclick: move |_| text.set(cheerflow_service::filter::built_in().join("\n")),
                    "Start again from the built-in list"
                }
                output { role: "status", {saving_status(&saving, "Saved.")} }
            }
        }
    }
}

/// The recovery words and a backup file, and how the restore is going. The
/// restore takes the place of the wallet that's running.
#[component]
fn RestoreForm(restore: Option<Restore>) -> Element {
    let channels = use_context::<Channels>();
    let mut words = use_signal(String::new);
    let mut file = use_signal(|| None::<PathBuf>);
    let in_progress = restore == Some(Restore::InProgress);
    let send = {
        let requests = channels.requests.clone();
        move |request: Request| {
            let _ = requests.send(request);
        }
    };
    let ready = file().is_some() && !words().trim().is_empty();
    let start = {
        let send = send.clone();
        move |_| {
            if let Some(file) = file() {
                send(Request::Restore { words: words(), file });
            }
        }
    };
    rsx! {
        div { class: "restore",
            label { r#for: "restore-words", "Your recovery words" }
            textarea {
                id: "restore-words",
                rows: 3,
                autocomplete: "off",
                spellcheck: false,
                disabled: in_progress,
                value: "{words}",
                oninput: move |event| words.set(event.value()),
            }
            label { r#for: "restore-file", "The backup file" }
            input {
                id: "restore-file",
                r#type: "file",
                accept: ".tar",
                disabled: in_progress,
                onchange: move |event| file.set(event.files().first().map(|f| f.path())),
            }
            p { class: "hint", "A cheerflow-….tar file from a backups folder: the newest is the most complete." }
            match &restore {
                Some(Restore::InProgress) => rsx! {
                    p { role: "status", "Checking the backup, then recovering your funds from the words with the Ark server. This can take a minute." }
                },
                Some(Restore::Failed(why)) => rsx! { p { class: "error", role: "alert", "{why}" } },
                Some(Restore::Incomplete { failed_sats, failed, foreign }) => rsx! {
                    p { class: "warning-text", role: "alert",
                        {incomplete_text(*failed_sats, *failed, *foreign)}
                    }
                    div { class: "controls",
                        button { onclick: { let send = send.clone(); move |_| send(Request::RestoreAnyway) }, "Go ahead anyway" }
                        button { disabled: !ready, onclick: start.clone(), "Try again" }
                    }
                },
                _ => rsx! {},
            }
            if !matches!(restore, Some(Restore::Incomplete { .. })) {
                div { class: "controls",
                    button {
                        class: "danger",
                        disabled: in_progress || !ready,
                        onclick: start,
                        "Replace this wallet"
                    }
                }
            }
        }
    }
}

/// What an incomplete recovery means, for the streamer.
fn incomplete_text(failed_sats: u64, failed: usize, foreign: usize) -> String {
    let mut text = String::from("Your funds came back from the words, but perhaps not all of them:");
    if failed > 0 {
        text.push_str(&format!(
            " the Ark server couldn't say whether {} worth {} sats {} still yours.",
            if failed == 1 { "one payment".to_owned() } else { format!("{failed} payments") },
            group(failed_sats),
            if failed == 1 { "is" } else { "are" },
        ));
    }
    if foreign > 0 {
        text.push_str(&format!(
            " {foreign} more {} found that the wallet couldn't place.",
            if foreign == 1 { "was" } else { "were" },
        ));
    }
    text.push_str(" Trying again later may bring them back; going ahead keeps what came back.");
    text
}

/// Where backups go, when the last was, and the second folder
/// (`backups-proposal.md` §2.5).
#[component]
fn BackupsView(backups: Option<Backups>, note: Option<String>, running: bool) -> Element {
    let channels = use_context::<Channels>();
    let Some(backups) = backups else {
        return rsx! {};
    };
    let send = {
        let requests = channels.requests.clone();
        move |request: Request| {
            let _ = requests.send(request);
        }
    };
    let now = nostr::types::Timestamp::now();
    // Only a failure calls for attention: the funds don't depend on backups.
    let attention = backups.failed.is_some();
    rsx! {
        section { class: if attention { "card attention" } else { "card" },
            h2 { "Backups" }
            p { "Cheerflow backs up your cheers, settings and overlays: 5 minutes after a change, when you quit, and at least daily. In an emergency, your recovery words alone are enough to recover your funds; a backup brings back the rest. Backups are encrypted with a key from your words." }
            p { {backups.last(now)} }
            if let Some(why) = &backups.failed {
                p { class: "error", "The last one failed: {why}" }
            }
            ul { class: "folders",
                li { "{backups.local}" span { class: "muted", " (on this computer)" } }
                if let Some(second) = &backups.second {
                    li { "{second}" }
                }
            }
            if backups.second.is_none() {
                p { "To keep your settings and cheer history if this computer is lost, choose a second folder somewhere that would survive it, like a USB drive or a synced folder such as Dropbox." }
            }
            div { class: "controls",
                label { class: "button",
                    input {
                        r#type: "file",
                        directory: true,
                        hidden: true,
                        disabled: !running,
                        onchange: {
                            let send = send.clone();
                            move |event: FormEvent| {
                                if let Some(folder) = event.files().first() {
                                    send(Request::SetBackupFolder(Some(folder.path())));
                                }
                            }
                        },
                    }
                    if backups.second.is_some() { "Choose another folder" } else { "Choose a second folder" }
                }
                if backups.second.is_some() {
                    button {
                        disabled: !running,
                        onclick: { let send = send.clone(); move |_| send(Request::SetBackupFolder(None)) },
                        "Stop using it"
                    }
                }
                if let Some(note) = &note {
                    output { "{note}" }
                }
            }
        }
    }
}

/// Settings › Streams (`stream-sessions-proposal.md` §6): saved as soon as
/// a box changes.
#[component]
fn StreamsView(settings: Option<StreamSettings>, running: bool) -> Element {
    let channels = use_context::<Channels>();
    let Some(settings) = settings else {
        return rsx! {};
    };
    let save = {
        let requests = channels.requests.clone();
        move |settings: StreamSettings| {
            let _ = requests.send(Request::SetStreamSettings(settings));
        }
    };
    rsx! {
        section { class: "card settings",
            h2 { "Streams" }
            p { class: "hint",
                "A stream groups the cheers for \"This stream\" on goals and leaderboards. "
                "Start and end one with the buttons on the main screen, or let OBS do it."
            }
            label { class: "check",
                input {
                    r#type: "checkbox",
                    checked: settings.follow_obs,
                    disabled: !running,
                    onchange: { let save = save.clone(); move |event: FormEvent| save(StreamSettings { follow_obs: event.checked(), ..settings }) },
                }
                "Start and end streams when OBS starts and stops streaming (needs a Cheerflow overlay open in OBS)"
            }
            label { class: "check",
                input {
                    r#type: "checkbox",
                    checked: settings.accept_on_start,
                    disabled: !running,
                    onchange: move |event: FormEvent| save(StreamSettings { accept_on_start: event.checked(), ..settings }),
                }
                "Accept cheers when a stream starts"
            }
        }
    }
}

/// The recovery words (§3.1.1): shown on request, until the streamer says
/// they saved them.
#[component]
fn RecoveryView(backed_up: Option<bool>, words: Option<Vec<String>>) -> Element {
    let channels = use_context::<Channels>();
    let send = {
        let requests = channels.requests.clone();
        move |request: Request| {
            let _ = requests.send(request);
        }
    };
    rsx! {
        section { class: if backed_up == Some(false) { "card attention" } else { "card" },
            h2 { "Recovery words" }
            p { "These words are the only way to get your money back if this computer breaks or is lost. Write them down on paper and keep them somewhere safe. Anyone who sees them can take your money." }
            if backed_up == Some(true) {
                p { class: "muted", "You said you've written them down." }
            }
            if let Some(words) = &words {
                ol { class: "words",
                    for word in words.iter() {
                        li { "{word}" }
                    }
                }
                div { class: "controls",
                    if backed_up == Some(false) {
                        button { class: "primary", onclick: { let send = send.clone(); move |_| send(Request::BackedUp) }, "I've written them down" }
                    }
                    button { onclick: { let send = send.clone(); move |_| send(Request::HideWords) }, "Hide" }
                }
            } else {
                div { class: "controls",
                    button { onclick: move |_| send(Request::ShowWords), "Show the words" }
                }
            }
        }
    }
}


#[cfg(test)]
mod tests {
    use log::{Level, LevelFilter, Log, Metadata};

    use super::Logger;

    fn shows(logger: &Logger, level: Level, target: &str) -> bool {
        logger.enabled(&Metadata::builder().level(level).target(target).build())
    }

    #[test]
    fn the_logger_shows_bark_s_info_and_every_warning() {
        let default = Logger { all: None };
        assert!(shows(&default, Level::Info, "bark::daemon"));
        assert!(!shows(&default, Level::Debug, "bark::daemon"));
        assert!(shows(&default, Level::Warn, "rustls::conn"));
        assert!(!shows(&default, Level::Info, "rustls::conn"));
        let debug = Logger { all: Some(LevelFilter::Debug) };
        assert!(shows(&debug, Level::Debug, "rustls::conn"));
        assert!(!shows(&debug, Level::Trace, "bark::daemon"));
        let off = Logger { all: Some(LevelFilter::Off) };
        assert!(!shows(&off, Level::Error, "bark::daemon"));
    }
}
