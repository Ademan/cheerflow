//! The Streamlabs sink (`cheerflow-wallet.md` §3.10): the streamer's own
//! Streamlabs app, connected with the authorization-code flow over a
//! localhost redirect (§3.10.1, option 1), posting with `POST /donations`
//! and looking for an uncertain post with `GET /donations` (§3.10.2).
//!
//! Streamlabs specifics stay here, behind [`Sink`]: other sinks (a local
//! overlay) implement the same trait.
//!
//! Unverified until Phase 0 (`open_threads.md`): the `created_at` format
//! `POST` takes (sent as Unix seconds, as `GET` returns it), whether `GET`
//! returns it as sent, the v2.0 authorize URL, refreshing at the v2.0 token
//! endpoint, and whether tokens expire at all.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::sink::{Post, PostError, Sink};

pub const API: &str = "https://streamlabs.com/api/v2.0";
/// What the app asks for: posting donations, and reading them back.
pub const SCOPES: &str = "donations.create donations.read";
/// The redirect URI's path: `http://localhost:<port>/streamlabs`.
pub const REDIRECT_PATH: &str = "/streamlabs";
/// The account file, next to the wallet's.
pub const ACCOUNT_FILE: &str = "streamlabs.json";
/// How long one call to Streamlabs gets.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// How many donations one `GET /donations` page asks for.
const PAGE: u32 = 100;
/// How far back a lookup reads: pages, and donations created this long
/// before the one sought.
const MAX_PAGES: u32 = 10;
const LOOKBACK: u64 = 60 * 60;

/// The streamer's Streamlabs app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credentials {
    pub client_id: String,
    pub client_secret: String,
    /// As registered with the app, e.g. `http://localhost:8435/streamlabs`.
    pub redirect_uri: String,
}

/// A token from Streamlabs' `/token`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub access: String,
    pub refresh: Option<String>,
}

/// What connecting leaves on disk: the app and its token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub credentials: Credentials,
    pub token: Token,
}

impl Account {
    pub fn to_json(&self) -> String {
        json!({
            "client_id": self.credentials.client_id,
            "client_secret": self.credentials.client_secret,
            "redirect_uri": self.credentials.redirect_uri,
            "access_token": self.token.access,
            "refresh_token": self.token.refresh,
        })
        .to_string()
    }

    pub fn from_json(text: &str) -> anyhow::Result<Account> {
        let value: Value = serde_json::from_str(text)?;
        let field = |name: &str| -> anyhow::Result<String> {
            Ok(value
                .get(name)
                .and_then(Value::as_str)
                .with_context(|| format!("no {name}"))?
                .to_owned())
        };
        Ok(Account {
            credentials: Credentials {
                client_id: field("client_id")?,
                client_secret: field("client_secret")?,
                redirect_uri: field("redirect_uri")?,
            },
            token: Token {
                access: field("access_token")?,
                refresh: value
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            },
        })
    }

    /// Reads the account in `datadir`, if Streamlabs was connected.
    pub fn load(datadir: &Path) -> anyhow::Result<Option<Account>> {
        let path = datadir.join(ACCOUNT_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => Account::from_json(&text)
                .with_context(|| format!("reading {}", path.display()))
                .map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Writes the account, readable only by its owner (on Windows, with its
    /// folder's permissions), replacing any earlier one at once.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        use std::io::Write;

        let temporary = path.with_extension("json.new");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary)?;
        file.write_all(self.to_json().as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    }
}

/// Where the streamer approves the app.
pub fn authorize_url(credentials: &Credentials, state: &str) -> String {
    let mut url = reqwest::Url::parse(&format!("{API}/authorize")).expect("a URL");
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &credentials.client_id)
        .append_pair("redirect_uri", &credentials.redirect_uri)
        .append_pair("scope", SCOPES)
        .append_pair("state", state);
    url.into()
}

/// One call to Streamlabs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub get: bool,
    pub url: String,
    pub query: Vec<(String, String)>,
    pub bearer: Option<String>,
    pub json: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: String,
}

