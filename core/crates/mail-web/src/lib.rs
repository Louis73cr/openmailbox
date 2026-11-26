//! HTTP bridge for the web build: runs the same `MailCore` the phone runs, one per user, and
//! exposes its methods as JSON RPC. Users come from a trusted reverse-proxy header (Authentik)
//! or from an OIDC access token (`Authorization: Bearer`, the desktop app).

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use futures::Stream;
use mail_ffi::*;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use tower_http::services::{ServeDir, ServeFile};

mod auth;
pub use auth::{OidcConfig, remove_user, set_password, valid_name};

/// Secret sent by the browser to mean "use the password the server keeps".
const STORED_SECRET: &str = "\u{0}stored";

struct UserCore {
    core: Arc<MailCore>,
    events: broadcast::Sender<String>,
    dir: PathBuf,
    secrets: Mutex<HashMap<String, String>>,
}

impl UserCore {
    fn save_secrets(&self) {
        let secrets = self.secrets.lock().unwrap();
        let path = self.dir.join("secrets.json");
        let _ = std::fs::write(&path, serde_json::to_vec(&*secrets).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }

    fn uploads(&self) -> PathBuf {
        self.dir.join("uploads")
    }
}

struct Sink(broadcast::Sender<String>);

impl EventListener for Sink {
    fn on_event(&self, event: CoreEvent) {
        let _ = self.0.send(serde_json::to_string(&event).unwrap());
    }
}

struct App {
    root: PathBuf,
    user_header: String,
    oidc: Option<auth::Oidc>,
    sessions: auth::Sessions,
    single_user: Option<String>,
    access_token: Option<String>,
    users: Mutex<HashMap<String, Arc<UserCore>>>,
}

type Shared = Arc<App>;

fn fail(status: StatusCode, message: impl ToString) -> Response {
    (status, message.to_string()).into_response()
}

impl App {
    fn user(&self, headers: &HeaderMap) -> Result<Arc<UserCore>, Response> {
        if let Some(token) = &self.access_token
            && cookie(headers, TOKEN_COOKIE) != Some(token.as_str())
        {
            return Err(fail(StatusCode::UNAUTHORIZED, "missing access token"));
        }
        let name = self.caller(headers)?;
        if !valid_name(&name) {
            return Err(fail(StatusCode::BAD_REQUEST, "bad user name"));
        }
        let mut users = self.users.lock().unwrap();
        if let Some(user) = users.get(&name) {
            return Ok(user.clone());
        }
        let dir = self.root.join(&name);
        std::fs::create_dir_all(dir.join("mail")).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        let core = MailCore::open(dir.join("mail").to_string_lossy().into_owned())
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        let (events, _) = broadcast::channel(256);
        core.subscribe(Arc::new(Sink(events.clone())));
        // The server keeps syncing (and feeding notifications) whether or not a tab is open.
        core.on_foreground();
        let secrets = std::fs::read(dir.join("secrets.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let user = Arc::new(UserCore { core, events, dir, secrets: Mutex::new(secrets) });
        users.insert(name, user.clone());
        Ok(user)
    }
}

impl App {
    /// Session token (bearer or cookie), then OIDC access token, then the proxy header or single user.
    fn caller(&self, headers: &HeaderMap) -> Result<String, Response> {
        let bearer = bearer(headers);
        if let Some(user) = bearer.or_else(|| cookie(headers, SESSION_COOKIE)).and_then(|token| self.sessions.user(token)) {
            return Ok(user);
        }
        if let Some(token) = bearer {
            return match &self.oidc {
                Some(oidc) => oidc.user(token).map_err(|e| fail(StatusCode::UNAUTHORIZED, e)),
                None => Err(fail(StatusCode::UNAUTHORIZED, "unknown session")),
            };
        }
        headers
            .get(&self.user_header)
            .filter(|_| !self.user_header.is_empty())
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
            .or_else(|| self.single_user.clone())
            .ok_or_else(|| fail(StatusCode::UNAUTHORIZED, "no user"))
    }
}

const SESSION_COOKIE: &str = "omw_session";

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(name)?.strip_prefix('='))
}

#[derive(serde::Deserialize)]
struct Credentials {
    username: String,
    password: String,
}

/// The server's own users: a session token for the desktop (JSON) and the web build (cookie).
async fn login(State(app): State<Shared>, Json(credentials): Json<Credentials>) -> Response {
    let token = {
        let app = app.clone();
        tokio::task::spawn_blocking(move || app.sessions.login(&credentials.username, &credentials.password))
            .await
            .ok()
            .flatten()
    };
    match token {
        Some(token) => (
            [(header::SET_COOKIE, format!("{SESSION_COOKIE}={token}; Path=/; Max-Age=2592000; HttpOnly; Secure; SameSite=Strict"))],
            Json(json!({ "token": token })),
        )
            .into_response(),
        None => {
            // ponytail: a flat delay per failure, real per-IP rate limiting if the server faces the internet a lot.
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            fail(StatusCode::UNAUTHORIZED, "bad credentials")
        }
    }
}

async fn logout(State(app): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(token) = bearer(&headers).or_else(|| cookie(&headers, SESSION_COOKIE)) {
        app.sessions.logout(token);
    }
    ([(header::SET_COOKIE, format!("{SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Strict"))], Json(())).into_response()
}

/// Minimal sign-in page for the web build, shown when the API answers 401.
async fn login_page() -> Response {
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], include_str!("login.html")).into_response()
}

