//! Spike A2: a Dioxus desktop window with Bark running on its own thread and
//! runtime (`bark.rs`), a tray icon with Show and Quit, and a window that
//! hides instead of closing while the tray is there. The page measures its
//! own responsiveness and prints it to stdout every 5 s, so a run without
//! anyone watching still gives numbers.
//!
//! Usage: `cheerflow-wallet [--datadir DIR]` (default: as for `cheerflowd`).

mod bark;

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bitcoin::Amount;
use clap::Parser;
use dioxus::desktop::tao::event::{Event, WindowEvent};
use dioxus::desktop::trayicon::menu::{Menu, MenuId, MenuItem};
use dioxus::desktop::trayicon::{TrayIcon, TrayIconBuilder};
use dioxus::desktop::{
    Config, WindowBuilder, WindowCloseBehaviour, use_tray_menu_event_handler,
    use_wry_event_handler, window,
};
use dioxus::prelude::*;
use qrcode::QrCode;
use qrcode::render::svg;
use tokio::sync::{mpsc, oneshot};

use crate::bark::{Request, Update};

/// The freeze meter's JavaScript half: the longest gap between animation
/// frames in each 5 s window, in milliseconds.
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

/// Prints a line prefixed with the time since launch.
fn log(line: impl std::fmt::Display) {
    println!("[{:7.2?}] {line}", STARTED.get().map(Instant::elapsed).unwrap_or_default());
}

#[derive(Parser)]
struct Cli {
    /// Wallet directory [default: the platform's data directory, then
    /// cheerflowd/signet]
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

/// Fails where the platform has no tray (on Linux, without libappindicator).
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
    Ok(Tray { _icon: builder.build()?, show: show.id().clone(), quit: quit.id().clone() })
}

/// Stops Bark's daemon, then exits the process. `launch` never returns, so
/// this is the only orderly way out.
async fn quit(requests: mpsc::UnboundedSender<Request>) {
    log("Quitting: stopping Bark");
    let (done, stopped) = oneshot::channel();
    let _ = requests.send(Request::Shutdown(done));
    match tokio::time::timeout(Duration::from_secs(10), stopped).await {
        Ok(Ok(took)) => log(format!("Bark stopped in {took:.2?}")),
        _ => log("Bark didn't stop within 10 s; exiting anyway"),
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

    // Quit requests from the tray or the window's close button, run as a task
    // so `quit` can await Bark.
    let (quit_tx, quit_rx) = use_hook(|| {
        let (tx, rx) = mpsc::unbounded_channel::<()>();
        (tx, Rc::new(Mutex::new(Some(rx))))
    });
    {
        let requests = channels.requests.clone();
        use_future(move || {
            let (requests, quit_rx) = (requests.clone(), quit_rx.clone());
            async move {
                let mut quit_rx = quit_rx.lock().unwrap().take().expect("quit receiver taken twice");
                if quit_rx.recv().await.is_some() {
                    quit(requests).await;
                }
            }
        });
    }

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
    {
        let (tray, quit_tx, desktop) = (tray.clone(), quit_tx.clone(), window());
        use_tray_menu_event_handler(move |event| {
            let Some(tray) = &tray else { return };
            if event.id == tray.show {
                desktop.window.set_visible(true);
                desktop.window.set_focus();
            } else if event.id == tray.quit {
                let _ = quit_tx.send(());
            }
        });
    }
    {
        let (has_tray, quit_tx) = (tray.is_some(), quit_tx.clone());
        use_wry_event_handler(move |event, _| {
            if let Event::WindowEvent { event: WindowEvent::CloseRequested, .. } = event {
                if has_tray {
                    log("Window hidden; Bark keeps running");
                } else {
                    let _ = quit_tx.send(());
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
        div { style: "font-family: sans-serif; padding: 1rem;",
            h1 { "Cheerflow wallet" }
            p { "{status}" }
            p { "Balance: {balance}" }
            p { style: "color: gray;", "Meter: {meter}" }
            div {
                input { value: "{amount}", oninput: move |event| amount.set(event.value()) }
                button {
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
                p { style: "word-break: break-all;", "Address: {text}" }
            }
            if let Some(text) = invoice() {
                p { style: "word-break: break-all;", "Invoice: {text}" }
            }
            if let Some(svg) = qr {
                div { dangerous_inner_html: svg }
            }
            h2 { "Movements" }
            ul {
                for line in movements.read().iter() {
                    li { "{line}" }
                }
            }
        }
    }
}