/// Why a call has no response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendError {
    /// It never reached Streamlabs (no connection).
    NotSent(String),
    /// It may have (a timeout, a dropped connection).
    Unknown(String),
}

/// Sends calls: [`Http`] outside tests.
pub trait Transport {
    fn send(&self, request: Request) -> impl Future<Output = Result<Response, SendError>> + Send;
}

/// [`Transport`] over `reqwest`.
#[derive(Clone, Debug)]
pub struct Http {
    client: reqwest::Client,
}

impl Http {
    pub fn new() -> anyhow::Result<Http> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("cheerflow/", env!("CARGO_PKG_VERSION")))
            .timeout(TIMEOUT)
            .build()?;
        Ok(Http { client })
    }
}

impl Transport for Http {
    async fn send(&self, request: Request) -> Result<Response, SendError> {
        let mut builder = if request.get {
            self.client.get(&request.url)
        } else {
            self.client.post(&request.url)
        };
        builder = builder
            .query(&request.query)
            .header("X-Requested-With", "XMLHttpRequest");
        if let Some(bearer) = &request.bearer {
            builder = builder.bearer_auth(bearer);
        }
        if let Some(json) = request.json {
            builder = builder
                .header("Content-Type", "application/json")
                .body(json);
        }
        let classify = |error: reqwest::Error| {
            if error.is_connect() || error.is_builder() {
                SendError::NotSent(error.to_string())
            } else {
                SendError::Unknown(error.to_string())
            }
        };
        let response = builder.send().await.map_err(classify)?;
        let status = response.status().as_u16();
        let body = response.text().await.map_err(classify)?;
        Ok(Response { status, body })
    }
}

/// Exchanges the code from the redirect for a token.
pub async fn exchange_code(
    transport: &impl Transport,
    credentials: &Credentials,
    code: &str,
) -> anyhow::Result<Token> {
    let body = json!({
        "grant_type": "authorization_code",
        "client_id": credentials.client_id,
        "client_secret": credentials.client_secret,
        "redirect_uri": credentials.redirect_uri,
        "code": code,
    });
    token_call(transport, body).await
}

