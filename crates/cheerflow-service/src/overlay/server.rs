//! The overlay server (`browser-source.md` §2, §5, §8): HTTP and WebSocket
//! on loopback, inside the service's runtime, so it runs headless and while
//! the desktop window is hidden.
//!
//! Paths (every one holding data is under a token):
//! - `/i/<instance>/<token>/`: the OBS URL, a shell page running the
//!   widget's overlay page; `…/ws` its feed.
//! - `/s/<instance>/<settings token>/`: the settings page, in a shell;
//!   `…/ws`, `…/assets` (uploads) and `…/preview/` (the overlay, receiving
//!   test alerts only).
//! - `/w/<widget>/<file>`, `/lib/<file>`: widget and library files, which
//!   hold no data.
//! - `/a/<sha256>`: uploaded assets, addressed by hash.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use bitcoin::hashes::{Hash, sha256};
use cheerflow_proto::currency::Currency;
use nostr::types::Timestamp;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use super::assets;
use super::instances::{Instance, Instances, SaveError, random, same_secret};
use super::store::{AlertState, Show, Shown, Store};
use super::widgets::{self, Manifest, Registry};
use crate::ledger::StreamSession;

/// The feed protocol's version (`browser-source.md` §5.2).
pub const PROTOCOL: u32 = 2;
/// The default port (`browser-source.md` §3.2): fixed, since OBS keeps the
/// URL.
pub const DEFAULT_PORT: u16 = 28420;
/// How long a settings URL works.
pub const SETTINGS_LIFETIME: Duration = Duration::from_secs(60 * 60);
/// The largest message a page may send.
const MAX_MESSAGE: usize = 512 * 1024;
/// The largest asset (`browser-source.md` §4.5).
pub const MAX_ASSET: usize = 25 * 1024 * 1024;
/// How often pages are pinged.
const PING_INTERVAL: Duration = Duration::from_secs(20);
/// How often unused assets are looked for.
const ASSET_SWEEP: Duration = Duration::from_secs(60 * 60);

const SHELL_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; \
                         frame-src 'self'; img-src 'self'";
/// The CSP of widget files. `SELF` stands for `'self'` and our own host
/// named explicitly: widgets run with an opaque origin, and whether `'self'`
/// alone matches there isn't tested in OBS yet (browser-source.md §11, Q22).
const WIDGET_CSP: &str = "default-src 'none'; script-src SELF; style-src SELF 'unsafe-inline'; \
                          img-src SELF data: blob:; media-src SELF blob:; font-src SELF; \
                          connect-src SELF; frame-src SELF; form-action 'none'";

/// What the overlay server is started with.
#[derive(Debug, Clone)]
pub struct Config {
    /// Where assets and installed widgets live, under `overlay/`.
    pub datadir: PathBuf,
    /// The ledger file.
    pub ledger: PathBuf,
    pub port: u16,
    /// Nothing alerts once its request is older than this, in seconds
    /// (`browser-source.md` §5.4.1): pages get it, and the shown record and
    /// the streamer's shows are kept this long.
    pub alert_age: u64,
}

/// What the service tells the overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Status {
    pub accepting: bool,
    /// The open stream session, if any (`stream-sessions-proposal.md` §5).
    pub session: Option<StreamSession>,
}

/// How many past sessions a `sessions` request can ask for.
const MAX_SESSIONS: u32 = 100;

/// The streamer's own settings that widgets need: sent to every page in
/// `hello` and again, as a `streamer` message, when they change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Streamer {
    /// The streamer's currency, if set: what "my currency" means.
    pub currency: Option<Currency>,
}

/// What the overlay tells the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// OBS started or stopped streaming, as an overlay page saw it.
    Streaming { started: bool, instance: String },
    /// A task failed; it goes on.
    Failed(String),
}

/// A running overlay server.
#[derive(Clone)]
pub struct Overlay {
    shared: Arc<Shared>,
    pub addr: SocketAddr,
}

struct Shared {
    config: Config,
    instances: Instances,
    widgets: Registry,
    store: Mutex<Store>,
    hubs: Mutex<HashMap<String, mpsc::Sender<ToHub>>>,
    /// Settings tokens: instance and when the token stops working.
    settings_tokens: Mutex<HashMap<String, (String, Instant)>>,
    feed: watch::Receiver<i64>,
    status: watch::Receiver<Status>,
    streamer: watch::Receiver<Streamer>,
    events: mpsc::Sender<Event>,
    next_page: Mutex<u64>,
    hosts: [String; 2],
}

