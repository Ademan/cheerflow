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

mod service;
mod state;

use std::cell::Cell;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use clap::Parser;
use cheerflow_service::host;
use cheerflow_service::wallet::{RegtestStack, Setup};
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

use crate::service::{Options, Request, STOP_TIMEOUT};
use crate::state::{Phase, State, Update, group};

static STARTED: OnceLock<Instant> = OnceLock::new();

/// Where `contrib/regtest/regtest up` describes the stack.
const DEFAULT_REGTEST_ENV: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/regtest/env");

/// The window's styles, after the theme (`cheerflow-theme`), whose
/// variables they use.
const STYLE: &str = "
body { margin: 0; font-family: var(--cf-font); background: var(--cf-bg); color: var(--cf-text); line-height: 1.5; }
main { padding: 1.25rem; max-width: 40rem; }
header { display: flex; align-items: center; gap: .75rem; }
h1 { font-size: 1.4rem; letter-spacing: -.03em; margin: 0; }
h2 { font-size: 1rem; margin: 1.5rem 0 .5rem; }
:focus-visible { outline: 2px solid var(--cf-primary); outline-offset: 2px; }
.muted { color: var(--cf-muted); }
.error { color: var(--cf-danger); }
.pill { font-size: .75rem; font-weight: 700; letter-spacing: .06em; text-transform: uppercase; border: 1px solid var(--cf-border); border-radius: 100px; padding: .125rem .625rem; color: var(--cf-muted); }
.pill.on { color: var(--cf-primary); border-color: var(--cf-primary); }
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
.notices { list-style: none; margin: 1rem 0; padding: 0; }
.notices li { background: var(--cf-surface); border: 1px solid var(--cf-border); border-left: .25rem solid var(--cf-warning); border-radius: .5rem; padding: .5rem .75rem; margin-bottom: .5rem; }
.cheers { list-style: none; margin: 0; padding: 0; }
.cheers li { border-top: 1px solid var(--cf-border); padding: .5rem 0; }
.cheers .amount { float: right; color: var(--cf-primary); font-weight: 700; font-variant-numeric: tabular-nums; }
.cheers p { margin: .125rem 0 0; color: var(--cf-muted); }
";

/// Prints a line prefixed with the time since launch.
fn log(line: impl std::fmt::Display) {
    let started = STARTED.get_or_init(Instant::now);
    println!("[{:>8.3}s] {line}", started.elapsed().as_secs_f64());
}

#[derive(Parser)]
struct Cli {
    /// Wallet directory [default: the platform's data directory, then
    /// cheerflow/signet; with --regtest, one in the stack's data directory]
    #[arg(long)]
    datadir: Option<PathBuf>,
    /// Run on the local regtest stack (`contrib/regtest`) rather than
    /// signet, with its relay
    #[arg(long)]
    regtest: bool,
    /// The regtest stack's env file, written by `regtest up`
    #[arg(long, default_value = DEFAULT_REGTEST_ENV, value_name = "FILE")]
    regtest_env: PathBuf,
    /// Where the cheer page is hosted, for the cheer link
    #[arg(long, default_value = host::DEV_SPA_URL)]
    spa_url: String,
}

/// Shared with the UI through Dioxus's context. The update receiver is taken
/// once, by the task that drains it.
#[derive(Clone)]
struct Channels {
    requests: mpsc::UnboundedSender<Request>,
    updates: Arc<Mutex<Option<mpsc::UnboundedReceiver<Update>>>>,
}

fn main() -> anyhow::Result<()> {
    STARTED.get_or_init(Instant::now);
    // Bark's gRPC client uses rustls, which needs a crypto provider chosen
    // before the first connection.
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("a rustls crypto provider is already installed"))?;

    let cli = Cli::parse();
    let options = options(cli)?;
    log(format!("Opening the wallet in {}", options.datadir.display()));
    let (requests, updates) = service::start(options);
    let channels = Channels {
        requests,
        updates: Arc::new(Mutex::new(Some(updates))),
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
        (Setup::signet(), None, cheerflow_service::wallet::default_datadir()?)
    };
    Ok(Options {
        datadir: cli.datadir.unwrap_or(default_datadir),
        setup,
        relays,
        spa_url: cli.spa_url,
    })
}