async fn token_call(transport: &impl Transport, body: Value) -> anyhow::Result<Token> {
    let response = transport
        .send(Request {
            get: false,
            url: format!("{API}/token"),
            query: Vec::new(),
            bearer: None,
            json: Some(body.to_string()),
        })
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    if !(200..300).contains(&response.status) {
        bail!(
            "Streamlabs refused the token request ({}): {}",
            response.status,
            error_message(&response)
        );
    }
    let value: Value = serde_json::from_str(&response.body).context("an unreadable token")?;
    Ok(Token {
        access: value
            .get("access_token")
            .and_then(Value::as_str)
            .context("no access_token")?
            .to_owned(),
        refresh: value
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// The Streamlabs sink.
pub struct Streamlabs<T> {
    transport: T,
    account: Mutex<Account>,
    /// Where a refreshed token is saved; nowhere in tests.
    path: Option<PathBuf>,
}

impl<T: Transport + Sync> Streamlabs<T> {
    pub fn new(transport: T, account: Account, path: Option<PathBuf>) -> Streamlabs<T> {
        Streamlabs {
            transport,
            account: Mutex::new(account),
            path,
        }
    }

    pub fn account(&self) -> Account {
        self.account.lock().unwrap().clone()
    }

    /// Sends `request` with the access token. On 401 or 403, refreshes the
    /// token once, if there is a refresh token, and sends it again: a
    /// refused call created nothing.
    async fn call(&self, request: impl Fn(String) -> Request) -> Result<Response, PostError> {
        let token = self.account().token;
        let response = self.send(request(token.access.clone())).await?;
        if !matches!(response.status, 401 | 403) {
            return Ok(response);
        }
        let Some(refresh) = token.refresh else {
            return Err(PostError::Unauthorized(error_message(&response)));
        };
        let credentials = self.account().credentials;
        let body = json!({
            "grant_type": "refresh_token",
            "client_id": credentials.client_id,
            "client_secret": credentials.client_secret,
            "redirect_uri": credentials.redirect_uri,
            "refresh_token": refresh,
        });
        let token = token_call(&self.transport, body)
            .await
            .map_err(|error| PostError::Unauthorized(format!("refreshing: {error:#}")))?;
        let account = {
            let mut account = self.account.lock().unwrap();
            account.token = Token {
                access: token.access.clone(),
                // Keep the old refresh token if none came back.
                refresh: token.refresh.or(account.token.refresh.clone()),
            };
            account.clone()
        };
        if let Some(path) = &self.path {
            // The new token works for now even if it can't be saved.
            if let Err(error) = account.save(path) {
                eprintln!("couldn't save the refreshed Streamlabs token: {error:#}");
            }
        }
        let response = self.send(request(token.access)).await?;
        if matches!(response.status, 401 | 403) {
            return Err(PostError::Unauthorized(error_message(&response)));
        }
        Ok(response)
    }

    async fn send(&self, request: Request) -> Result<Response, PostError> {
        self.transport
            .send(request)
            .await
            .map_err(|error| match error {
                SendError::NotSent(error) => PostError::Unavailable(error),
                SendError::Unknown(error) => PostError::Unknown(error),
            })
    }
}

impl<T: Transport + Send + Sync> Sink for Streamlabs<T> {
    fn name(&self) -> &'static str {
        "streamlabs"
    }

    async fn post(&self, post: &Post) -> Result<String, PostError> {
        let body = post_body(post).map_err(|error| PostError::Rejected(error.to_string()))?;
        let response = self
            .call(|access| Request {
                get: false,
                url: format!("{API}/donations"),
                query: Vec::new(),
                bearer: Some(access),
                json: Some(body.clone()),
            })
            .await?;
        classify_post(&response)
    }

    async fn find(&self, post: &Post) -> Result<Option<String>, PostError> {
        let mut before: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let mut query = vec![("limit".to_owned(), PAGE.to_string())];
            if let Some(before) = &before {
                query.push(("before".to_owned(), before.clone()));
            }
            let response = self
                .call(|access| Request {
                    get: true,
                    url: format!("{API}/donations"),
                    query: query.clone(),
                    bearer: Some(access),
                    json: None,
                })
                .await?;
            if !(200..300).contains(&response.status) {
                return Err(match response.status {
                    429 => PostError::Unavailable(error_message(&response)),
                    _ => PostError::Unknown(format!(
                        "listing donations ({}): {}",
                        response.status,
                        error_message(&response)
                    )),
                });
            }
            let listed = parse_donations(&response.body)
                .ok_or_else(|| PostError::Unknown("an unreadable donation list".into()))?;
            if let Some(found) = listed.iter().find(|listed| listed.matches(post)) {
                for field in found.rewritten(post) {
                    eprintln!(
                        "streamlabs: donation {} came back with a different {field} than was posted",
                        found.id
                    );
                }
                return Ok(Some(found.id.clone()));
            }
            // Newest first: stop once past the time it was sent.
            let oldest = listed.iter().map(|listed| listed.created_at).min();
            let horizon = post.created_at.as_secs().saturating_sub(LOOKBACK);
            match (listed.last(), oldest) {
                (Some(last), Some(oldest)) if oldest >= horizon => before = Some(last.id.clone()),
                _ => return Ok(None),
            }
        }
        Ok(None)
    }
}

/// The JSON `POST /donations` takes.
pub fn post_body(post: &Post) -> anyhow::Result<String> {
    let amount = serde_json::Number::from_str(&post.amount)
        .with_context(|| format!("amount {:?} isn't a number", post.amount))?;
    let mut body = json!({
        "name": post.name,
        "identifier": post.identifier,
        "amount": amount,
        "currency": post.currency.code(),
        "created_at": post.created_at.as_secs().to_string(),
        "skip_alert": if post.alert { "no" } else { "yes" },
    });
    if !post.message.is_empty() {
        body["message"] = Value::String(post.message.clone());
    }
    Ok(body.to_string())
}

/// What a `POST /donations` answer means (§3.10.2, "Outcomes of a post").
pub fn classify_post(response: &Response) -> Result<String, PostError> {
    let message = || format!("{}: {}", response.status, error_message(response));
    match response.status {
        200..=299 => {
            let id = serde_json::from_str::<Value>(&response.body)
                .ok()
                .and_then(|value| value.get("donation_id").and_then(id_string));
            id.ok_or_else(|| PostError::Unknown(format!("an unreadable answer: {}", message())))
        }
        401 | 403 => Err(PostError::Unauthorized(message())),
        429 => Err(PostError::Unavailable(message())),
        408 | 500..=599 => Err(PostError::Unknown(message())),
        400..=499 => Err(PostError::Rejected(message())),
        _ => Err(PostError::Unknown(message())),
    }
}

/// A donation as `GET /donations` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub id: String,
    pub created_at: u64,
    pub amount: String,
    pub currency: String,
    pub name: String,
    /// Empty when Streamlabs lists none.
    pub message: String,
}