impl Overlay {
    /// Binds `127.0.0.1:<port>` and starts serving. `feed` carries the
    /// newest feed position; `status` whether the service accepts cheers;
    /// `streamer` the streamer's settings widgets need.
    pub async fn start(
        config: Config,
        feed: watch::Receiver<i64>,
        status: watch::Receiver<Status>,
        streamer: watch::Receiver<Streamer>,
        events: mpsc::Sender<Event>,
    ) -> anyhow::Result<Overlay> {
        let listener = TcpListener::bind(("127.0.0.1", config.port))
            .await
            .with_context(|| {
                format!(
                    "the overlay's port {} is in use; OBS URLs name it, so it isn't changed \
                     on its own",
                    config.port
                )
            })?;
        let addr = listener.local_addr()?;
        let store = Store::open(&config.ledger)?;
        let shared = Arc::new(Shared {
            instances: Instances::new(&config.datadir),
            widgets: Registry::new(&config.datadir),
            store: Mutex::new(store),
            hubs: Mutex::new(HashMap::new()),
            settings_tokens: Mutex::new(HashMap::new()),
            feed,
            status,
            streamer,
            events,
            next_page: Mutex::new(0),
            hosts: [
                format!("127.0.0.1:{}", addr.port()),
                format!("localhost:{}", addr.port()),
            ],
            config,
        });
        // Unused uploads go, now and then (browser-source.md §4.5).
        let datadir = shared.config.datadir.clone();
        let events = shared.events.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(ASSET_SWEEP);
            loop {
                tick.tick().await;
                let datadir = datadir.clone();
                let swept = tokio::task::spawn_blocking(move || {
                    assets::collect(&datadir, assets::GRACE, std::time::SystemTime::now())
                })
                .await;
                if let Ok(Err(error)) = swept {
                    let _ = events
                        .try_send(Event::Failed(format!("deleting unused assets: {error:#}")));
                }
            }
        });
        let app = router(shared.clone());
        let events = shared.events.clone();
        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, app).await {
                let _ = events.try_send(Event::Failed(format!(
                    "the overlay server stopped: {error}"
                )));
            }
        });
        Ok(Overlay { shared, addr })
    }

    /// The OBS URL of `instance`.
    pub fn overlay_url(&self, instance: &Instance) -> String {
        format!(
            "http://127.0.0.1:{}/i/{}/{}/",
            self.addr.port(),
            instance.id,
            instance.token
        )
    }

    /// The OBS URL of `instance` as a link to drag onto OBS
    /// (`browser-source.md` §7.3): OBS makes a browser source named after
    /// the instance, at the widget's `size` if it has one, and drops these
    /// parameters from the URL it saves.
    pub fn drag_url(&self, instance: &Instance, size: Option<(u32, u32)>) -> String {
        drag_url(&self.overlay_url(instance), &instance.name, size)
    }

    /// A new settings URL for `instance`, working for [`SETTINGS_LIFETIME`].
    pub fn settings_url(&self, id: &str) -> anyhow::Result<String> {
        let instance = self.instance(id)?;
        let token = random(16);
        let mut tokens = self.shared.settings_tokens.lock().unwrap();
        let now = Instant::now();
        tokens.retain(|_, (_, until)| *until > now);
        tokens.insert(
            token.clone(),
            (instance.id.clone(), now + SETTINGS_LIFETIME),
        );
        Ok(format!(
            "http://127.0.0.1:{}/s/{}/{token}/",
            self.addr.port(),
            instance.id
        ))
    }

    /// Sends a test alert to `instance`'s pages, previews included.
    pub async fn test_alert(&self, id: &str, sample: Value) -> anyhow::Result<()> {
        let instance = self.instance(id)?;
        let n = self.shared.page_id();
        let command = json!({
            "id": format!("t_{n}"),
            "kind": "test",
            "issued_at": Timestamp::now().as_secs(),
            "cheer": test_cheer(&sample, n),
        });
        self.send(&instance.id, ALERT_PAGES, command_message(command))
            .await
    }

    /// Asks `instance` to show cheer `cheer_id` (`browser-source.md`
    /// §5.4.3): sent to its open pages, and kept for those that open within
    /// the alert age.
    pub async fn show(&self, id: &str, cheer_id: &str) -> anyhow::Result<()> {
        let instance = self.instance(id)?;
        let show =
            self.shared
                .store
                .lock()
                .unwrap()
                .add_show(&instance.id, cheer_id, Timestamp::now())?;
        self.send(&instance.id, &[PageKind::Overlay], show_message(&show))
            .await
    }

    /// Asks every alert instance to show cheer `cheer_id`; returns how many
    /// were asked.
    pub async fn show_everywhere(&self, cheer_id: &str) -> anyhow::Result<usize> {
        let mut asked = 0;
        for instance in self.shared.instances.list()? {
            if self.has_alerts(&instance) {
                self.show(&instance.id, cheer_id).await?;
                asked += 1;
            }
        }
        Ok(asked)
    }

    /// Ends the alert `instance`'s pages are showing now, if any.
    pub async fn skip(&self, id: &str) -> anyhow::Result<()> {
        let instance = self.instance(id)?;
        let command = json!({
            "id": format!("s_{}", self.shared.page_id()),
            "kind": "skip",
            "issued_at": Timestamp::now().as_secs(),
        });
        self.send(&instance.id, ALERT_PAGES, command_message(command))
            .await
    }

    /// Ends the alert every alert instance's pages are showing now, if
    /// any; returns how many were asked. Whether one was showing, the pages
    /// don't say.
    pub async fn skip_everywhere(&self) -> anyhow::Result<usize> {
        let mut asked = 0;
        for instance in self.shared.instances.list()? {
            if self.has_alerts(&instance) {
                self.skip(&instance.id).await?;
                asked += 1;
            }
        }
        Ok(asked)
    }

    /// Pauses or resumes `instance`'s alerts.
    pub async fn pause_alerts(&self, id: &str, paused: bool) -> anyhow::Result<()> {
        let instance = self.instance(id)?;
        self.shared
            .store
            .lock()
            .unwrap()
            .set_paused(&instance.id, paused)?;
        self.send_status(&instance.id).await
    }

    /// Drops everything due for `instance` and not yet started.
    pub async fn clear(&self, id: &str) -> anyhow::Result<()> {
        let instance = self.instance(id)?;
        self.shared
            .store
            .lock()
            .unwrap()
            .clear(&instance.id, Timestamp::now())?;
        self.send_status(&instance.id).await
    }

    /// Each instance, with how many OBS pages have it open.
    pub async fn summary(&self) -> anyhow::Result<Vec<Summary>> {
        let mut summaries = Vec::new();
        for instance in self.shared.instances.list()? {
            let (reply, answer) = tokio::sync::oneshot::channel();
            let _ = self
                .shared
                .hub(&instance.id)
                .send(ToHub::Count(reply))
                .await;
            let pages = answer.await.unwrap_or(0);
            let alerts = self.has_alerts(&instance);
            let state = self
                .shared
                .store
                .lock()
                .unwrap()
                .alert_state(&instance.id)?;
            summaries.push(Summary {
                url: self.overlay_url(&instance),
                instance,
                pages,
                alerts,
                paused: state.paused,
            });
        }
        Ok(summaries)
    }

    fn has_alerts(&self, instance: &Instance) -> bool {
        self.shared
            .widgets
            .manifest(&instance.widget)
            .ok()
            .flatten()
            .is_some_and(|m| m.has_feed("alerts"))
    }

    /// Sends `message` to `instance`'s pages of `kinds`.
    async fn send(&self, instance: &str, kinds: &[PageKind], message: Value) -> anyhow::Result<()> {
        self.shared
            .hub(instance)
            .send(ToHub::Send {
                kinds: kinds.to_vec(),
                message,
            })
            .await
            .ok()
            .context("the instance's hub stopped")
    }

    /// Sends `instance`'s pages its status, after the streamer changed it.
    async fn send_status(&self, instance: &str) -> anyhow::Result<()> {
        let current = *self.shared.status.borrow();
        let state = self.shared.store.lock().unwrap().alert_state(instance)?;
        self.send(
            instance,
            &[PageKind::Overlay, PageKind::Preview, PageKind::Settings],
            status_message(current, Some(state)),
        )
        .await
    }

    fn instance(&self, id: &str) -> anyhow::Result<Instance> {
        self.shared
            .instances
            .get(id)?
            .with_context(|| format!("no overlay instance {id}"))
    }
}

/// An instance's state, for the app.
#[derive(Debug, Clone)]
pub struct Summary {
    pub instance: Instance,
    pub url: String,
    /// OBS pages connected, previews not counted.
    pub pages: usize,
    /// The widget shows alerts.
    pub alerts: bool,
    /// The streamer paused its alerts.
    pub paused: bool,
}

impl Shared {
    /// `id`'s hub, started if it wasn't.
    fn hub(self: &Arc<Self>, id: &str) -> mpsc::Sender<ToHub> {
        let mut hubs = self.hubs.lock().unwrap();
        if let Some(hub) = hubs.get(id).filter(|hub| !hub.is_closed()) {
            return hub.clone();
        }
        let (sender, receiver) = mpsc::channel(64);
        hubs.insert(id.to_owned(), sender.clone());
        tokio::spawn(run_hub(self.clone(), id.to_owned(), receiver));
        sender
    }

    fn page_id(&self) -> u64 {
        let mut next = self.next_page.lock().unwrap();
        *next += 1;
        *next
    }

    /// The instance `id` if `token` is its OBS token.
    fn by_token(&self, id: &str, token: &str) -> Option<Instance> {
        let instance = self.instances.get(id).ok()??;
        same_secret(&instance.token, token).then_some(instance)
    }

    /// The instance `id` if `token` is a live settings token for it.
    fn by_settings_token(&self, id: &str, token: &str) -> Option<Instance> {
        let tokens = self.settings_tokens.lock().unwrap();
        let (instance, until) = tokens
            .iter()
            .find(|(known, _)| same_secret(known, token))
            .map(|(_, entry)| entry)?;
        if instance != id || *until <= Instant::now() {
            return None;
        }
        self.instances.get(id).ok()?
    }

    fn fail(&self, error: impl std::fmt::Display) {
        let _ = self.events.try_send(Event::Failed(error.to_string()));
    }
}

fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/lib/{file}", get(library))
        .route("/w/{widget}/{*path}", get(widget_file))
        .route("/a/{hash}", get(asset))
        .route("/i/{id}/{token}", get(add_slash))
        .route("/i/{id}/{token}/", get(overlay_shell))
        .route("/i/{id}/{token}/ws", get(overlay_socket))
        .route("/s/{id}/{token}", get(add_slash))
        .route("/s/{id}/{token}/", get(settings_shell))
        .route("/s/{id}/{token}/ws", get(settings_socket))
        .route(
            "/s/{id}/{token}/assets",
            post(upload).layer(DefaultBodyLimit::max(MAX_ASSET)),
        )
        .route("/s/{id}/{token}/preview/", get(preview_shell))
        .route("/s/{id}/{token}/preview/ws", get(preview_socket))
        .fallback(|| async { not_found() })
        .layer(middleware::from_fn_with_state(
            shared.clone(),
            check_request,
        ))
        .with_state(shared)
}