/// The tray icon and its menu item ids.
struct Tray {
    _icon: TrayIcon,
    show: MenuId,
    quit: MenuId,
}

/// Fails where the platform has no tray. On Linux that means no
/// libappindicator, which `libappindicator-sys` reports by panicking while the
/// tray is built, so the panic is caught here (its message still prints).
/// Uncaught, Dioxus would catch it and render nothing, and the window, set to
/// hide on close, could then never quit.
fn build_tray() -> anyhow::Result<Tray> {
    let show = MenuItem::new("Show", true, None);
    let quit = MenuItem::new("Quit", true, None);
    let menu = Menu::new();
    menu.append_items(&[&show, &quit])?;
    let mut builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Cheerflow");
    if let Ok(icon) = dioxus::desktop::default_icon() {
        builder = builder.with_icon(icon);
    }
    let icon = std::panic::catch_unwind(AssertUnwindSafe(|| builder.build()))
        .map_err(|_| anyhow::anyhow!("libappindicator couldn't be loaded"))??;
    Ok(Tray { _icon: icon, show: show.id().clone(), quit: quit.id().clone() })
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

#[component]
fn App() -> Element {
    let channels = use_context::<Channels>();
    let mut state = use_signal(State::default);
    let mut copied = use_signal(|| None::<bool>);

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
    let focus_pending = use_hook(|| Rc::new(Cell::new(false)));
    {
        let desktop = window();
        let focus_pending = focus_pending.clone();
        use_wry_event_handler(move |event, _| {
            if matches!(event, Event::MainEventsCleared)
                && focus_pending.get()
                && desktop.window.is_visible()
            {
                focus_pending.set(false);
                desktop.window.set_focus();
            }
        });
    }
    {
        let (tray, requests, desktop) = (tray.clone(), channels.requests.clone(), window());
        // Not use_tray_menu_event_handler: muda keeps only the first event
        // handler set, and Dioxus sets its menu bar's first, so tray menu
        // clicks arrive as muda menu events (Dioxus 0.7.10).
        use_muda_event_handler(move |event| {
            let Some(tray) = &tray else { return };
            if event.id == tray.show {
                desktop.window.set_visible(true);
                focus_pending.set(true);
            } else if event.id == tray.quit {
                quit(&requests);
            }
        });
        use_tray_icon_event_handler(|_| {});
    }
    {
        let (has_tray, requests) = (tray.is_some(), channels.requests.clone());
        use_wry_event_handler(move |event, _| {
            if let Event::WindowEvent { event: WindowEvent::CloseRequested, .. } = event {
                if has_tray {
                    log("Window hidden; the service keeps running");
                } else {
                    quit(&requests);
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
                log(format!("{update:?}"));
                state.write().apply(update);
            }
        }
    });

    let requests = channels.requests.clone();
    let current = state.read().clone();
    let running = current.phase == Phase::Running;
    let (pill, pill_class) = match (&current.phase, current.accepting) {
        (Phase::Starting, _) => ("Starting", "pill"),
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

    rsx! {
        style { {cheerflow_theme::CSS} }
        style { {STYLE} }
        main {
            header {
                h1 { "Cheerflow" }
                span { class: pill_class, "{pill}" }
            }
            match &current.phase {
                Phase::Starting => rsx! {
                    p { class: "muted", "Opening your wallet and publishing your cheer link…" }
                },
                Phase::Stopped(Some(error)) => rsx! {
                    p { class: "error", role: "alert", "The service stopped: {error}" }
                },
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
                        disabled: !running,
                        onclick: { let requests = requests.clone(); move |_| { let _ = requests.send(Request::Accept); } },
                        "Accept cheers"
                    }
                }
            }
            if !current.notices.is_empty() {
                ul { class: "notices", role: "status",
                    for notice in current.notices.iter() {
                        li { "{notice}" }
                    }
                }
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
                    div { class: "balance", "{group(balance.spendable)} sats" }
                    if balance.incoming > 0 {
                        div { class: "muted", "{group(balance.incoming)} sats arriving" }
                    }
                }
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
                        }
                    }
                }
            }
        }
    }
}