impl Listed {
    /// The post this donation was created by: the same `created_at`, which
    /// this app keeps distinct among its posts, amount and currency. Free
    /// text (name, message) isn't compared: if Streamlabs rewrote it, a miss
    /// would post the donation twice ([`Listed::rewritten`] reports it).
    pub fn matches(&self, post: &Post) -> bool {
        self.created_at == post.created_at.as_secs()
            && same_amount(&self.amount, &post.amount)
            && self.currency.eq_ignore_ascii_case(post.currency.code())
    }

    /// The free-text fields that differ from what `post` sent, for a warning.
    pub fn rewritten(&self, post: &Post) -> Vec<&'static str> {
        let mut fields = Vec::new();
        if self.name != post.name {
            fields.push("name");
        }
        if self.message != post.message {
            fields.push("message");
        }
        fields
    }
}

/// Reads a `GET /donations` answer: `{"data": [...]}`, with ids, times and
/// amounts as strings or numbers.
pub fn parse_donations(body: &str) -> Option<Vec<Listed>> {
    let value: Value = serde_json::from_str(body).ok()?;
    let mut listed = Vec::new();
    for item in value.get("data")?.as_array()? {
        let text = |name: &str| item.get(name).and_then(id_string);
        listed.push(Listed {
            id: text("donation_id")?,
            created_at: text("created_at")?.parse().ok()?,
            amount: text("amount")?,
            currency: text("currency").unwrap_or_default(),
            name: text("name").unwrap_or_default(),
            message: text("message").unwrap_or_default(),
        });
    }
    Some(listed)
}

/// A string, or a number written as one.
fn id_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// Whether two decimal amounts are equal: `"15.5"` and `"15.50"` are.
fn same_amount(a: &str, b: &str) -> bool {
    fn normal(amount: &str) -> Option<(String, String)> {
        let (integer, fraction) = amount.trim().split_once('.').unwrap_or((amount.trim(), ""));
        let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if !digits(integer) || !digits(fraction) {
            return None;
        }
        let integer = integer.trim_start_matches('0');
        let fraction = fraction.trim_end_matches('0');
        Some((integer.to_owned(), fraction.to_owned()))
    }
    matches!((normal(a), normal(b)), (Some(a), Some(b)) if a == b)
}