/// Every request: the `Host` must be ours (against DNS rebinding); a
/// WebSocket upgrade or a write must come from our own pages
/// (`browser-source.md` §8.1).
async fn check_request(
    State(shared): State<Arc<Shared>>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    if !host.is_some_and(|host| shared.hosts.iter().any(|ours| ours == host)) {
        return (StatusCode::MISDIRECTED_REQUEST, "wrong host").into_response();
    }
    let upgrade = headers.contains_key(header::UPGRADE);
    let write = request.method() != axum::http::Method::GET;
    if upgrade || write {
        let origin = headers.get(header::ORIGIN).and_then(|h| h.to_str().ok());
        let ours = origin.is_some_and(|origin| {
            shared
                .hosts
                .iter()
                .any(|host| origin == format!("http://{host}"))
        });
        if !ours {
            return (StatusCode::FORBIDDEN, "wrong origin").into_response();
        }
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    // The token is in the URL: never send it to another site.
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

async fn add_slash(request: Request) -> Response {
    Redirect::permanent(&format!("{}/", request.uri().path())).into_response()
}

async fn library(State(shared): State<Arc<Shared>>, Path(file): Path<String>) -> Response {
    match widgets::library(&file) {
        Some(file) => static_file(&shared, file.path, file.bytes.to_vec(), &[]),
        None => not_found(),
    }
}

async fn widget_file(
    State(shared): State<Arc<Shared>>,
    Path((widget, path)): Path<(String, String)>,
) -> Response {
    match shared.widgets.file(&widget, &path) {
        Some(served) => static_file(
            &shared,
            &served.path,
            served.bytes.into_owned(),
            &served.remote_origins,
        ),
        None => not_found(),
    }
}

/// A file holding no data: readable from the widget's sandbox (an opaque
/// origin), and confined by the widget CSP, which adds `remote_origins` for
/// images, media and fonts only, never scripts or connections.
fn static_file(shared: &Shared, path: &str, bytes: Vec<u8>, remote_origins: &[String]) -> Response {
    let ours = format!(
        "'self' http://{} http://{}",
        shared.hosts[0], shared.hosts[1]
    );
    let remote = remote_origins.join(" ");
    let mut csp = WIDGET_CSP.replace("SELF", &ours);
    if !remote.is_empty() {
        for directive in ["img-src", "media-src", "font-src"] {
            csp = csp.replace(
                &format!("{directive} {ours}"),
                &format!("{directive} {ours} {remote}"),
            );
        }
    }
    let mut response = Response::new(Body::from(bytes));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(widgets::content_type(path)),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    if let Ok(csp) = HeaderValue::from_str(&csp) {
        headers.insert(header::CONTENT_SECURITY_POLICY, csp);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

/// Which page a shell runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Overlay,
    Settings,
    Preview,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Overlay => "overlay",
            Mode::Settings => "settings",
            Mode::Preview => "preview",
        }
    }
}

async fn overlay_shell(
    State(shared): State<Arc<Shared>>,
    Path((id, token)): Path<(String, String)>,
) -> Response {
    match shared.by_token(&id, &token) {
        Some(instance) => shell(&shared, &instance, Mode::Overlay),
        None => not_found(),
    }
}

async fn settings_shell(
    State(shared): State<Arc<Shared>>,
    Path((id, token)): Path<(String, String)>,
) -> Response {
    match shared.by_settings_token(&id, &token) {
        Some(instance) => shell(&shared, &instance, Mode::Settings),
        None => not_found(),
    }
}

async fn preview_shell(
    State(shared): State<Arc<Shared>>,
    Path((id, token)): Path<(String, String)>,
) -> Response {
    match shared.by_settings_token(&id, &token) {
        Some(instance) => shell(&shared, &instance, Mode::Preview),
        None => not_found(),
    }
}

/// The shell page around a widget page.
fn shell(shared: &Shared, instance: &Instance, mode: Mode) -> Response {
    let Ok(Some(manifest)) = shared.widgets.manifest(&instance.widget) else {
        return (
            StatusCode::NOT_FOUND,
            "this instance's widget isn't installed",
        )
            .into_response();
    };
    let page = match mode {
        Mode::Settings => match &manifest.settings_page {
            Some(page) => page.clone(),
            None => return (StatusCode::NOT_FOUND, "this widget has no settings").into_response(),
        },
        Mode::Overlay | Mode::Preview => manifest.overlay.clone(),
    };
    let config = json!({
        "mode": mode.name(),
        "name": manifest.name,
        "widget_src": format!("/w/{}/{page}", manifest.id),
    });
    // Inside a <script> element: no "<" may close it.
    let config = config.to_string().replace('<', "\\u003c");
    let html = format!(
        "<!doctype html>\n<html><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>Cheerflow</title>\
         <style data-cf>html,body{{margin:0;height:100%;overflow:hidden;background:transparent}}\
         iframe{{position:fixed;inset:0;width:100%;height:100%;border:0;background:transparent}}\
         </style></head><body>\
         <script id=\"cf-config\" type=\"application/json\">{config}</script>\
         <script src=\"/lib/shell.js\"></script></body></html>\n"
    );
    let mut response = Response::new(Body::from(html));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    // The WebSocket is same-origin; old Chromium needs ws: named.
    let csp = format!(
        "{SHELL_CSP}; connect-src 'self' ws://127.0.0.1:* ws://localhost:*{}",
        match mode {
            // The preview is framed by the settings widget, an opaque origin.
            Mode::Preview => "",
            _ => "; frame-ancestors 'self'",
        }
    );
    if let Ok(csp) = HeaderValue::from_str(&csp) {
        headers.insert(header::CONTENT_SECURITY_POLICY, csp);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn overlay_socket(
    State(shared): State<Arc<Shared>>,
    Path((id, token)): Path<(String, String)>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(instance) = shared.by_token(&id, &token) else {
        return not_found();
    };
    socket(shared, instance, Mode::Overlay, None, upgrade)
}

async fn settings_socket(
    State(shared): State<Arc<Shared>>,
    Path((id, token)): Path<(String, String)>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(instance) = shared.by_settings_token(&id, &token) else {
        return not_found();
    };
    let preview = format!("/s/{id}/{token}/preview/");
    socket(shared, instance, Mode::Settings, Some(preview), upgrade)
}

async fn preview_socket(
    State(shared): State<Arc<Shared>>,
    Path((id, token)): Path<(String, String)>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(instance) = shared.by_settings_token(&id, &token) else {
        return not_found();
    };
    socket(shared, instance, Mode::Preview, None, upgrade)
}

fn socket(
    shared: Arc<Shared>,
    instance: Instance,
    mode: Mode,
    preview_url: Option<String>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade
        .max_message_size(MAX_MESSAGE)
        .on_upgrade(move |socket| async move {
            // A page that goes away mid-send ends here; nothing to report.
            let _ = page(shared, instance, mode, preview_url, socket).await;
        })
}

/// One page's connection: sends `hello`, then relays between the page, its
/// instance's hub, the feed and the service's status.
async fn page(
    shared: Arc<Shared>,
    instance: Instance,
    mode: Mode,
    preview_url: Option<String>,
    mut socket: WebSocket,
) -> anyhow::Result<()> {
    let manifest = shared
        .widgets
        .manifest(&instance.widget)?
        .context("no such widget")?;
    let mut status = shared.status.clone();
    let mut feed = shared.feed.clone();
    let mut streamer = shared.streamer.clone();
    let mut hello = json!({
        "type": "hello",
        "protocol": PROTOCOL,
        "instance": { "id": instance.id, "name": instance.name },
        "widget": { "id": manifest.id, "version": manifest.version },
        "settings": instance.settings,
        "revision": instance.revision,
        "preview": mode == Mode::Preview,
        "server_time": Timestamp::now().as_secs(),
        "timezone": timezone(),
        "session": session_value(status.borrow().session),
        "custom_css": instance.custom_css,
        "accepting": status.borrow_and_update().accepting,
        "preview_url": preview_url,
        "alert_age": shared.config.alert_age,
        "streamer": streamer_value(*streamer.borrow_and_update()),
    });
    // A page that shows one-off things gets what it needs to catch up
    // (browser-source.md §5.4.2): the shown record, and for alerts the
    // shows waiting. A settings preview gets test traffic only.
    let alerts = manifest.has_feed("alerts");
    let records = alerts || manifest.has_feed("shown");
    let mut state = None;
    if records && mode == Mode::Overlay {
        let (shown, shows, alert_state) = {
            let store = shared.store.lock().unwrap();
            let now = Timestamp::now();
            let age = shared.config.alert_age;
            (
                store.shown(&instance.id, now, age)?,
                store.shows(&instance.id, now, age)?,
                store.alert_state(&instance.id)?,
            )
        };
        let shown: serde_json::Map<String, Value> = shown
            .into_iter()
            .map(|s| (s.key, json!({ "seq": s.seq, "at": s.at, "cheer": s.cheer })))
            .collect();
        hello["shown"] = Value::Object(shown);
        if alerts {
            hello["commands"] = shows
                .iter()
                .map(|show| show_message(show)["command"].clone())
                .collect();
            state = Some(alert_state);
        }
    }
    send(&mut socket, &hello).await?;
    let current = *status.borrow();
    send(&mut socket, &status_message(current, state)).await?;

    let id = shared.page_id();
    let (to_page, mut from_hub) = mpsc::channel::<Value>(64);
    let hub = shared.hub(&instance.id);
    let kind = match mode {
        Mode::Overlay => PageKind::Overlay,
        Mode::Preview => PageKind::Preview,
        Mode::Settings => PageKind::Settings,
    };
    hub.send(ToHub::Connect {
        page: id,
        kind,
        sender: to_page,
    })
    .await
    .ok()
    .context("the instance's hub stopped")?;

    // The cheers feed, once the page subscribes: the last position sent.
    let mut cursor: Option<i64> = None;
    let mut ping = tokio::time::interval(PING_INTERVAL);
    let result = loop {
        tokio::select! {
            message = socket.recv() => {
                let Some(Ok(message)) = message else { break Ok(()) };
                let text = match message {
                    Message::Text(text) => text,
                    Message::Close(_) => break Ok(()),
                    _ => continue,
                };
                let Ok(message) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                let reply = handle(&shared, &instance, &manifest, mode, &hub, &message, &mut cursor).await;
                if let Some(reply) = reply {
                    send(&mut socket, &reply).await?;
                }
                // History right after subscribing.
                if message["type"] == "subscribe" {
                    feed.borrow_and_update();
                }
            }
            Some(message) = from_hub.recv() => send(&mut socket, &message).await?,
            Ok(()) = feed.changed(), if cursor.is_some() => {
                let page = shared.store.lock().unwrap().feed(cursor, None, super::store::MAX_PAGE);
                match page {
                    Ok(page) => {
                        for (cheer, seq) in page.cheers.into_iter().zip(page.positions) {
                            cursor = Some(seq.max(cursor.unwrap_or(0)));
                            send(&mut socket, &json!({ "type": "cheer", "cheer": cheer, "cursor": cursor })).await?;
                        }
                    }
                    Err(error) => shared.fail(error),
                }
            }
            Ok(()) = status.changed(), if manifest.has_feed("status") || mode == Mode::Settings => {
                let current = *status.borrow_and_update();
                let state = if alerts && mode == Mode::Overlay {
                    shared.store.lock().unwrap().alert_state(&instance.id).ok()
                } else {
                    None
                };
                send(&mut socket, &status_message(current, state)).await?;
            }
            Ok(()) = streamer.changed() => {
                let value = streamer_value(*streamer.borrow_and_update());
                send(&mut socket, &json!({ "type": "streamer", "streamer": value })).await?;
            }
            _ = ping.tick() => {
                socket.send(Message::Ping(Bytes::new())).await?;
            }
        }
    };
    let _ = hub.send(ToHub::Disconnect { page: id }).await;
    result
}

/// Handles a message from a page; returns the reply, if any.
#[allow(clippy::too_many_arguments)]
async fn handle(
    shared: &Arc<Shared>,
    instance: &Instance,
    manifest: &Manifest,
    mode: Mode,
    hub: &mpsc::Sender<ToHub>,
    message: &Value,
    cursor: &mut Option<i64>,
) -> Option<Value> {
    let request = message.get("request").cloned().unwrap_or(Value::Null);
    match message["type"].as_str()? {
        // What an OBS page started showing (browser-source.md §5.4.2).
        "shown"
            if mode == Mode::Overlay
                && (manifest.has_feed("alerts") || manifest.has_feed("shown")) =>
        {
            let shown = (|| {
                Some(Shown {
                    key: message["key"].as_str()?.to_owned(),
                    seq: message["seq"].as_i64()?,
                    at: message["at"].as_u64()?,
                    cheer: message["cheer"].as_str().map(str::to_owned),
                })
            })();
            let recorded = match shown {
                Some(shown) => shared
                    .store
                    .lock()
                    .unwrap()
                    .record_shown(&instance.id, &shown),
                None => Err(anyhow::anyhow!("a shown message needs key, seq and at")),
            };
            recorded.err().map(
                |error| json!({ "type": "error", "code": "shown", "message": error.to_string() }),
            )
        }
        "subscribe" if manifest.has_feed("cheers") || mode == Mode::Settings => {
            let after = message["cursor"]
                .as_str()
                .and_then(|c| c.parse().ok())
                .or_else(|| message["cursor"].as_i64());
            let since = message["since"].as_u64();
            let limit = message["limit"].as_u64().unwrap_or(1000) as u32;
            let read = shared.store.lock().unwrap().feed(after, since, limit);
            match read {
                Ok(read) => {
                    *cursor = Some(read.cursor);
                    Some(json!({
                        "type": "cheers",
                        "cheers": read.cheers,
                        "cursor": read.cursor,
                        "more": read.more,
                    }))
                }
                Err(error) => {
                    shared.fail(&error);
                    Some(json!({ "type": "error", "code": "feed", "message": error.to_string() }))
                }
            }
        }
        // Past and current stream sessions, newest first, so a "this
        // stream" period works between streams (§5.5).
        "sessions" if manifest.has_feed("cheers") || mode == Mode::Settings => {
            let limit = message["limit"]
                .as_u64()
                .map_or(1, |limit| limit.clamp(1, u64::from(MAX_SESSIONS)) as u32);
            let read = shared.store.lock().unwrap().sessions(limit);
            match read {
                Ok(sessions) => {
                    let sessions: Vec<Value> = sessions
                        .iter()
                        .map(|session| {
                            json!({
                                "id": session.id,
                                "started_at": session.started_at,
                                "ended_at": session.ended_at,
                            })
                        })
                        .collect();
                    Some(json!({ "type": "sessions", "request": request, "sessions": sessions }))
                }
                Err(error) => {
                    shared.fail(&error);
                    Some(
                        json!({ "type": "error", "request": request, "code": "sessions", "message": error.to_string() }),
                    )
                }
            }
        }
        "save" if mode == Mode::Settings => {
            let settings = message["settings"].clone();
            let revision = message["revision"].as_u64().unwrap_or(0);
            match shared.instances.save_settings(
                &instance.id,
                settings.clone(),
                revision,
                Some(&manifest.version),
            ) {
                Ok(Ok(saved)) => {
                    let _ = hub
                        .send(ToHub::Broadcast(json!({
                            "type": "settings",
                            "settings": saved.settings,
                            "revision": saved.revision,
                        })))
                        .await;
                    Some(json!({ "type": "saved", "request": request, "revision": saved.revision }))
                }
                Ok(Err(SaveError::Conflict { revision })) => Some(json!({
                    "type": "error", "request": request, "code": "conflict",
                    "error": format!("saved elsewhere meanwhile (revision {revision}); reload"),
                })),
                Ok(Err(SaveError::Invalid(why))) => Some(json!({
                    "type": "error", "request": request, "code": "invalid", "error": why,
                })),
                Err(error) => Some(
                    json!({ "type": "error", "request": request, "code": "failed", "error": error.to_string() }),
                ),
            }
        }
        "test_alert" if mode == Mode::Settings => {
            let sample = message["sample"].clone();
            let n = shared.page_id();
            let command = json!({
                "id": format!("t_{n}"),
                "kind": "test",
                "issued_at": Timestamp::now().as_secs(),
                "cheer": test_cheer(&sample, n),
            });
            let _ = hub
                .send(ToHub::Send {
                    kinds: ALERT_PAGES.to_vec(),
                    message: command_message(command),
                })
                .await;
            Some(json!({ "type": "test_sent", "request": request }))
        }
        "visibility" => None,
        "obs" => {
            let started = match message["event"].as_str() {
                Some("obsStreamingStarted") => true,
                Some("obsStreamingStopped") => false,
                _ => return None,
            };
            let _ = shared.events.try_send(Event::Streaming {
                started,
                instance: instance.id.clone(),
            });
            None
        }
        _ => Some(
            json!({ "type": "error", "code": "unknown", "message": "unknown or not allowed here" }),
        ),
    }
}

async fn send(socket: &mut WebSocket, message: &Value) -> anyhow::Result<()> {
    socket
        .send(Message::Text(message.to_string().into()))
        .await
        .context("sending to a page")
}

/// The streamer's time zone, IANA, if the system says.
fn timezone() -> Option<String> {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim_start_matches(':');
        if !tz.is_empty() && !tz.starts_with('/') {
            return Some(tz.to_owned());
        }
    }
    if let Ok(text) = std::fs::read_to_string("/etc/timezone") {
        let tz = text.trim();
        if !tz.is_empty() {
            return Some(tz.to_owned());
        }
    }
    let target = std::fs::read_link("/etc/localtime").ok()?;
    let target = target.to_string_lossy();
    target.split_once("zoneinfo/").map(|(_, tz)| tz.to_owned())
}

async fn asset(State(shared): State<Arc<Shared>>, Path(hash): Path<String>) -> Response {
    if hash.len() != 64 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return not_found();
    }
    let path = assets_dir(&shared).join(&hash);
    let Ok(bytes) = tokio::fs::read(&path).await else {
        return not_found();
    };
    let Some(content_type) = sniff(&bytes) else {
        return not_found();
    };
    let mut response = Response::new(Body::from(bytes));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    response
}

async fn upload(
    State(shared): State<Arc<Shared>>,
    Path((id, token)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    if shared.by_settings_token(&id, &token).is_none() {
        return not_found();
    }
    if sniff(&body).is_none() {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            axum::Json(json!({ "error": "not an image, sound, video or font this overlay takes" })),
        )
            .into_response();
    }
    let hash = sha256::Hash::hash(&body).to_string();
    let dir = assets_dir(&shared);
    let stored = async {
        tokio::fs::create_dir_all(&dir).await?;
        let path = dir.join(&hash);
        if tokio::fs::try_exists(&path).await? {
            return Ok::<_, std::io::Error>(());
        }
        let temporary = dir.join(format!("{hash}.tmp"));
        tokio::fs::write(&temporary, &body).await?;
        tokio::fs::rename(&temporary, &path).await
    }
    .await;
    match stored {
        Ok(()) => axum::Json(json!({ "asset": format!("asset:{hash}") })).into_response(),
        Err(error) => {
            shared.fail(format!("storing an asset: {error}"));
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({ "error": "couldn't store it" })),
            )
                .into_response()
        }
    }
}