fn arg<T: DeserializeOwned>(args: &mut std::vec::IntoIter<Value>) -> Result<T, Response> {
    serde_json::from_value(args.next().unwrap_or(Value::Null))
        .map_err(|e| fail(StatusCode::BAD_REQUEST, e))
}

fn reply<T: serde::Serialize>(result: Result<T, CoreError>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => (StatusCode::UNPROCESSABLE_ENTITY, Json(error)).into_response(),
    }
}

/// Uploaded files only: a draft must not attach arbitrary files of the server.
fn inside(path: &str, dir: &Path) -> bool {
    let path = Path::new(path);
    path.starts_with(dir) && path.components().all(|c| !matches!(c, Component::ParentDir))
}

async fn rpc(
    State(app): State<Shared>,
    headers: HeaderMap,
    UrlPath(method): UrlPath<String>,
    Json(args): Json<Vec<Value>>,
) -> Response {
    let user = match app.user(&headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    match dispatch(&user, &method, args).await {
        Ok(response) | Err(response) => response,
    }
}

async fn dispatch(user: &UserCore, method: &str, args: Vec<Value>) -> Result<Response, Response> {
    let a = &mut args.into_iter();
    let core = &user.core;
    Ok(match method {
        "discover" => reply(core.discover(arg(a)?).await),
        "addAccount" => {
            let (config, secret): (AccountConfig, String) = (arg(a)?, arg(a)?);
            let result = core.add_account(config, secret.clone()).await;
            if let Ok(account) = &result {
                user.secrets.lock().unwrap().insert(account.id.clone(), secret);
                user.save_secrets();
            }
            reply(result)
        }
        "unlockAccount" => {
            let (id, mut secret): (String, String) = (arg(a)?, arg(a)?);
            if secret == STORED_SECRET {
                match user.secrets.lock().unwrap().get(&id) {
                    Some(stored) => secret = stored.clone(),
                    None => return Err(fail(StatusCode::NOT_FOUND, "no stored secret")),
                }
            }
            core.unlock_account(id, secret);
            reply(Ok(()))
        }
        "updatePassword" => {
            let (id, secret): (String, String) = (arg(a)?, arg(a)?);
            let result = core.update_password(id.clone(), secret.clone()).await;
            if result.is_ok() {
                user.secrets.lock().unwrap().insert(id, secret);
                user.save_secrets();
            }
            reply(result)
        }
        "removeAccount" => {
            let id: String = arg(a)?;
            let result = core.remove_account(id.clone()).await;
            if result.is_ok() {
                user.secrets.lock().unwrap().remove(&id);
                user.save_secrets();
            }
            reply(result)
        }
        "hasSecret" => {
            let id: String = arg(a)?;
            reply::<bool>(Ok(user.secrets.lock().unwrap().contains_key(&id)))
        }
        "listAccounts" => reply(core.list_accounts().await),
        "renameAccount" => reply(core.rename_account(arg(a)?, arg(a)?).await),
        "listMailboxes" => reply(core.list_mailboxes(arg(a)?).await),
        "listThreads" => {
            reply(core.list_threads(arg(a)?, arg(a)?, arg(a)?, arg(a)?, arg(a)?).await)
        }
        "threadEmails" => reply(core.thread_emails(arg(a)?, arg(a)?).await),
        "checkNewMail" => reply(core.check_new_mail(arg(a)?).await),
        "body" => reply(core.body(arg(a)?).await),
        "unsubscribe" => reply(core.unsubscribe(arg(a)?).await),
        "suggestAddresses" => reply(core.suggest_addresses(arg(a)?, arg(a)?).await),
        "search" => reply(core.search(arg(a)?, arg(a)?, arg(a)?).await),
        "setSenderCategory" => reply(core.set_sender_category(arg(a)?, arg(a)?).await),
        "setKeywords" => reply(core.set_keywords(arg(a)?, arg(a)?, arg(a)?).await),
        "setThreadKeywords" => {
            reply(core.set_thread_keywords(arg(a)?, arg(a)?, arg(a)?, arg(a)?).await)
        }
        "moveThread" => reply(core.move_thread(arg(a)?, arg(a)?, arg(a)?, arg(a)?).await),
        "moveEmails" => reply(core.move_emails(arg(a)?, arg(a)?, arg(a)?, arg(a)?).await),
        "send" => {
            let draft: Draft = arg(a)?;
            let uploads = user.uploads();
            if !draft.attachments.iter().all(|file| inside(&file.path, &uploads)) {
                return Err(fail(StatusCode::FORBIDDEN, "attachment outside uploads"));
            }
            let paths: Vec<String> = draft.attachments.iter().map(|f| f.path.clone()).collect();
            let result = core.send(draft).await;
            for path in paths {
                let _ = tokio::fs::remove_file(path).await;
            }
            reply(result)
        }
        "syncNow" => {
            core.sync_now(arg(a)?);
            reply(Ok(()))
        }
        "openMailbox" => reply(core.open_mailbox(arg(a)?).await),
        "loadOlder" => reply(core.load_older(arg(a)?).await),
        "onForeground" => {
            core.on_foreground();
            reply(Ok(()))
        }
        _ => return Err(fail(StatusCode::NOT_FOUND, "unknown method")),
    })
}

async fn events(
    State(app): State<Shared>,
    headers: HeaderMap,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, Response> {
    let user = app.user(&headers)?;
    let stream = BroadcastStream::new(user.events.subscribe())
        .filter_map(|event| event.ok())
        .map(|event| Ok(Event::default().data(event)));
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

async fn attachment(
    State(app): State<Shared>,
    headers: HeaderMap,
    UrlPath((email_id, index)): UrlPath<(String, u32)>,
) -> Response {
    let user = match app.user(&headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let dir = user.dir.join("attachments").join(uuid::Uuid::new_v4().to_string());
    let result = user
        .core
        .save_attachment(email_id, index, dir.to_string_lossy().into_owned())
        .await;
    let response = match result {
        // ponytail: whole file in memory, stream it if huge attachments matter.
        Ok(path) => match tokio::fs::read(&path).await {
            Ok(bytes) => {
                let name = Path::new(&path).file_name().unwrap_or_default().to_string_lossy();
                let disposition = format!(
                    "inline; filename*=UTF-8''{}",
                    name.bytes()
                        .map(|b| if b.is_ascii_alphanumeric() || b".-_".contains(&b) {
                            (b as char).to_string()
                        } else {
                            format!("%{b:02X}")
                        })
                        .collect::<String>()
                );
                (
                    [
                        (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                        (header::CONTENT_DISPOSITION, disposition),
                    ],
                    bytes,
                )
                    .into_response()
            }
            Err(error) => fail(StatusCode::INTERNAL_SERVER_ERROR, error),
        },
        Err(error) => reply::<()>(Err(error)),
    };
    let _ = tokio::fs::remove_dir_all(&dir).await;
    response
}

async fn upload(
    State(app): State<Shared>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let user = match app.user(&headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let name: String = query
        .get("name")
        .map(String::as_str)
        .unwrap_or("file")
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | '\0'))
        .collect();
    let dir = user.uploads().join(uuid::Uuid::new_v4().to_string());
    let path = dir.join(if name.is_empty() || name.starts_with('.') { "file" } else { &name });
    if let Err(error) = tokio::fs::create_dir_all(&dir).await {
        return fail(StatusCode::INTERNAL_SERVER_ERROR, error);
    }
    match tokio::fs::write(&path, &body).await {
        Ok(()) => Json(json!({ "path": path })).into_response(),
        Err(error) => fail(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || (a == 100 && (b & 0xc0) == 64))
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_public(IpAddr::V4(v4)),
            None => {
                let first = v6.segments()[0];
                !(v6.is_loopback() || v6.is_unspecified() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80)
            }
        },
    }
}

const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

/// Fetches a public https image: sender avatars (favicons send no CORS headers) and mail images
/// whose site refuses hotlinking.
/// Every hop of a redirect is checked so the proxy never reaches the local network.
fn fetch_image(mut url: url::Url) -> Option<(String, Vec<u8>)> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(std::time::Duration::from_secs(10)))
        .user_agent("Mozilla/5.0 (compatible; OpenMailbox-web)")
        .build()
        .into();
    for _ in 0..4 {
        if url.scheme() != "https" {
            return None;
        }
        let addresses = (url.host_str()?, url.port_or_known_default()?).to_socket_addrs().ok()?;
        // ponytail: DNS is resolved twice (here and by ureq), a rebinding race remains; pin the IP if it matters.
        if !addresses.into_iter().all(|address| is_public(address.ip())) {
            return None;
        }
        let mut response = agent.get(url.as_str()).call().ok()?;
        if response.status().is_redirection() {
            let location = response.headers().get(header::LOCATION)?.to_str().ok()?;
            url = url.join(location).ok()?;
            continue;
        }
        if !response.status().is_success() {
            return None;
        }
        let kind = response.headers().get(header::CONTENT_TYPE)?.to_str().ok()?.to_owned();
        if !kind.starts_with("image/") {
            return None;
        }
        let bytes = response.body_mut().with_config().limit(MAX_IMAGE_BYTES).read_to_vec().ok()?;
        return (!bytes.is_empty()).then_some((kind, bytes));
    }
    None
}

async fn image(State(app): State<Shared>, headers: HeaderMap, Query(query): Query<HashMap<String, String>>) -> Response {
    if let Err(response) = app.user(&headers) {
        return response;
    }
    let Some(url) = query.get("url").and_then(|url| url::Url::parse(url).ok()) else {
        return fail(StatusCode::BAD_REQUEST, "bad url");
    };
    match tokio::task::spawn_blocking(move || fetch_image(url)).await.ok().flatten() {
        Some((kind, bytes)) => (
            [
                (header::CONTENT_TYPE, kind),
                (header::CACHE_CONTROL, "private, max-age=604800".to_owned()),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
                // SVG logos stay inert even if opened directly.
                (header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'; sandbox".to_owned()),
            ],
            bytes,
        )
            .into_response(),
        None => fail(StatusCode::NOT_FOUND, "no image"),
    }
}

/// How to sign in, so the desktop app needs only the server address.
async fn auth_config(State(app): State<Shared>) -> Response {
    let oidc = app.oidc.as_ref().map(|oidc| json!({ "issuer": oidc.config.issuer, "clientId": oidc.config.client_id }));
    Json(json!({ "password": true, "oidc": oidc })).into_response()
}

pub use axum::Router;

pub async fn serve(listener: tokio::net::TcpListener, router: Router) -> std::io::Result<()> {
    axum::serve(listener, router).await
}

const TOKEN_COOKIE: &str = "omw_token";

/// Desktop app: the window opens this once with the launch token, which becomes an HttpOnly cookie,
/// so other local programs and web pages can't use the local server.
async fn desktop_login(State(app): State<Shared>, Query(query): Query<HashMap<String, String>>) -> Response {
    match (&app.access_token, query.get("token")) {
        (Some(token), Some(given)) if token == given => (
            StatusCode::SEE_OTHER,
            [
                (header::SET_COOKIE, format!("{TOKEN_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict")),
                (header::LOCATION, "/".to_owned()),
            ],
        )
            .into_response(),
        _ => fail(StatusCode::UNAUTHORIZED, "bad token"),
    }
}

pub struct Options {
    pub data_dir: PathBuf,
    pub web_dir: PathBuf,
    /// Reverse-proxy header naming the user (Authentik); empty trusts no header.
    pub user_header: String,
    /// User for every request without that header (local and desktop use).
    pub single_user: Option<String>,
    /// Required as a cookie set by `/desktop-login?token=` when present.
    pub access_token: Option<String>,
    /// Accepts `Authorization: Bearer` access tokens from this provider.
    pub oidc: Option<OidcConfig>,
}

pub fn router(options: Options) -> Router {
    let web = options.web_dir;
    let app = Arc::new(App {
        root: options.data_dir.clone(),
        user_header: options.user_header.to_lowercase(),
        single_user: options.single_user,
        access_token: options.access_token,
        oidc: options.oidc.map(auth::Oidc::new),
        sessions: auth::Sessions::open(&options.data_dir),
        users: Mutex::default(),
    });
    Router::new()
        .route("/api/rpc/{method}", post(rpc))
        .route("/api/events", get(events))
        .route("/api/attachment/{email}/{index}", get(attachment))
        .route("/api/upload", post(upload))
        .route("/api/image", get(image))
        .route("/api/auth-config", get(auth_config))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/login", get(login_page))
        .route("/desktop-login", get(desktop_login))
        .layer(axum::extract::DefaultBodyLimit::max(50 * 1024 * 1024))
        .fallback_service(ServeDir::new(&web).fallback(ServeFile::new(web.join("index.html"))))
        .with_state(app)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format_matches_uniffi_typescript() {
        let event = CoreEvent::SyncState {
            account_id: "1".into(),
            status: SyncStatus::Failed { kind: SyncErrorKind::Auth, message: "x".into() },
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({"tag":"SyncState","inner":{"accountId":"1","status":{"tag":"Failed","inner":{"kind":1,"message":"x"}}}})
        );
        assert_eq!(serde_json::to_value(CoreError::Auth).unwrap(), json!({"tag":"Auth"}));
        let scope: ThreadScope = serde_json::from_value(json!({"tag":"Mailbox","inner":{"mailboxId":"3"}})).unwrap();
        assert!(matches!(scope, ThreadScope::Mailbox { mailbox_id } if mailbox_id == "3"));
        assert!(inside("/data/u/uploads/a/f.pdf", Path::new("/data/u/uploads")));
        assert!(!inside("/data/u/uploads/../secrets.json", Path::new("/data/u/uploads")));
        assert!(!inside("/etc/passwd", Path::new("/data/u/uploads")));
        for private in ["127.0.0.1", "10.1.2.3", "192.168.9.185", "100.64.0.1", "169.254.1.1", "::1", "fd00::1", "::ffff:192.168.1.1"] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
        assert!(is_public("1.1.1.1".parse().unwrap()));
        assert!(fetch_image(url::Url::parse("https://127.0.0.1/x.png").unwrap()).is_none());
        assert!(fetch_image(url::Url::parse("http://example.com/x.png").unwrap()).is_none());
    }

    #[tokio::test]
    async fn every_client_of_a_user_gets_the_events() {
        let root = std::env::temp_dir().join(format!("mail-web-events-{}", uuid::Uuid::new_v4().simple()));
        let app = App {
            root: root.clone(),
            user_header: String::new(),
            single_user: Some("louis".into()),
            access_token: None,
            oidc: None,
            sessions: auth::Sessions::open(&root),
            users: Mutex::default(),
        };
        // Two clients (browser, desktop) of the same user share one core and one event channel.
        let (browser, desktop) = (app.user(&HeaderMap::new()).unwrap(), app.user(&HeaderMap::new()).unwrap());
        let (mut first, mut second) = (browser.events.subscribe(), desktop.events.subscribe());
        Sink(browser.events.clone()).on_event(CoreEvent::MailboxesChanged { mailbox_ids: vec!["7".into()] });
        let expected = r#"{"tag":"MailboxesChanged","inner":{"mailboxIds":["7"]}}"#;
        assert_eq!(first.recv().await.unwrap(), expected);
        assert_eq!(second.recv().await.unwrap(), expected);
        let _ = std::fs::remove_dir_all(root);
    }
}