/// The `message`, else the `error`, of an error answer, else its body.
fn error_message(response: &Response) -> String {
    let value: Option<Value> = serde_json::from_str(&response.body).ok();
    let field = |name| {
        value
            .as_ref()
            .and_then(|value| value.get(name))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    field("message")
        .or_else(|| field("error"))
        .unwrap_or_else(|| response.body.chars().take(200).collect())
}

/// Waits on `listeners` for the browser to come back to `path` with the
/// code, checking `state`. Other paths get a 404; a wrong state, a 400.
pub async fn wait_for_code(
    listeners: &[TcpListener],
    path: &str,
    state: &str,
) -> anyhow::Result<String> {
    loop {
        let (mut stream, _) = match listeners {
            [one] => one.accept().await?,
            [one, two, ..] => tokio::select! {
                accepted = one.accept() => accepted?,
                accepted = two.accept() => accepted?,
            },
            [] => bail!("nothing to listen on"),
        };
        let target = match read_target(&mut stream).await {
            Ok(target) => target,
            Err(_) => continue,
        };
        let url = reqwest::Url::parse(&format!("http://localhost{target}"));
        let Ok(url) = url else {
            respond(&mut stream, 400, "Bad request.").await;
            continue;
        };
        if url.path() != path {
            respond(&mut stream, 404, "Not found.").await;
            continue;
        }
        let param = |name: &str| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        if param("state").as_deref() != Some(state) {
            respond(&mut stream, 400, "This isn't the request Cheerflow made.").await;
            continue;
        }
        if let Some(error) = param("error") {
            respond(
                &mut stream,
                200,
                "Streamlabs wasn't connected. You can close this tab.",
            )
            .await;
            bail!("Streamlabs refused: {error}");
        }
        if let Some(code) = param("code") {
            respond(
                &mut stream,
                200,
                "Streamlabs is connected. You can close this tab.",
            )
            .await;
            return Ok(code);
        }
        respond(&mut stream, 400, "No code.").await;
    }
}

/// The request target of an HTTP request's first line.
async fn read_target(stream: &mut TcpStream) -> anyhow::Result<String> {
    let mut buffer = Vec::new();
    let mut chunk = [0; 1024];
    while !buffer.windows(4).any(|w| w == b"\r\n\r\n") {
        let read = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk)).await??;
        if read == 0 || buffer.len() > 16 * 1024 {
            bail!("an incomplete request");
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let text = String::from_utf8_lossy(&buffer);
    let mut words = text.lines().next().unwrap_or_default().split(' ');
    match (words.next(), words.next()) {
        (Some("GET"), Some(target)) => Ok(target.to_owned()),
        _ => bail!("not a GET"),
    }
}

async fn respond(stream: &mut TcpStream, status: u16, text: &str) {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        _ => "Bad Request",
    };
    let body = format!("<!doctype html><title>Cheerflow</title><p>{text}</p>");
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use cheerflow_proto::currency::Currency;
    use nostr::types::Timestamp;

    use super::*;

    /// Answers calls from a script, recording them.
    #[derive(Default)]
    struct Scripted {
        answers: Mutex<Vec<Result<Response, SendError>>>,
        sent: Mutex<Vec<Request>>,
    }

    impl Scripted {
        fn new(answers: Vec<Result<Response, SendError>>) -> Scripted {
            Scripted {
                answers: Mutex::new(answers),
                sent: Mutex::default(),
            }
        }

        fn sent(&self) -> Vec<Request> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl Transport for &Scripted {
        async fn send(&self, request: Request) -> Result<Response, SendError> {
            self.sent.lock().unwrap().push(request);
            self.answers.lock().unwrap().remove(0)
        }
    }

    fn ok(status: u16, body: &str) -> Result<Response, SendError> {
        Ok(Response {
            status,
            body: body.to_owned(),
        })
    }

    fn account(refresh: Option<&str>) -> Account {
        Account {
            credentials: Credentials {
                client_id: "id".into(),
                client_secret: "secret".into(),
                redirect_uri: "http://localhost:8435/streamlabs".into(),
            },
            token: Token {
                access: "old".into(),
                refresh: refresh.map(str::to_owned),
            },
        }
    }

    fn post() -> Post {
        Post {
            name: "Alice".into(),
            message: "hi".into(),
            identifier: "abc".into(),
            amount: "5.00".into(),
            currency: Currency::from_code("USD").unwrap(),
            created_at: Timestamp::from_secs(1_800_000_000),
            alert: false,
        }
    }

    #[test]
    fn the_body_has_a_numeric_amount_and_skips_the_alert() {
        let body: Value = serde_json::from_str(&post_body(&post()).unwrap()).unwrap();
        assert_eq!(body["amount"], json!(5.0));
        assert_eq!(body["currency"], "USD");
        assert_eq!(body["created_at"], "1800000000");
        assert_eq!(body["skip_alert"], "yes");
        assert_eq!(body["message"], "hi");

        let quiet = Post {
            message: String::new(),
            alert: true,
            ..post()
        };
        let body: Value = serde_json::from_str(&post_body(&quiet).unwrap()).unwrap();
        assert_eq!(body["skip_alert"], "no");
        assert!(body.get("message").is_none());
    }

    #[test]
    fn answers_are_classified() {
        let answer = |status, body: &str| {
            classify_post(&Response {
                status,
                body: body.to_owned(),
            })
        };
        assert_eq!(
            answer(200, r#"{"donation_id":1234567}"#),
            Ok("1234567".into())
        );
        assert!(matches!(answer(200, "<html>"), Err(PostError::Unknown(_))));
        assert_eq!(
            answer(
                400,
                r#"{"error":"invalid_request","message":"bad currency"}"#
            ),
            Err(PostError::Rejected("400: bad currency".into()))
        );
        assert!(matches!(answer(401, "{}"), Err(PostError::Unauthorized(_))));
        assert!(matches!(answer(403, "{}"), Err(PostError::Unauthorized(_))));
        assert!(matches!(answer(429, "{}"), Err(PostError::Unavailable(_))));
        assert!(matches!(answer(502, "{}"), Err(PostError::Unknown(_))));
        assert!(matches!(answer(408, "{}"), Err(PostError::Unknown(_))));
    }

    /// The documented example of `GET /donations`.
    #[test]
    fn reads_the_donation_list() {
        let body = r#"{"data":[
            {"donation_id":"80179029","created_at":"1438576556","currency":"USD","amount":"50","name":"Thomas","message":"nice!"},
            {"donation_id":"80179019","created_at":"1438576521","currency":"USD","amount":"15.50","name":"JoeGamer","message":null}
        ]}"#;
        let listed = parse_donations(body).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[1].id, "80179019");
        assert_eq!(listed[1].created_at, 1_438_576_521);
        let wanted = Post {
            amount: "15.5".into(),
            created_at: Timestamp::from_secs(1_438_576_521),
            ..post()
        };
        assert!(listed[1].matches(&wanted));
        assert!(!listed[0].matches(&wanted));
        // The name and message don't decide a match, but differences show.
        assert_eq!(listed[1].rewritten(&wanted), vec!["name", "message"]);
        let same = Post {
            name: "JoeGamer".into(),
            message: String::new(),
            ..wanted
        };
        assert!(listed[1].matches(&same) && listed[1].rewritten(&same).is_empty());
        assert!(same_amount("50", "50.00") && same_amount("0.5", ".50"));
        assert!(!same_amount("5", "50") && !same_amount("5", "x"));
    }

    #[tokio::test]
    async fn posts_with_the_token() {
        let transport = Scripted::new(vec![ok(200, r#"{"donation_id":7}"#)]);
        let sink = Streamlabs::new(&transport, account(None), None);
        assert_eq!(sink.post(&post()).await, Ok("7".into()));
        let sent = transport.sent();
        assert_eq!(sent[0].url, "https://streamlabs.com/api/v2.0/donations");
        assert_eq!(sent[0].bearer.as_deref(), Some("old"));
    }

    #[tokio::test]
    async fn a_refused_token_is_refreshed_once_and_the_post_sent_again() {
        let transport = Scripted::new(vec![
            ok(401, r#"{"error":"unauthorized"}"#),
            ok(200, r#"{"access_token":"new","token_type":"Bearer"}"#),
            ok(200, r#"{"donation_id":8}"#),
        ]);
        let sink = Streamlabs::new(&transport, account(Some("refresh")), None);
        assert_eq!(sink.post(&post()).await, Ok("8".into()));
        let sent = transport.sent();
        let refresh: Value = serde_json::from_str(sent[1].json.as_ref().unwrap()).unwrap();
        assert_eq!(refresh["grant_type"], "refresh_token");
        assert_eq!(refresh["refresh_token"], "refresh");
        assert_eq!(sent[2].bearer.as_deref(), Some("new"));
        // The old refresh token is kept when none comes back.
        assert_eq!(sink.account().token.refresh.as_deref(), Some("refresh"));
    }

    #[tokio::test]
    async fn without_a_working_refresh_the_streamer_must_reconnect() {
        let transport = Scripted::new(vec![ok(401, "{}")]);
        let sink = Streamlabs::new(&transport, account(None), None);
        assert!(matches!(
            sink.post(&post()).await,
            Err(PostError::Unauthorized(_))
        ));

        let transport = Scripted::new(vec![ok(401, "{}"), ok(400, r#"{"message":"bad"}"#)]);
        let sink = Streamlabs::new(&transport, account(Some("refresh")), None);
        assert!(matches!(
            sink.post(&post()).await,
            Err(PostError::Unauthorized(_))
        ));
    }

    #[tokio::test]
    async fn no_connection_is_unavailable_and_a_timeout_uncertain() {
        let transport = Scripted::new(vec![
            Err(SendError::NotSent("refused".into())),
            Err(SendError::Unknown("timed out".into())),
        ]);
        let sink = Streamlabs::new(&transport, account(None), None);
        assert!(matches!(
            sink.post(&post()).await,
            Err(PostError::Unavailable(_))
        ));
        assert!(matches!(
            sink.post(&post()).await,
            Err(PostError::Unknown(_))
        ));
    }

    #[tokio::test]
    async fn finds_a_donation_on_a_later_page_and_stops_past_its_time() {
        let at = post().created_at.as_secs();
        let item = |id: u64, created_at: u64, amount: &str| {
            json!({"donation_id": id.to_string(), "created_at": created_at.to_string(),
                   "currency": "USD", "amount": amount, "name": "Alice"})
        };
        let page = |items: Vec<Value>| ok(200, &json!({ "data": items }).to_string());
        let transport = Scripted::new(vec![
            page(vec![item(30, at + 20, "5.00"), item(29, at + 10, "1.00")]),
            page(vec![item(28, at, "5.00")]),
        ]);
        let sink = Streamlabs::new(&transport, account(None), None);
        assert_eq!(sink.find(&post()).await, Ok(Some("28".into())));
        assert_eq!(
            transport.sent()[1].query,
            [
                ("limit".into(), "100".into()),
                ("before".into(), "29".into())
            ]
        );

        // A page reaching an hour before it was sent ends the search.
        let transport = Scripted::new(vec![page(vec![
            item(30, at + 20, "1.00"),
            item(29, at - LOOKBACK - 1, "5.00"),
        ])]);
        let sink = Streamlabs::new(&transport, account(None), None);
        assert_eq!(sink.find(&post()).await, Ok(None));
        assert_eq!(transport.sent().len(), 1);
    }

    #[test]
    fn the_account_round_trips_and_the_authorize_url_asks_for_both_scopes() {
        let account = account(Some("refresh"));
        assert_eq!(Account::from_json(&account.to_json()).unwrap(), account);
        let url = authorize_url(&account.credentials, "xyz");
        assert!(url.starts_with("https://streamlabs.com/api/v2.0/authorize?response_type=code&client_id=id&redirect_uri=http%3A%2F%2Flocalhost%3A8435%2Fstreamlabs&scope=donations.create+donations.read&state=xyz"), "{url}");
    }

    #[tokio::test]
    async fn the_redirect_brings_the_code() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let browser = tokio::spawn(async move {
            let mut answers = Vec::new();
            for target in [
                "/favicon.ico",
                "/streamlabs?code=c&state=wrong",
                "/streamlabs?code=c0de&state=s",
            ] {
                let mut stream = TcpStream::connect(address).await.unwrap();
                stream
                    .write_all(
                        format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes(),
                    )
                    .await
                    .unwrap();
                let mut answer = String::new();
                stream.read_to_string(&mut answer).await.unwrap();
                answers.push(answer.lines().next().unwrap().to_owned());
            }
            answers
        });
        let code = wait_for_code(&[listener], "/streamlabs", "s")
            .await
            .unwrap();
        assert_eq!(code, "c0de");
        assert_eq!(
            browser.await.unwrap(),
            [
                "HTTP/1.1 404 Not Found",
                "HTTP/1.1 400 Bad Request",
                "HTTP/1.1 200 OK"
            ]
        );
    }
}