fn assets_dir(shared: &Shared) -> PathBuf {
    assets::dir(&shared.config.datadir)
}

/// The type of an asset, by its content (`browser-source.md` §4.5); `None`
/// for anything not allowed, SVG included (it can carry script).
/// `url` with OBS's drop parameters: `layer-name` and, with `size`,
/// `layer-width` and `layer-height`. Never `layer-css`.
pub fn drag_url(url: &str, name: &str, size: Option<(u32, u32)>) -> String {
    let separator = if url.contains('?') { '&' } else { '?' };
    let mut dragged = format!("{url}{separator}layer-name={}", query_encode(name));
    if let Some((width, height)) = size {
        dragged.push_str(&format!("&layer-width={width}&layer-height={height}"));
    }
    dragged
}

/// `text` percent-encoded for a query value: everything but RFC 3986's
/// unreserved characters.
fn query_encode(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

pub fn sniff(bytes: &[u8]) -> Option<&'static str> {
    let starts = |prefix: &[u8]| bytes.starts_with(prefix);
    let at = |offset: usize, tag: &[u8]| bytes.get(offset..offset + tag.len()) == Some(tag);
    Some(if starts(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if starts(b"GIF87a") || starts(b"GIF89a") {
        "image/gif"
    } else if starts(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if starts(b"RIFF") && at(8, b"WEBP") {
        "image/webp"
    } else if starts(b"RIFF") && at(8, b"WAVE") {
        "audio/wav"
    } else if starts(b"OggS") {
        "audio/ogg"
    } else if starts(b"ID3") || (bytes.len() > 1 && bytes[0] == 0xff && bytes[1] & 0xe0 == 0xe0) {
        "audio/mpeg"
    } else if starts(b"\x1a\x45\xdf\xa3") {
        "video/webm"
    } else if at(4, b"ftyp") {
        "video/mp4"
    } else if starts(b"wOF2") {
        "font/woff2"
    } else {
        return None;
    })
}

/// What a page is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageKind {
    /// An OBS page (or the OBS URL in a browser).
    Overlay,
    /// A preview in a settings page: gets test alerts only.
    Preview,
    /// A settings page: gets broadcasts.
    Settings,
}

/// The pages that show alerts: tests and skips go to them.
const ALERT_PAGES: &[PageKind] = &[PageKind::Overlay, PageKind::Preview];

/// What an instance's hub is told.
enum ToHub {
    Connect {
        page: u64,
        kind: PageKind,
        sender: mpsc::Sender<Value>,
    },
    Disconnect {
        page: u64,
    },
    /// A message for the pages of these kinds.
    Send {
        kinds: Vec<PageKind>,
        message: Value,
    },
    Broadcast(Value),
    Count(tokio::sync::oneshot::Sender<usize>),
}

/// An instance's hub: its open pages, so the streamer's commands and saved
/// settings reach them. Pages decide what to show (`browser-source.md`
/// §5.4).
async fn run_hub(shared: Arc<Shared>, id: String, mut receiver: mpsc::Receiver<ToHub>) {
    let mut pages: HashMap<u64, (PageKind, mpsc::Sender<Value>)> = HashMap::new();
    // Checked now and then, so a removed instance's hub stops.
    let mut tick = tokio::time::interval(Duration::from_secs(15));
    loop {
        tokio::select! {
            message = receiver.recv() => {
                let Some(message) = message else { break };
                match message {
                    ToHub::Connect { page, kind, sender } => {
                        pages.insert(page, (kind, sender));
                    }
                    ToHub::Disconnect { page } => {
                        pages.remove(&page);
                    }
                    ToHub::Send { kinds, message } => {
                        for (kind, sender) in pages.values() {
                            if kinds.contains(kind) {
                                let _ = sender.try_send(message.clone());
                            }
                        }
                    }
                    ToHub::Broadcast(message) => {
                        for (_, sender) in pages.values() {
                            let _ = sender.try_send(message.clone());
                        }
                    }
                    ToHub::Count(reply) => {
                        let _ = reply.send(pages.values().filter(|(kind, _)| *kind == PageKind::Overlay).count());
                    }
                }
            }
            _ = tick.tick() => {
                match shared.instances.get(&id) {
                    Ok(Some(_)) => {}
                    // Removed: stop.
                    Ok(None) => break,
                    Err(error) => shared.fail(error),
                }
            }
        }
    }
    shared.hubs.lock().unwrap().remove(&id);
}

/// A `status` message (`browser-source.md` §5.2); `alerts` for an alert
/// page.
/// The streamer's settings as pages get them: the currency with its
/// decimal places, or null.
fn streamer_value(streamer: Streamer) -> Value {
    let currency = streamer.currency.map(
        |currency| json!({ "code": currency.code(), "places": crate::delivery::places(currency) }),
    );
    json!({ "currency": currency })
}

fn status_message(status: Status, alerts: Option<AlertState>) -> Value {
    let mut message = json!({
        "type": "status",
        "server_time": Timestamp::now().as_secs(),
        "accepting": status.accepting,
        "session": session_value(status.session),
    });
    if let Some(alerts) = alerts {
        message["alerts"] = json!({ "paused": alerts.paused, "cleared_at": alerts.cleared_at });
    }
    message
}

/// The open session for `hello` and `status`: `{ id, started_at }`, or
/// null between streams.
fn session_value(session: Option<StreamSession>) -> Value {
    match session {
        Some(session) => json!({ "id": session.id, "started_at": session.started_at }),
        None => Value::Null,
    }
}

fn command_message(command: Value) -> Value {
    json!({ "type": "command", "command": command })
}

/// A show command (`browser-source.md` §5.4.3).
fn show_message(show: &Show) -> Value {
    command_message(json!({
        "id": format!("k_{}", show.id),
        "seq": show.id,
        "kind": "show",
        "issued_at": show.issued_at,
        "cheer": show.cheer,
    }))
}

/// A cheer for a test alert, from what the settings page or the app chose,
/// with plausible values for the rest: paid in full, just now.
fn test_cheer(sample: &Value, n: u64) -> Value {
    let text = |name: &str, default: &str| -> Value {
        match sample.get(name) {
            Some(Value::String(s)) => Value::String(s.clone()),
            Some(Value::Null) => Value::Null,
            _ => Value::String(default.to_owned()),
        }
    };
    let sats = sample.get("sats").and_then(Value::as_u64).unwrap_or(5_000);
    let now = Timestamp::now().as_secs();
    let local = sample
        .get("local")
        .cloned()
        .unwrap_or(json!({ "value": "5.00", "currency": "USD" }));
    let credited = json!({ "value": "5.00", "currency": "USD" });
    json!({
        "id": format!("test_{n}"),
        "version": 1,
        "requested_at": now,
        "expires_at": now + 660,
        "name": text("name", "Satoshi"),
        "message": text("message", "This is a test cheer."),
        "donor": "test",
        "requested": { "value": "5.00", "currency": "USD" },
        "invoiced_sats": sats,
        "min_sats": 0,
        "payments": [{
            "seq": 0, "at": now, "method": "lightning", "sats": sats, "counted": true,
            "credited": credited, "local": local,
        }],
        "sats": sats,
        "credited": credited,
        "local": local,
        "test": true,
    })
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use bitcoin::Network;
    use bitcoin::bip32::Fingerprint;
    use nostr::key::PublicKey;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use super::*;
    use crate::ledger::{Identity, Ledger};

    #[test]
    fn drag_urls_carry_obs_layer_parameters() {
        assert_eq!(
            drag_url(
                "http://127.0.0.1:28420/i/a/b/",
                "Alert box (2)",
                Some((800, 600))
            ),
            "http://127.0.0.1:28420/i/a/b/?layer-name=Alert%20box%20%282%29&layer-width=800&layer-height=600"
        );
        assert_eq!(
            drag_url("http://x/?v=1", "Café", None),
            "http://x/?v=1&layer-name=Caf%C3%A9"
        );
    }

    struct Fixture {
        dir: PathBuf,
        overlay: Overlay,
        instance: Instance,
        feed: watch::Sender<i64>,
        status: watch::Sender<Status>,
        streamer: watch::Sender<Streamer>,
        // Kept open, so the server can report.
        _events: mpsc::Receiver<Event>,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn identity() -> Identity {
        Identity {
            network: Network::Regtest,
            bark_fingerprint: Fingerprint::from_str("0a1b2c3d").unwrap(),
            service_pubkey: PublicKey::from_hex(
                "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
            )
            .unwrap(),
        }
    }

    async fn fixture(name: &str) -> Fixture {
        let dir =
            std::env::temp_dir().join(format!("cheerflow-overlay-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ledger = dir.join("cheerflow.sqlite3");
        drop(Ledger::open(&ledger, &identity()).unwrap());
        let manifest = widgets::manifest("cheerflow.alert").unwrap().unwrap();
        let instance = Instances::new(&dir)
            .create("cheerflow.alert", "Alerts", manifest.defaults)
            .unwrap();
        let (feed, feed_receiver) = watch::channel(0);
        let (status, status_receiver) = watch::channel(Status::default());
        let (streamer, streamer_receiver) = watch::channel(Streamer::default());
        let (event_sender, events) = mpsc::channel(16);
        let config = Config {
            datadir: dir.clone(),
            ledger,
            port: 0,
            alert_age: 3600,
        };
        let overlay = Overlay::start(
            config,
            feed_receiver,
            status_receiver,
            streamer_receiver,
            event_sender,
        )
        .await
        .unwrap();
        Fixture {
            dir,
            overlay,
            instance,
            feed,
            status,
            streamer,
            _events: events,
        }
    }

    impl Fixture {
        fn host(&self) -> String {
            format!("127.0.0.1:{}", self.overlay.addr.port())
        }

        fn path(&self) -> String {
            format!("/i/{}/{}/", self.instance.id, self.instance.token)
        }

        /// Writes version `version` of cheer `id` to the feed, as the
        /// service would, at position `seq`, and says so.
        fn add_cheer(&self, seq: i64, id: &str, version: u64, name: &str) {
            let conn = rusqlite::Connection::open(self.dir.join("cheerflow.sqlite3")).unwrap();
            conn.pragma_update(None, "foreign_keys", false).unwrap();
            let now = Timestamp::now().as_secs();
            let cheer = json!({
                "id": id, "version": version, "name": name, "requested_at": now,
                "expires_at": now + 660, "invoiced_sats": 1000, "min_sats": 0,
                "payments": [{ "seq": seq, "at": now, "sats": 1000, "counted": true }],
                "sats": 1000,
            });
            conn.execute(
                "INSERT INTO overlay_cheers (seq, request_id, cheer_id, version, last_credit,
                                             expired, last_paid_at, cheer, written_at)
                 VALUES (?1, ?2, ?2, ?3, ?1, 0, ?4, ?5, ?4)",
                params![seq, id, version, now, cheer.to_string()],
            )
            .unwrap();
            self.feed.send_replace(seq);
        }
    }

    use rusqlite::params;

    /// A raw HTTP GET; returns the status line and headers, and the body.
    async fn get(addr: SocketAddr, host: &str, path: &str) -> (String, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let response = String::from_utf8_lossy(&response).into_owned();
        let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
        (head.to_lowercase(), body.to_owned())
    }

    /// A minimal WebSocket client: enough for these tests, with no
    /// dependency.
    struct Client {
        stream: TcpStream,
        buffer: Vec<u8>,
    }

    impl Client {
        async fn connect(
            addr: SocketAddr,
            host: &str,
            path: &str,
            origin: &str,
        ) -> Result<Client, String> {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let request = format!(
                "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
                 Origin: {origin}\r\n\r\n"
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut byte = [0u8; 1];
                if stream.read(&mut byte).await.unwrap() == 0 {
                    break;
                }
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            if !head.starts_with("HTTP/1.1 101") {
                return Err(head.lines().next().unwrap_or("").to_owned());
            }
            Ok(Client {
                stream,
                buffer: Vec::new(),
            })
        }

        async fn send(&mut self, message: &Value) {
            let payload = message.to_string().into_bytes();
            let mut frame = vec![0x81u8];
            match payload.len() {
                n if n < 126 => frame.push(0x80 | n as u8),
                n => {
                    frame.push(0x80 | 126);
                    frame.extend_from_slice(&(n as u16).to_be_bytes());
                }
            }
            let mask = [1u8, 2, 3, 4];
            frame.extend_from_slice(&mask);
            frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
            self.stream.write_all(&frame).await.unwrap();
        }

        /// The next text message, skipping pings.
        async fn recv(&mut self) -> Value {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some((opcode, payload, used)) = parse(&self.buffer) {
                        self.buffer.drain(..used);
                        if opcode == 1 {
                            return serde_json::from_slice(&payload).unwrap();
                        }
                        continue;
                    }
                    let mut chunk = [0u8; 4096];
                    let n = self.stream.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "closed");
                    self.buffer.extend_from_slice(&chunk[..n]);
                }
            })
            .await
            .expect("no message in time")
        }

        /// The next message of `kind`, skipping others.
        async fn recv_type(&mut self, kind: &str) -> Value {
            loop {
                let message = self.recv().await;
                if message["type"] == kind {
                    return message;
                }
            }
        }
    }

    /// One unmasked frame: opcode, payload and bytes used.
    fn parse(buffer: &[u8]) -> Option<(u8, Vec<u8>, usize)> {
        if buffer.len() < 2 {
            return None;
        }
        let opcode = buffer[0] & 0x0f;
        let (len, start) = match buffer[1] & 0x7f {
            126 => (
                u16::from_be_bytes(buffer.get(2..4)?.try_into().ok()?) as usize,
                4,
            ),
            127 => (
                u64::from_be_bytes(buffer.get(2..10)?.try_into().ok()?) as usize,
                10,
            ),
            n => (n as usize, 2),
        };
        let payload = buffer.get(start..start + len)?.to_vec();
        Some((opcode, payload, start + len))
    }

    #[tokio::test]
    async fn serves_the_shell_only_to_its_token_and_host() {
        let f = fixture("http").await;
        let (head, body) = get(f.overlay.addr, &f.host(), &f.path()).await;
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert!(body.contains("cf-config") && body.contains("/w/cheerflow.alert/overlay.html"));
        assert!(body.contains(r#""name":"Alert box""#), "{body}");
        assert!(head.contains("content-security-policy: default-src 'none'"));
        assert!(head.contains("referrer-policy: no-referrer"));

        let wrong = format!("/i/{}/{}/", f.instance.id, "0".repeat(32));
        assert!(
            get(f.overlay.addr, &f.host(), &wrong)
                .await
                .0
                .starts_with("http/1.1 404")
        );
        // DNS rebinding: someone else's name for our address.
        let (head, _) = get(
            f.overlay.addr,
            &format!("evil.example:{}", f.overlay.addr.port()),
            &f.path(),
        )
        .await;
        assert!(head.starts_with("http/1.1 421"), "{head}");

        let (head, body) = get(f.overlay.addr, &f.host(), "/lib/cheerflow-widget.js").await;
        assert!(head.contains("access-control-allow-origin: *"));
        assert!(body.contains("Cheerflow"));
        let (head, _) = get(
            f.overlay.addr,
            &f.host(),
            "/w/cheerflow.alert/../widget.json",
        )
        .await;
        assert!(!head.starts_with("http/1.1 200"));
    }

    #[tokio::test]
    async fn an_installed_widget_may_load_media_only_from_its_origins() {
        let f = fixture("installed").await;
        let source = f.dir.join("source");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join("widget.json"),
            r#"{"id": "example.mine", "name": "Mine", "version": "1", "overlay": "o.html",
                "feeds": ["alerts"], "remote_origins": ["https://media.example.com"]}"#,
        )
        .unwrap();
        std::fs::write(source.join("o.html"), "<p>mine</p>").unwrap();
        Registry::new(&f.dir).install(&source).unwrap();
        let (head, body) = get(f.overlay.addr, &f.host(), "/w/example.mine/o.html").await;
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert_eq!(body, "<p>mine</p>");
        let csp = head
            .lines()
            .find_map(|line| line.strip_prefix("content-security-policy: "))
            .unwrap();
        let ours = format!(
            "'self' http://{} http://localhost:{}",
            f.host(),
            f.overlay.addr.port()
        );
        assert!(
            csp.contains(&format!("img-src {ours} https://media.example.com")),
            "{csp}"
        );
        assert!(csp.contains(&format!("script-src {ours};")), "{csp}");
        assert!(csp.contains(&format!("connect-src {ours};")), "{csp}");
        assert!(csp.contains("form-action 'none'"), "{csp}");
    }

    #[tokio::test]
    async fn refuses_sockets_from_other_origins() {
        let f = fixture("origin").await;
        let path = format!("{}ws", f.path());
        let refused =
            Client::connect(f.overlay.addr, &f.host(), &path, "https://evil.example").await;
        assert!(refused.err().unwrap().contains("403"));
        let origin = format!("http://{}", f.host());
        assert!(
            Client::connect(f.overlay.addr, &f.host(), &path, &origin)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn an_alert_page_records_what_it_showed_and_catches_up_from_it() {
        let f = fixture("shown").await;
        let origin = format!("http://{}", f.host());
        let path = format!("{}ws", f.path());
        let mut page = Client::connect(f.overlay.addr, &f.host(), &path, &origin)
            .await
            .unwrap();
        let hello = page.recv_type("hello").await;
        assert_eq!(hello["alert_age"], 3600);
        assert_eq!(hello["shown"], json!({}));
        assert_eq!(hello["commands"], json!([]));
        let status = page.recv_type("status").await;
        assert_eq!(
            status["alerts"],
            json!({ "paused": false, "cleared_at": null })
        );
        assert!(status["server_time"].as_u64().is_some());

        // It starts showing a cheer's alert.
        let at = Timestamp::now().as_secs();
        page.send(
            &json!({ "type": "shown", "key": "r_a/alert", "seq": 7, "at": at, "cheer": "r_a" }),
        )
        .await;
        // A bad one is refused.
        page.send(&json!({ "type": "shown", "key": "r_a/alert" }))
            .await;
        assert_eq!(page.recv_type("error").await["code"], "shown");
        drop(page);

        // A reload gets the record, to catch up from.
        let mut page = Client::connect(f.overlay.addr, &f.host(), &path, &origin)
            .await
            .unwrap();
        let hello = page.recv_type("hello").await;
        assert_eq!(
            hello["shown"],
            json!({ "r_a/alert": { "seq": 7, "at": at, "cheer": "r_a" } })
        );

        // A settings preview records nothing.
        let url = f.overlay.settings_url(&f.instance.id).unwrap();
        let settings = url.split_once(&f.host()).unwrap().1.to_owned();
        let mut preview = Client::connect(
            f.overlay.addr,
            &f.host(),
            &format!("{settings}preview/ws"),
            &origin,
        )
        .await
        .unwrap();
        let hello = preview.recv_type("hello").await;
        assert!(hello.get("shown").is_none());
        preview
            .send(&json!({ "type": "shown", "key": "r_b/alert", "seq": 8, "at": at }))
            .await;
        assert_eq!(preview.recv_type("error").await["code"], "unknown");
    }

    #[tokio::test]
    async fn the_streamers_commands_reach_alert_pages() {
        let f = fixture("commands").await;
        f.add_cheer(1, "r_a", 1, "first");
        let origin = format!("http://{}", f.host());
        let path = format!("{}ws", f.path());
        let mut page = Client::connect(f.overlay.addr, &f.host(), &path, &origin)
            .await
            .unwrap();
        page.recv_type("hello").await;

        // Show: live, and kept for pages that open later.
        f.overlay.show(&f.instance.id, "r_a").await.unwrap();
        let show = page.recv_type("command").await["command"].clone();
        assert_eq!(
            (&show["kind"], &show["cheer"]["name"]),
            (&json!("show"), &json!("first"))
        );
        assert!(show["id"].as_str().unwrap().starts_with("k_"));
        assert!(show["seq"].as_i64().is_some());
        assert!(f.overlay.show(&f.instance.id, "r_nope").await.is_err());
        let mut later = Client::connect(f.overlay.addr, &f.host(), &path, &origin)
            .await
            .unwrap();
        let hello = later.recv_type("hello").await;
        assert_eq!(hello["commands"], json!([show]));
        drop(later);

        // Test and skip: live only.
        f.overlay
            .test_alert(&f.instance.id, json!({ "name": "Tester" }))
            .await
            .unwrap();
        let test = page.recv_type("command").await["command"].clone();
        assert_eq!(
            (
                &test["kind"],
                &test["cheer"]["name"],
                &test["cheer"]["test"]
            ),
            (&json!("test"), &json!("Tester"), &json!(true))
        );
        f.overlay.skip(&f.instance.id).await.unwrap();
        assert_eq!(page.recv_type("command").await["command"]["kind"], "skip");
        assert_eq!(f.overlay.skip_everywhere().await.unwrap(), 1);
        assert_eq!(page.recv_type("command").await["command"]["kind"], "skip");

        // Pause and clear are state, in status.
        f.overlay.pause_alerts(&f.instance.id, true).await.unwrap();
        let status = page.recv_type("status").await;
        assert_eq!(status["alerts"]["paused"], true);
        f.overlay.clear(&f.instance.id).await.unwrap();
        let status = page.recv_type("status").await;
        assert!(status["alerts"]["cleared_at"].as_u64().is_some());
        let mut later = Client::connect(f.overlay.addr, &f.host(), &path, &origin)
            .await
            .unwrap();
        let hello = later.recv_type("hello").await;
        assert_eq!(hello["commands"], json!([]), "cleared");
        assert_eq!(later.recv_type("status").await["alerts"]["paused"], true);
        let summary = f.overlay.summary().await.unwrap();
        assert!(summary[0].paused && summary[0].alerts);

        // Accepting reaches pages of widgets with the status feed.
        f.status.send_replace(Status {
            accepting: true,
            session: None,
        });
        assert_eq!(page.recv_type("status").await["accepting"], true);
    }

    /// The open session reaches pages in `hello` and `status`, and past
    /// ones are listed on request (stream-sessions-proposal.md §5).
    #[tokio::test]
    async fn pages_hear_of_stream_sessions() {
        use crate::ledger::SessionBy;

        let f = fixture("sessions").await;
        let ledger = Ledger::open(&f.dir.join("cheerflow.sqlite3"), &identity()).unwrap();
        let first = ledger
            .start_session(Timestamp::from_secs(1_000), SessionBy::Obs)
            .unwrap();
        f.status.send_replace(Status {
            accepting: true,
            session: Some(first),
        });

        let manifest = widgets::manifest("cheerflow.leaderboard").unwrap().unwrap();
        let board = Instances::new(&f.dir)
            .create("cheerflow.leaderboard", "Board", manifest.defaults)
            .unwrap();
        let origin = format!("http://{}", f.host());
        let path = format!("/i/{}/{}/ws", board.id, board.token);
        let mut page = Client::connect(f.overlay.addr, &f.host(), &path, &origin)
            .await
            .unwrap();
        let current = json!({ "id": first.id, "started_at": 1_000 });
        assert_eq!(page.recv_type("hello").await["session"], current);
        assert_eq!(page.recv_type("status").await["session"], current);

        // Ended: status says so, and the list has its end.
        ledger
            .end_session(Timestamp::from_secs(4_600), SessionBy::Obs)
            .unwrap();
        f.status.send_replace(Status {
            accepting: true,
            session: None,
        });
        assert_eq!(page.recv_type("status").await["session"], Value::Null);
        page.send(&json!({ "type": "sessions", "request": 7, "limit": 5 }))
            .await;
        let listed = page.recv_type("sessions").await;
        assert_eq!(listed["request"], 7);
        assert_eq!(
            listed["sessions"],
            json!([{ "id": first.id, "started_at": 1_000, "ended_at": 4_600 }])
        );

        // Newest first; one unless asked for more.
        let second = ledger
            .start_session(Timestamp::from_secs(9_000), SessionBy::App)
            .unwrap();
        page.send(&json!({ "type": "sessions" })).await;
        assert_eq!(
            page.recv_type("sessions").await["sessions"],
            json!([{ "id": second.id, "started_at": 9_000, "ended_at": null }])
        );
    }

    #[tokio::test]
    async fn every_page_gets_the_streamers_currency() {
        let f = fixture("streamer").await;
        let manifest = widgets::manifest("cheerflow.goal").unwrap().unwrap();
        let goal = Instances::new(&f.dir)
            .create("cheerflow.goal", "Goal", manifest.defaults)
            .unwrap();
        let origin = format!("http://{}", f.host());
        let path = format!("/i/{}/{}/ws", goal.id, goal.token);
        let mut page = Client::connect(f.overlay.addr, &f.host(), &path, &origin)
            .await
            .unwrap();
        let hello = page.recv_type("hello").await;
        assert_eq!(hello["streamer"], json!({ "currency": null }));
        // Without the status feed, it still hears of a change.
        let usd = json!({ "currency": { "code": "USD", "places": 2 } });
        f.streamer.send_replace(Streamer {
            currency: Currency::from_code("USD"),
        });
        assert_eq!(page.recv_type("streamer").await["streamer"], usd);
        let mut later = Client::connect(f.overlay.addr, &f.host(), &path, &origin)
            .await
            .unwrap();
        assert_eq!(later.recv_type("hello").await["streamer"], usd);
        f.streamer.send_replace(Streamer {
            currency: Currency::from_code("JPY"),
        });
        let jpy = later.recv_type("streamer").await;
        assert_eq!(jpy["streamer"]["currency"]["places"], 0);
    }

    #[tokio::test]
    async fn a_cheers_widget_gets_history_then_live_cheers() {
        let f = fixture("cheers").await;
        let manifest = widgets::manifest("cheerflow.recent").unwrap().unwrap();
        let recent = Instances::new(&f.dir)
            .create("cheerflow.recent", "Recent", manifest.defaults)
            .unwrap();
        f.add_cheer(1, "r_old", 1, "old");
        f.add_cheer(2, "r_new", 1, "new");
        // A newer version of the first: history has it, once.
        f.add_cheer(3, "r_old", 2, "old");
        let origin = format!("http://{}", f.host());
        let path = format!("/i/{}/{}/ws", recent.id, recent.token);
        let mut page = Client::connect(f.overlay.addr, &f.host(), &path, &origin)
            .await
            .unwrap();
        page.recv_type("hello").await;
        page.send(&json!({ "type": "subscribe", "since": 0, "cursor": null, "limit": 1000 }))
            .await;
        let history = page.recv_type("cheers").await;
        let names: Vec<(&Value, &Value)> = history["cheers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (&c["name"], &c["version"]))
            .collect();
        assert_eq!(
            names,
            [(&json!("new"), &json!(1)), (&json!("old"), &json!(2))]
        );
        assert_eq!(
            (&history["cursor"], &history["more"]),
            (&json!(3), &json!(false))
        );
        f.add_cheer(4, "r_new", 2, "new");
        let live = page.recv_type("cheer").await;
        assert_eq!(
            (&live["cheer"]["version"], &live["cursor"]),
            (&json!(2), &json!(4))
        );

        // The alert box reads cheers too: it applies the rules itself.
        let mut alerts = Client::connect(
            f.overlay.addr,
            &f.host(),
            &format!("{}ws", f.path()),
            &origin,
        )
        .await
        .unwrap();
        alerts.recv_type("hello").await;
        alerts
            .send(&json!({ "type": "subscribe", "since": 0 }))
            .await;
        assert_eq!(
            alerts.recv_type("cheers").await["cheers"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn a_settings_page_saves_and_overlays_hear_it() {
        let f = fixture("settings").await;
        let origin = format!("http://{}", f.host());
        let mut overlay = Client::connect(
            f.overlay.addr,
            &f.host(),
            &format!("{}ws", f.path()),
            &origin,
        )
        .await
        .unwrap();
        overlay.recv_type("hello").await;

        let url = f.overlay.settings_url(&f.instance.id).unwrap();
        let path = url.split_once(&f.host()).unwrap().1.to_owned();
        let (head, body) = get(f.overlay.addr, &f.host(), &path).await;
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert!(body.contains("/w/cheerflow.alert/settings.html"));
        let mut settings =
            Client::connect(f.overlay.addr, &f.host(), &format!("{path}ws"), &origin)
                .await
                .unwrap();
        let hello = settings.recv_type("hello").await;
        assert_eq!(hello["preview_url"], format!("{path}preview/"));

        settings
            .send(&json!({ "type": "save", "request": 1, "revision": 0, "settings": { "duration": 3 } }))
            .await;
        let saved = settings.recv_type("saved").await;
        assert_eq!(
            (&saved["request"], &saved["revision"]),
            (&json!(1), &json!(1))
        );
        let heard = overlay.recv_type("settings").await;
        assert_eq!(heard["settings"]["duration"], 3);

        settings
            .send(&json!({ "type": "save", "request": 2, "revision": 0, "settings": {} }))
            .await;
        let refused = settings.recv_type("error").await;
        assert_eq!(
            (&refused["request"], &refused["code"]),
            (&json!(2), &json!("conflict"))
        );

        // The OBS token isn't a settings token.
        let wrong = format!("/s/{}/{}/", f.instance.id, f.instance.token);
        assert!(
            get(f.overlay.addr, &f.host(), &wrong)
                .await
                .0
                .starts_with("http/1.1 404")
        );
    }

    #[test]
    fn sniffs_allowed_types_only() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(sniff(b"GIF89a..."), Some("image/gif"));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff(b"ID3\x04"), Some("audio/mpeg"));
        assert_eq!(sniff(b"OggS\0"), Some("audio/ogg"));
        assert_eq!(sniff(b"<svg xmlns=\"http://www.w3.org/2000/svg\">"), None);
        assert_eq!(sniff(b"<html>"), None);
        assert_eq!(sniff(b""), None);
    }
}
