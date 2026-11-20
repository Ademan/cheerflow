//! Spike A2: a Dioxus desktop window with Bark running on its own thread and
//! runtime (`bark.rs`), a tray icon with Show and Quit, and a window that
//! hides instead of closing while the tray is there. The page measures its
//! own responsiveness and prints it to stdout every 5 s, so a run without
//! anyone watching still gives numbers.
//!
//! Dioxus runs no tasks (`use_future`, signal updates) while the window can't
//! be seen: it applies each render in a `requestAnimationFrame` callback and
//! waits for that before polling again, and WebKitGTK runs none for a hidden
//! or covered window. Anything that must work then, like the tray's Quit, runs
//! in an event handler instead.
//!
//! Usage: `cheerflow-wallet [--datadir DIR]` (default: as for `cheerflow`).

mod bark;

use std::cell::Cell;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bitcoin::Amount;
use clap::Parser;
use dioxus::desktop::tao::event::{Event, WindowEvent};
use dioxus::desktop::trayicon::menu::{Menu, MenuId, MenuItem};
use dioxus::desktop::trayicon::{TrayIcon, TrayIconBuilder};
use dioxus::desktop::{
    Config, WindowBuilder, WindowCloseBehaviour, use_muda_event_handler,
    use_tray_icon_event_handler, use_wry_event_handler, window,
};
use dioxus::prelude::*;
use qrcode::QrCode;
use qrcode::render::svg;
use tokio::sync::mpsc;

use crate::bark::{Request, Update};

/// The freeze meter's JavaScript half: the longest gap between animation
/// frames in each 5 s window, in milliseconds.
/// 0 means no frames seen. Once the window has been hidden it stays 0, though
/// frames are drawn again: WebKitGTK seems to drop the pending callback, which
/// ends this loop.
const FRAME_GAP_JS: &str = r#"
    let last = performance.now(), max = 0;
    function frame(now) { max = Math.max(max, now - last); last = now; requestAnimationFrame(frame); }
    requestAnimationFrame(frame);
    setInterval(() => { dioxus.send(max); max = 0; }, 5000);
"#;
/// The Rust half: a task on the UI thread that wakes every 50 ms and records
/// how late it woke.
const UI_TICK: Duration = Duration::from_millis(50);

static STARTED: OnceLock<Instant> = OnceLock::new();

/// The window's styles, after the theme (`cheerflow-theme`), whose
/// variables they use.
const STYLE: &str = "
body { margin: 0; font-family: var(--cf-font); background: var(--cf-bg); color: var(--cf-text); line-height: 1.5; }
main { padding: 1.25rem; max-width: 40rem; }
h1 { font-size: 1.4rem; letter-spacing: -.03em; margin: 0; }
h2 { font-size: 1rem; margin: 1.5rem 0 .5rem; }
:focus-visible { outline: 2px solid var(--cf-primary); outline-offset: 2px; }
.muted { color: var(--cf-muted); }
.meter { font-size: .8rem; color: var(--cf-muted); }
.card { background: var(--cf-surface); border: 1px solid var(--cf-border); border-radius: .75rem; padding: 1rem; margin: 1rem 0; }
.label { font-size: .8rem; color: var(--cf-muted); }
.balance { font-size: 1.2rem; font-weight: 700; letter-spacing: -.02em; font-variant-numeric: tabular-nums; }
.controls { display: flex; flex-wrap: wrap; gap: .5rem; margin-top: .75rem; }
input { font: inherit; color: var(--cf-text); background: var(--cf-bg); border: 1px solid var(--cf-border-strong); border-radius: .375rem; padding: .375rem .5rem; width: 9rem; }
button { font: inherit; font-weight: 600; color: var(--cf-text); background: var(--cf-surface); border: 1px solid var(--cf-border-strong); border-radius: .375rem; padding: .375rem .75rem; cursor: pointer; }
button:hover { background: var(--cf-raised); }
button.primary { background: var(--cf-primary); color: var(--cf-on-primary); border-color: transparent; }
button.primary:hover { filter: brightness(1.08); }
.wrap { word-break: break-all; }
/* QR codes stay dark on white, whatever the theme, for scanners. */
.qr { background: #fff; width: 15rem; border-radius: .5rem; overflow: hidden; }
.qr svg { display: block; width: 100%; height: auto; }
.movements { list-style: none; margin: 0; padding: 0; }
.movements li { border-top: 1px solid var(--cf-border); padding: .375rem 0; font-variant-numeric: tabular-nums; }
";

/// Prints a line prefixed with the time since launch.
fn log(line: impl std::fmt::Display) {
    println!("[{:7.2?}] {line}", STARTED.get().map(Instant::elapsed).unwrap_or_default());
}

#[derive(Parser)]
struct Cli {
    /// Wallet directory [default: the platform's data directory, then
    /// cheerflow/signet]
    #[arg(long)]
    datadir: Option<PathBuf>,
}

/// Shared with the UI through Dioxus's context. The update receiver is taken
/// once, by the task that drains it.
#[derive(Clone)]
struct BarkChannels {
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
    let datadir = match cli.datadir {
        Some(datadir) => datadir,
        None => cheerflow_service::wallet::default_datadir()?,
    };
    log(format!("Opening the wallet in {}", datadir.display()));
    let (requests, updates) = bark::start(datadir);
    let channels = BarkChannels {
        requests,
        updates: Arc::new(Mutex::new(Some(updates))),
    };

    // Always hide on close; the close handler in `App` quits instead when
    // there is no tray icon to bring the window back.
    let config = Config::new()
        .with_window(WindowBuilder::new().with_title("Cheerflow wallet"))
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
        .with_tooltip("Cheerflow wallet");
    if let Ok(icon) = dioxus::desktop::default_icon() {
        builder = builder.with_icon(icon);
    }
    let icon = std::panic::catch_unwind(AssertUnwindSafe(|| builder.build()))
        .map_err(|_| anyhow::anyhow!("libappindicator couldn't be loaded"))??;
    Ok(Tray { _icon: icon, show: show.id().clone(), quit: quit.id().clone() })
}

/// Stops Bark's daemon, then exits the process. `launch` never returns, so
/// this is the only orderly way out. Blocks the UI thread while Bark stops;
/// called from event handlers, which run even while Dioxus tasks don't.
fn quit(requests: &mpsc::UnboundedSender<Request>) -> ! {
    log("Quitting: stopping Bark");
    let (done, stopped) = std_mpsc::channel();
    let _ = requests.send(Request::Shutdown(done));
    match stopped.recv_timeout(Duration::from_secs(10)) {
        Ok(took) => log(format!("Bark stopped in {took:.2?}")),
        Err(std_mpsc::RecvTimeoutError::Disconnected) => log("Bark wasn't running"),
        Err(std_mpsc::RecvTimeoutError::Timeout) => {
            log("Bark didn't stop within 10 s; exiting anyway")
        }
    }
    std::process::exit(0);
}

#[component]
fn App() -> Element {
    let channels = use_context::<BarkChannels>();
    let mut status = use_signal(|| "Opening the wallet…".to_owned());
    let mut balance = use_signal(String::new);
    let mut movements = use_signal(Vec::<String>::new);
    let mut invoice = use_signal(|| None::<String>);
    let mut address = use_signal(|| None::<String>);
    let mut meter = use_signal(|| "measuring…".to_owned());
    let mut amount = use_signal(|| "1000sat".to_owned());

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
            log(format!("Tray menu event: {:?}", event.id));
            let Some(tray) = &tray else { return };
            if event.id == tray.show {
                desktop.window.set_visible(true);
                focus_pending.set(true);
            } else if event.id == tray.quit {
                quit(&requests);
            }
        });
        use_tray_icon_event_handler(|event| log(format!("Tray icon event: {event:?}")));
    }
    {
        let (has_tray, requests) = (tray.is_some(), channels.requests.clone());
        use_wry_event_handler(move |event, _| {
            if let Event::WindowEvent { event: WindowEvent::CloseRequested, .. } = event {
                if has_tray {
                    log("Window hidden; Bark keeps running");
                } else {
                    quit(&requests);
                }
            }
        });
    }

    // Updates from the Bark thread.
    let updates = channels.updates.clone();
    use_future(move || {
        let updates = updates.clone();
        async move {
            let mut updates = updates.lock().unwrap().take().expect("update receiver taken twice");
            while let Some(update) = updates.recv().await {
                log(format!("Bark: {update:?}"));
                match update {
                    Update::Opened(took) => status.set(format!("Wallet open ({took:.2?})")),
                    Update::Balance(line) => balance.set(line),
                    Update::Movement(line) => movements.write().insert(0, line),
                    Update::Invoice(text) => invoice.set(Some(text)),
                    Update::Address(text) => address.set(Some(text)),
                    Update::Synced(took) => status.set(format!("Synced in {took:.2?}")),
                    Update::Error(error) => status.set(format!("Error: {error}")),
                }
            }
            status.set("The Bark thread has stopped".to_owned());
        }
    });

    // Freeze meter: frame gaps from the page, and UI-thread tick lateness.
    use_future(move || async move {
        let mut frames = document::eval(FRAME_GAP_JS);
        let mut late_max = Duration::ZERO;
        let mut report = Instant::now();
        loop {
            let before = Instant::now();
            tokio::time::sleep(UI_TICK).await;
            late_max = late_max.max(before.elapsed().saturating_sub(UI_TICK));
            if report.elapsed() >= Duration::from_secs(5) {
                // The page reports every 5 s too; take its latest value if any.
                let gap = match tokio::time::timeout(Duration::from_millis(1), frames.recv::<f64>()).await {
                    Ok(Ok(gap)) if gap == 0.0 => "none (no frames drawn)".to_owned(),
                    Ok(Ok(gap)) => format!("{gap:.0} ms"),
                    _ => "no report (window hidden?)".to_owned(),
                };
                let line = format!("longest frame gap {gap}, UI thread woke up to {late_max:.1?} late");
                log(format!("Meter: {line}"));
                meter.set(line);
                late_max = Duration::ZERO;
                report = Instant::now();
            }
        }
    });

    let requests = channels.requests.clone();
    let send = move |request: Request| {
        let _ = requests.send(request);
    };
    let qr = invoice.read().as_ref().and_then(|text| {
        QrCode::new(text.to_uppercase())
            .ok()
            .map(|code| code.render::<svg::Color>().min_dimensions(240, 240).build())
    });

    rsx! {
        style { {cheerflow_theme::CSS} }
        style { {STYLE} }
        main {
            h1 { "Cheerflow wallet" }
            p { class: "muted", "{status}" }
            p { class: "meter", "Meter: {meter}" }
            section { class: "card",
                div { class: "label", "Balance" }
                div { class: "balance", "{balance}" }
            }
            div { class: "controls",
                input { aria_label: "Amount", value: "{amount}", oninput: move |event| amount.set(event.value()) }
                button {
                    class: "primary",
                    onclick: {
                        let send = send.clone();
                        move |_| match amount.read().parse::<Amount>() {
                            Ok(sats) => send(Request::Invoice(sats)),
                            Err(error) => status.set(format!("Amount: {error}")),
                        }
                    },
                    "New invoice"
                }
                button { onclick: { let send = send.clone(); move |_| send(Request::Address) }, "New Ark address" }
                button { onclick: { let send = send.clone(); move |_| send(Request::Sync) }, "Sync (loads the Bark thread)" }
                button {
                    // Calibrates the meter: this blocks the UI thread itself.
                    onclick: move |_| {
                        log("Blocking the UI thread for 500 ms");
                        std::thread::sleep(Duration::from_millis(500));
                    },
                    "Block UI 500 ms"
                }
            }
            if let Some(text) = address() {
                p { class: "wrap", "Address: {text}" }
            }
            if let Some(text) = invoice() {
                p { class: "wrap", "Invoice: {text}" }
            }
            if let Some(svg) = qr {
                div { class: "qr", dangerous_inner_html: svg }
            }
            h2 { "Movements" }
            ul { class: "movements",
                for line in movements.read().iter() {
                    li { "{line}" }
                }
            }
        }
    }
}
