//! HTTP bridge for the web build: runs the same `MailCore` the phone runs, one per user, and
//! exposes its methods as JSON RPC. Users come from the server's own sessions, an OIDC access
//! token (`Authorization: Bearer`, the desktop app) or a trusted reverse-proxy header (Authentik,
//! Home Assistant ingress). Protocol: PROTOCOL.md at the repository root.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Extension, Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{AppendHeaders, IntoResponse, Response};
use axum::routing::{get, post};
use mail_ffi::device_sync::SyncDevice;
use axum::Json;
use futures::Stream;
use mail_ffi::*;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;

mod auth;
mod front;
mod mcp;
mod secrets;
mod sync;
pub use auth::{
    OidcConfig, Sessions, load_users, oidc_dir, password_matches, proxy_dir, remove_user, secure_url, set_password, valid_name,
    valid_password_user,
};
pub use secrets::rewrap_vault;
use front::ClientIp;
pub use front::{Cidr, parse_proxies, valid_base};

/// Secret sent by the browser to mean "use the password the server keeps".
const STORED_SECRET: &str = "\u{0}stored";

struct UserCore {
    name: String,
    core: Arc<MailCore>,
    events: broadcast::Sender<String>,
    dir: PathBuf,
    /// `None` = locked: the vault is opened at login (password users) or by the server key.
    secrets: Mutex<Option<secrets::Secrets>>,
    plaintext_secrets: bool,
    /// One publication of the accounts to the chain at a time (`publish_accounts`).
    publishing: tokio::sync::Mutex<()>,
}

impl UserCore {
    fn unlocked(&self) -> bool {
        self.secrets.lock().unwrap().is_some()
    }

    fn unlock(&self, how: &mail_crypto::Unlock, reset_on_mismatch: bool) -> Result<(), String> {
        let opened = secrets::Secrets::open(&self.dir, how, reset_on_mismatch, self.plaintext_secrets)?;
        // The server fetches and sends on its own (after a restart too): no client hands it the passwords.
        for (id, secret) in opened.entries() {
            self.core.unlock_account(id.to_owned(), secret.to_owned());
        }
        *self.secrets.lock().unwrap() = Some(opened);
        Ok(())
    }

    /// Drops the vault key and every password it held (zeroized).
    fn lock(&self) {
        *self.secrets.lock().unwrap() = None;
    }

    fn with_secrets<T>(&self, f: impl FnOnce(&mut secrets::Secrets) -> Result<T, String>) -> Result<T, Response> {
        match self.secrets.lock().unwrap().as_mut() {
            Some(secrets) => f(secrets).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e)),
            None => Err(fail(StatusCode::LOCKED, "vault locked")),
        }
    }

    fn uploads(&self) -> PathBuf {
        self.dir.join("uploads")
    }
}

struct Sink(broadcast::Sender<String>);

impl EventListener for Sink {
    fn on_event(&self, event: CoreEvent) {
        // Failures in the server's logs too: no tab may be open to show them.
        match &event {
            CoreEvent::SyncState { account_id, status: mail_ffi::SyncStatus::Failed { message, .. } } => {
                eprintln!("sync failed for account {account_id}: {message}")
            }
            CoreEvent::AuthRequired { account_id } => eprintln!("account {account_id}: password refused"),
            CoreEvent::OpFailed { account_id, message } => eprintln!("operation failed for account {account_id}: {message}"),
            _ => {}
        }
        let _ = self.0.send(serde_json::to_string(&event).unwrap());
    }
}

struct App {
    root: PathBuf,
    user_header: String,
    /// Shared with the blocking threads that check access tokens.
    oidc: Option<Arc<auth::Oidc>>,
    sessions: auth::Sessions,
    single_user: Option<String>,
    access_token: Option<String>,
    /// Where `vault.key` lives (`VAULT_KEY_DIR`, default the data dir).
    key_dir: PathBuf,
    /// Replaces `vault.key` when set (desktop: derived from the user's passphrase vault).
    vault_key: Option<mail_crypto::Key32>,
    users: Mutex<HashMap<String, Arc<UserCore>>>,
    plaintext_secrets: bool,
    /// Where browsers reach this server (`PUBLIC_URL`): enables the OIDC browser sign-in.
    public_url: Option<String>,
    server_name: String,
    /// Failed sign-ins per client address.
    limiter: auth::Limiter,
    login: LoginOptions,
    signup: Signup,
    /// Argon2id runs at once (a vault unlock takes 256 MiB): more wait, then get `503`.
    argon: tokio::sync::Semaphore,
}

/// Concurrent password checks and vault unlocks.
const ARGON_PERMITS: usize = 2;

type Shared = Arc<App>;

fn fail(status: StatusCode, message: impl ToString) -> Response {
    (status, message.to_string()).into_response()
}

impl App {
    async fn user(&self, headers: &HeaderMap) -> Result<Arc<UserCore>, Response> {
        self.check_access_token(headers)?;
        let (name, session) = self.caller(headers).await?;
        self.open_user(&name, session).await
    }

    /// `name`'s core, unlocked with the server key unless they are a password user (then only
    /// their sign-in opens it).
    async fn open_user(&self, name: &str, session: bool) -> Result<Arc<UserCore>, Response> {
        let user = self.core_for(name)?;
        if !user.unlocked() {
            if session {
                // Password user after a restart: the vault key is gone until they log in again.
                return Err(fail(StatusCode::UNAUTHORIZED, "sign in again"));
            }
            let key = match &self.vault_key {
                Some(key) => key.clone(),
                None => secrets::server_key(&self.key_dir).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e))?,
            };
            user.unlock(&mail_crypto::Unlock::Keystore(&key), false)
                .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        }
        Ok(user)
    }

    /// Desktop local mode: the launch token's cookie, compared in constant time.
    fn check_access_token(&self, headers: &HeaderMap) -> Result<(), Response> {
        match &self.access_token {
            Some(token) if !cookie(headers, TOKEN_COOKIE).is_some_and(|given| auth::same(given, token)) => {
                Err(fail(StatusCode::UNAUTHORIZED, "missing access token"))
            }
            _ => Ok(()),
        }
    }

    /// `SIGNUP`: who gets a new space on first use. Password users (added by the admin with
    /// `mail-web user add`), the single user and users who already have one always pass.
    fn check_signup(&self, name: &str) -> Result<(), Response> {
        let open = match self.signup {
            Signup::On => true,
            // The provider decides (Authentik: bind a group to the application).
            Signup::Oidc => name.starts_with("oidc-"),
            Signup::Off => false,
        };
        if !open
            && !self.root.join(name).exists()
            && self.single_user.as_deref() != Some(name)
            && !self.sessions.is_password_user(name)
        {
            return Err(fail(StatusCode::FORBIDDEN, "account creation is disabled on this server"));
        }
        Ok(())
    }

    fn core_for(&self, name: &str) -> Result<Arc<UserCore>, Response> {
        if !valid_name(name) {
            return Err(fail(StatusCode::BAD_REQUEST, "bad user name"));
        }
        let mut users = self.users.lock().unwrap();
        if let Some(user) = users.get(name) {
            return Ok(user.clone());
        }
        let dir = self.root.join(name);
        // Proxy users once shared `<data>/<name>` with every other source: their directory moves
        // into the proxy namespace, unless a password user owns it.
        // ponytail: one-time migration for Home Assistant installs; drop it in a later release.
        if let Some(old) = name.strip_prefix("proxy-")
            && !dir.exists()
            && valid_name(old)
            && self.root.join(old).join("mail").is_dir()
            && !self.sessions.is_password_user(old)
        {
            let _ = std::fs::rename(self.root.join(old), &dir);
        }
        self.check_signup(name)?;
        std::fs::create_dir_all(dir.join("mail")).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        let core = MailCore::open(dir.join("mail").to_string_lossy().into_owned())
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        let (events, _) = broadcast::channel(256);
        core.subscribe(Arc::new(Sink(events.clone())));
        // The server keeps syncing (and feeding notifications) whether or not a tab is open.
        core.on_foreground();
        let user = Arc::new(UserCore {
            name: name.to_owned(),
            core,
            events,
            dir,
            secrets: Mutex::new(None),
            plaintext_secrets: self.plaintext_secrets,
            publishing: tokio::sync::Mutex::default(),
        });
        users.insert(name.to_owned(), user.clone());
        Ok(user)
    }
}

impl App {
    /// Session token (bearer or cookie), then OIDC access token, then the proxy header or single user.
    /// Returns the user's directory name (each source its own namespace, see `auth`) and whether
    /// this is a session of the server's own (password) users.
    /// The proxy header only reaches here from `TRUSTED_PROXIES` (`front::edge` strips it otherwise),
    /// and once it is configured a request without it is refused, never given the single user.
    async fn caller(&self, headers: &HeaderMap) -> Result<(String, bool), Response> {
        let bearer = bearer(headers);
        if let Some(session) = session_token(headers).and_then(|token| self.sessions.user(token)) {
            return Ok(session);
        }
        if let Some(token) = bearer {
            let Some(oidc) = self.oidc.clone() else {
                return Err(fail(StatusCode::UNAUTHORIZED, "unknown session"));
            };
            // Off the async workers: a JWKS refresh or userinfo call can block for seconds.
            let token = token.to_owned();
            return match tokio::task::spawn_blocking(move || oidc.user(&token)).await {
                Ok(Ok(user)) => Ok((user, false)),
                Ok(Err(e)) => Err(fail(StatusCode::UNAUTHORIZED, e)),
                Err(_) => Err(fail(StatusCode::INTERNAL_SERVER_ERROR, "token check failed")),
            };
        }
        if !self.user_header.is_empty() {
            return match headers.get(&self.user_header).and_then(|value| value.to_str().ok()) {
                Some(name) => proxy_dir(name).map(|dir| (dir, false)).ok_or_else(|| fail(StatusCode::BAD_REQUEST, "bad user name")),
                None => Err(fail(StatusCode::UNAUTHORIZED, "no user")),
            };
        }
        self.single_user.clone().map(|user| (user, false)).ok_or_else(|| fail(StatusCode::UNAUTHORIZED, "no user"))
    }

    /// The browser OIDC sign-in's callback; `None` = no such sign-in (`LOGIN_OIDC=off`, or no
    /// provider or `PUBLIC_URL`): its routes answer `404`.
    fn redirect_uri(&self) -> Option<String> {
        self.oidc.as_ref()?;
        if self.login.oidc == Toggle::Off {
            return None;
        }
        Some(format!("{}/api/oidc/callback", self.public_url.as_ref()?.trim_end_matches('/')))
    }

    /// `OIDC_NAME`, else the issuer's host.
    fn oidc_name(&self) -> Option<String> {
        let oidc = self.oidc.as_ref()?;
        self.login.oidc_name.clone().or_else(|| url::Url::parse(&oidc.config.issuer).ok()?.host_str().map(str::to_owned))
    }

    fn password_login(&self) -> bool {
        match self.login.password {
            Toggle::On => true,
            Toggle::Off => false,
            Toggle::Auto => !auth::load_users(&self.root).is_empty(),
        }
    }

    fn passkey_login(&self) -> bool {
        match self.login.passkey {
            Toggle::On => true,
            Toggle::Off => false,
            Toggle::Auto => auth::load_users(&self.root).keys().any(|name| !secrets::passkey_slots(&self.root.join(name)).is_empty()),
        }
    }

    fn login_view(&self) -> front::LoginView {
        front::LoginView {
            password: self.password_login(),
            passkey: self.passkey_login(),
            oidc: self.redirect_uri().and_then(|_| self.oidc_name()),
            auto_redirect: self.login.auto_redirect,
        }
    }
}

/// `LOGIN_PASSWORD`, `LOGIN_PASSKEY`, `LOGIN_OIDC`: `auto` = offered when usable (password users
/// exist, one of them has a passkey, the browser OIDC sign-in is configured); `off` also closes
/// the server route, not only the button.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Toggle {
    #[default]
    Auto,
    On,
    Off,
}

impl std::str::FromStr for Toggle {
    type Err = String;

    fn from_str(text: &str) -> Result<Toggle, String> {
        match text {
            "auto" => Ok(Toggle::Auto),
            "on" => Ok(Toggle::On),
            "off" => Ok(Toggle::Off),
            _ => Err(format!("auto, on or off (got {text:?})")),
        }
    }
}

/// What the sign-in page offers and how it is labelled.
#[derive(Clone, Debug, Default)]
pub struct LoginOptions {
    pub password: Toggle,
    pub passkey: Toggle,
    pub oidc: Toggle,
    /// Label of the OIDC button (`Se connecter avec <name>`); default the issuer's host.
    pub oidc_name: Option<String>,
    /// `/login` goes straight to the provider when it is the only method offered.
    pub auto_redirect: bool,
}

/// `__Host-`: only from this exact host over https, `Path=/`, no `Domain` (a sibling subdomain
/// cannot set or shadow it).
const SESSION_COOKIE: &str = "__Host-omw_session";
/// Name before `__Host-`, still read so open sessions survive the upgrade; cleared at logout.
const OLD_SESSION_COOKIE: &str = "omw_session";
/// An AI assistant's authorization to come back to after the OIDC sign-in.
const NEXT_COOKIE: &str = "omw_next";
/// The `state` of a browser OIDC sign-in, binding the callback to the browser that started it.
const OIDC_COOKIE: &str = "__Host-omw_oidc";

fn session_cookie(token: &str, max_age: u64) -> String {
    format!("{SESSION_COOKIE}={token}; Path=/; Max-Age={max_age}; HttpOnly; Secure; SameSite=Strict")
}

fn session_token(headers: &HeaderMap) -> Option<&str> {
    bearer(headers).or_else(|| cookie(headers, SESSION_COOKIE)).or_else(|| cookie(headers, OLD_SESSION_COOKIE))
}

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

/// Either `password`, or a passkey: `credentialId` and its PRF output `prf` (base64url).
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Credentials {
    username: String,
    #[serde(default)]
    password: String,
    credential_id: Option<String>,
    prf: Option<String>,
}

fn base64url(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(text.trim_end_matches('=')).ok()
}

fn to_base64url(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// 32 bytes from base64url, wiped on drop.
fn secret32(text: &str) -> Option<zeroize::Zeroizing<[u8; 32]>> {
    let bytes = zeroize::Zeroizing::new(base64url(text)?);
    Some(zeroize::Zeroizing::new(bytes.as_slice().try_into().ok()?))
}

/// Passkey sign-in: the PRF output must open one of the user's passkey slots, and that is the
/// proof. Password users only (other users' vaults open with the server key).
fn passkey_login(app: &App, username: &str, credential_id: &str, prf: &str) -> Option<String> {
    let (credential_id, output) = (base64url(credential_id)?, secret32(prf)?);
    if !valid_name(username) || !app.sessions.is_password_user(username) {
        return None;
    }
    let user = app.core_for(username).ok()?;
    // Never reset on mismatch: a wrong passkey must not set the vault aside.
    user.unlock(&mail_crypto::Unlock::Prf { credential_id: &credential_id, output: &output }, false).ok()?;
    app.sessions.login_verified(username)
}

/// A failed sign-in, logged one line per attempt for fail2ban/CrowdSec:
/// `mail-web: authentication failure user="<name>" ip=<client address>`.
fn log_failure(username: &str, ip: std::net::IpAddr) {
    let name: String = username.chars().take(64).collect();
    eprintln!("mail-web: authentication failure user={name:?} ip={ip}");
}

/// Runs an Argon2id job once a permit is free (at most `ARGON_PERMITS` at once); `503` after 10 s.
async fn with_argon<T: Send + 'static>(app: &Shared, job: impl FnOnce(Shared) -> T + Send + 'static) -> Result<T, Response> {
    let busy = || fail(StatusCode::SERVICE_UNAVAILABLE, "busy, retry");
    let _permit = tokio::time::timeout(std::time::Duration::from_secs(10), app.argon.acquire())
        .await
        .map_err(|_| busy())?
        .map_err(|_| busy())?;
    let worker = app.clone();
    tokio::task::spawn_blocking(move || job(worker)).await.map_err(|_| fail(StatusCode::INTERNAL_SERVER_ERROR, "failed"))
}

/// Before checking a password: `429` once the address has failed too often.
fn rate_limited(app: &App, username: &str, ip: std::net::IpAddr) -> Option<Response> {
    if app.limiter.allowed(ip) {
        return None;
    }
    log_failure(username, ip);
    Some(([(header::RETRY_AFTER, "30")], fail(StatusCode::TOO_MANY_REQUESTS, "too many attempts")).into_response())
}

/// The server's own users: a session token for the desktop (JSON) and the web build (cookie).
async fn login(State(app): State<Shared>, Extension(ClientIp(ip)): Extension<ClientIp>, Json(credentials): Json<Credentials>) -> Response {
    let with_passkey = credentials.credential_id.is_some() && credentials.prf.is_some();
    if (with_passkey && app.login.passkey == Toggle::Off) || (!with_passkey && app.login.password == Toggle::Off) {
        return fail(StatusCode::FORBIDDEN, "sign-in method turned off");
    }
    if let Some(refused) = rate_limited(&app, &credentials.username, ip) {
        return refused;
    }
    let username = credentials.username.clone();
    // Opening the vault is Argon2id (256 MiB): off the async workers, a few at a time.
    let result = with_argon(&app, move |app| -> Result<Option<String>, Response> {
        if let (Some(id), Some(prf)) = (&credentials.credential_id, &credentials.prf) {
            return Ok(passkey_login(&app, &credentials.username, id, prf));
        }
        let Some(token) = app.sessions.login(&credentials.username, &credentials.password) else { return Ok(None) };
        let unlocked = app.core_for(&credentials.username).and_then(|user| {
            user.unlock(&mail_crypto::Unlock::Passphrase(&credentials.password), true)
                .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e))
        });
        match unlocked {
            Ok(()) => Ok(Some(token)),
            Err(response) => {
                app.sessions.logout(&token);
                Err(response)
            }
        }
    })
    .await;
    match result {
        Ok(Ok(Some(token))) => (
            [(header::SET_COOKIE, session_cookie(&token, auth::PASSWORD_SESSION_SECONDS))],
            Json(json!({ "token": token })),
        )
            .into_response(),
        Ok(Err(response)) | Err(response) => response,
        Ok(Ok(None)) => {
            app.limiter.failed(ip);
            log_failure(&username, ip);
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            fail(StatusCode::UNAUTHORIZED, "bad credentials")
        }
    }
}

/// Passkeys a sign-in may use: `{"credentials": [{"id", "salt"}]}` (base64url). A name without
/// passkeys (unknown, or none added) gets one decoy, the same every time, so the answer does not
/// tell who exists.
async fn passkey_options(State(app): State<Shared>, Json(query): Json<Value>) -> Response {
    if app.login.passkey == Toggle::Off {
        return fail(StatusCode::FORBIDDEN, "sign-in method turned off");
    }
    let name = query["username"].as_str().unwrap_or_default().to_owned();
    let found = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, String> {
        let real = if valid_name(&name) && app.sessions.is_password_user(&name) { secrets::passkey_slots(&app.root.join(&name)) } else { Vec::new() };
        if !real.is_empty() {
            return Ok(real.iter().map(|(id, salt)| json!({ "id": to_base64url(id), "salt": to_base64url(salt) })).collect());
        }
        // ponytail: one decoy per name; a user with several passkeys still shows a different count.
        let secret = secrets::server_key(&app.root.join(".auth/passkey-decoy"))?;
        let decoy = |what: &str| to_base64url(&*mail_crypto::derive_key(&*secret, &format!("mail-web/passkey-decoy/{what}/{name}")));
        Ok(vec![json!({ "id": decoy("id"), "salt": decoy("salt") })])
    })
    .await;
    match found {
        Ok(Ok(credentials)) => Json(json!({ "credentials": credentials })).into_response(),
        Ok(Err(error)) => fail(StatusCode::INTERNAL_SERVER_ERROR, error),
        Err(_) => fail(StatusCode::INTERNAL_SERVER_ERROR, "failed"),
    }
}

/// The signed-in password user (passkeys open their login-password vault; other users have none).
async fn passkey_owner(app: &App, headers: &HeaderMap) -> Result<Arc<UserCore>, Response> {
    let (_, password) = app.caller(headers).await?;
    if !password {
        return Err(fail(StatusCode::FORBIDDEN, "passkeys need a password account"));
    }
    app.user(headers).await
}

/// `{"user", "passkeys": [{"id", "name"}]}`.
async fn passkeys(State(app): State<Shared>, headers: HeaderMap) -> Response {
    let user = match passkey_owner(&app, &headers).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    match user.with_secrets(|s| Ok(s.passkeys())) {
        Ok(list) => Json(json!({
            "user": user.name,
            "passkeys": list.iter().map(|(id, name)| json!({ "id": to_base64url(id), "name": name })).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(response) => response,
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewPasskey {
    /// Fresh re-authentication: a stolen session alone cannot add a way in.
    password: String,
    /// Empty: only checks the password (before asking the authenticator for a passkey).
    #[serde(default)]
    credential_id: String,
    #[serde(default)]
    salt: String,
    #[serde(default)]
    prf: String,
    #[serde(default)]
    name: String,
}

async fn add_passkey(
    State(app): State<Shared>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
    Json(new): Json<NewPasskey>,
) -> Response {
    if app.login.passkey == Toggle::Off {
        return fail(StatusCode::FORBIDDEN, "sign-in method turned off");
    }
    let user = match passkey_owner(&app, &headers).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    if let Some(refused) = rate_limited(&app, &user.name, ip) {
        return refused;
    }
    let (name, password) = (user.name.clone(), new.password);
    match with_argon(&app, move |app| app.sessions.check_password(&name, &password)).await {
        Ok(true) => {}
        Ok(false) => {
            app.limiter.failed(ip);
            log_failure(&user.name, ip);
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            return fail(StatusCode::UNAUTHORIZED, "bad credentials");
        }
        Err(response) => return response,
    }
    if new.credential_id.is_empty() {
        return Json(()).into_response();
    }
    let (Some(id), Some(salt), Some(output)) = (base64url(&new.credential_id), secret32(&new.salt), secret32(&new.prf)) else {
        return fail(StatusCode::BAD_REQUEST, "bad passkey");
    };
    let label: String = new.name.chars().take(64).collect();
    match user.with_secrets(|s| s.add_passkey(&id, *salt, &label, &output)) {
        Ok(()) => Json(()).into_response(),
        Err(response) => response,
    }
}

async fn remove_passkey(State(app): State<Shared>, headers: HeaderMap, Json(query): Json<Value>) -> Response {
    let user = match passkey_owner(&app, &headers).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(id) = query["credentialId"].as_str().and_then(base64url) else { return fail(StatusCode::BAD_REQUEST, "bad passkey") };
    match user.with_secrets(|s| s.remove_passkey(&id)) {
        Ok(()) => Json(()).into_response(),
        Err(response) => response,
    }
}

async fn logout(State(app): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(token) = session_token(&headers) {
        let name = app.sessions.user(token).map(|(name, _)| name);
        app.sessions.logout(token);
        // The vault key goes with the last session (other devices of the same user keep it).
        if let Some(name) = name.filter(|name| !app.sessions.has_user(name))
            && let Some(user) = app.users.lock().unwrap().get(&name)
        {
            user.lock();
        }
    }
    (
        AppendHeaders([
            (header::SET_COOKIE, format!("{SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Strict")),
            (header::SET_COOKIE, format!("{OLD_SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Strict")),
        ]),
        Json(()),
    )
        .into_response()
}

/// Browser OIDC sign-in, step 1: off to the provider (code + PKCE, state in a cookie).
async fn oidc_login(State(app): State<Shared>, Extension(ClientIp(ip)): Extension<ClientIp>, Query(query): Query<HashMap<String, String>>) -> Response {
    // Where to go after signing in: an AI assistant's authorization page only (mcp.rs).
    let next = query.get("next").filter(|next| mcp::is_next(next)).map(|next| url::form_urlencoded::byte_serialize(next.as_bytes()).collect::<String>());
    let Some(redirect) = app.redirect_uri() else { return fail(StatusCode::NOT_FOUND, "no OIDC sign-in") };
    let started = tokio::task::spawn_blocking(move || app.oidc.as_ref().unwrap().start(&redirect, ip)).await;
    match started {
        Ok(Ok((url, state))) => (
            StatusCode::SEE_OTHER,
            // AppendHeaders: a plain array keeps only the last Set-Cookie, losing the state cookie.
            AppendHeaders([
                (header::LOCATION, url),
                // Lax: the provider's redirect back is a cross-site top-level navigation.
                (header::SET_COOKIE, format!("{OIDC_COOKIE}={state}; Path=/; Max-Age=600; HttpOnly; Secure; SameSite=Lax")),
                (header::SET_COOKIE, format!("{NEXT_COOKIE}={}; Path=/; Max-Age={}; HttpOnly; Secure; SameSite=Lax", next.clone().unwrap_or_default(), if next.is_some() { 600 } else { 0 })),
                (header::CACHE_CONTROL, "no-store".into()),
            ]),
        )
            .into_response(),
        Ok(Err(error)) if error == auth::TOO_MANY_SIGN_INS => fail(StatusCode::TOO_MANY_REQUESTS, error),
        Ok(Err(error)) => {
            eprintln!("oidc sign-in: {error}");
            fail(StatusCode::BAD_GATEWAY, "identity provider unavailable")
        }
        Err(_) => fail(StatusCode::INTERNAL_SERVER_ERROR, "sign-in failed"),
    }
}

/// A failed or cancelled OIDC sign-in: the sign-in page with the error, which never sends the
/// browser to the provider again by itself (`OIDC_AUTO_REDIRECT` would loop).
fn back_to_login() -> Response {
    (StatusCode::SEE_OTHER, [(header::LOCATION, "../../login?error=oidc"), (header::CACHE_CONTROL, "no-store")]).into_response()
}

/// Step 2: the provider sends the browser back with a code; the server exchanges it and opens a
/// session. The answer is a page that navigates on (a redirect would still count as cross-site,
/// and the SameSite=Strict session cookie would not be sent with it).
async fn oidc_callback(State(app): State<Shared>, headers: HeaderMap, Query(query): Query<HashMap<String, String>>) -> Response {
    let Some(redirect) = app.redirect_uri() else { return fail(StatusCode::NOT_FOUND, "no OIDC sign-in") };
    let (Some(state), Some(code)) = (query.get("state").cloned(), query.get("code").cloned()) else {
        // The provider's refusal (`error`, `error_description`): only the admin can fix it.
        let say = |key| query.get(key).map_or("", String::as_str).chars().take(200).collect::<String>();
        eprintln!("oidc callback: provider error {:?}: {:?}", say("error"), say("error_description"));
        return back_to_login();
    };
    let cookie_state = cookie(&headers, OIDC_COOKIE).or_else(|| cookie(&headers, "omw_oidc")).map(str::to_owned);
    let worker = app.clone();
    let finished = tokio::task::spawn_blocking(move || {
        worker.oidc.as_ref().unwrap().finish(&state, cookie_state.as_deref(), &code, &redirect)
    })
    .await;
    let user = match finished {
        Ok(Ok(user)) if valid_name(&user) => user,
        Ok(Ok(user)) => {
            eprintln!("oidc callback: unusable user name {user:?}");
            return back_to_login();
        }
        Ok(Err(error)) => {
            eprintln!("oidc callback: {error}");
            return back_to_login();
        }
        Err(_) => return fail(StatusCode::INTERNAL_SERVER_ERROR, "sign-in failed"),
    };
    let token = app.sessions.login_oidc(&user);
    let next = cookie(&headers, NEXT_COOKIE)
        .map(|next| url::form_urlencoded::parse(format!("n={next}").as_bytes()).map(|(_, v)| v.into_owned()).next().unwrap_or_default())
        .filter(|next| mcp::is_next(next))
        .unwrap_or_default();
    (
        AppendHeaders([
            (header::SET_COOKIE, session_cookie(&token, auth::OIDC_SESSION_SECONDS)),
            (header::SET_COOKIE, format!("{OIDC_COOKIE}=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Lax")),
            (header::SET_COOKIE, format!("{NEXT_COOKIE}=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Lax")),
            (header::CONTENT_TYPE, "text/html; charset=utf-8".into()),
            (header::CACHE_CONTROL, "no-store".into()),
        ]),
        // `../../` from `<base>/api/oidc/callback` is the app, whatever the base path.
        format!("<!doctype html><meta http-equiv=\"refresh\" content=\"0;url=../../{}\"><title>Open Mailbox</title>", next.replace('&', "&amp;").replace('"', "&quot;")),
    )
        .into_response()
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
    let user = match app.user(&headers).await {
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
            let (config, secret, pop3): (AccountConfig, String, Option<Pop3Options>) =
                (arg(a)?, arg(a)?, arg(a)?);
            let result = core.add_account(config, secret.clone(), pop3).await;
            if let Ok(account) = &result {
                user.with_secrets(|s| s.set(account.id.clone(), secret))?;
                publish_after_change(user).await;
            }
            reply(result)
        }
        "unlockAccount" => {
            let (id, mut secret): (String, String) = (arg(a)?, arg(a)?);
            if secret == STORED_SECRET {
                match user.with_secrets(|s| Ok(s.get(&id).map(str::to_owned)))? {
                    Some(stored) => secret = stored,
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
                user.with_secrets(|s| s.set(id, secret))?;
                publish_after_change(user).await;
            }
            reply(result)
        }
        "removeAccount" => {
            let id: String = arg(a)?;
            let result = core.remove_account(id.clone()).await;
            if result.is_ok() {
                user.with_secrets(|s| s.remove(&id))?;
                publish_after_change(user).await;
            }
            reply(result)
        }
        "hasSecret" => {
            let id: String = arg(a)?;
            reply::<bool>(Ok(user.with_secrets(|s| Ok(s.get(&id).is_some()))?))
        }
        "listAccounts" => reply(core.list_accounts().await),
        "renameAccount" => {
            let result = core.rename_account(arg(a)?, arg(a)?).await;
            if result.is_ok() {
                publish_after_change(user).await;
            }
            reply(result)
        }
        "listMailboxes" => reply(core.list_mailboxes(arg(a)?).await),
        // Connected AI assistants (mcp.rs): their grants, a new token (shown once), revoking one.
        "mcpGrants" => Json(mcp::grants(&user.dir)).into_response(),
        "mcpCreateToken" => {
            let (name, scopes): (String, Vec<String>) = (arg(a)?, arg(a)?);
            match mcp::create_grant(&user.dir, &user.name, &name, &scopes) {
                Ok(token) => Json(token).into_response(),
                Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e),
            }
        }
        "mcpRevoke" => match mcp::revoke(&user.dir, &arg::<String>(a)?) {
            Ok(()) => Json(Value::Null).into_response(),
            Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e),
        },
        "listThreads" => {
            reply(core.list_threads(arg(a)?, arg(a)?, arg(a)?, arg(a)?, arg(a)?).await)
        }
        "threadEmails" => reply(core.thread_emails(arg(a)?, arg(a)?).await),
        "checkNewMail" => reply(core.check_new_mail(arg(a)?).await),
        "body" => reply(core.body(arg(a)?).await),
        "unsubscribe" => reply(core.unsubscribe(arg(a)?).await),
        "unsubscribeStatus" => reply(core.unsubscribe_status(arg(a)?).await),
        "cancelUnsubscribe" => reply(core.cancel_unsubscribe(arg(a)?).await),
        "blockedSenders" => reply(core.blocked_senders().await),
        "unblockSender" => reply(core.unblock_sender(arg(a)?, arg(a)?).await),
        "createFolder" => reply(core.create_folder(arg(a)?, arg(a)?, arg(a)?).await),
        "subscriptions" => reply(core.subscriptions(arg(a)?, arg(a)?).await),
        "topSenders" => reply(core.top_senders(arg(a)?, arg(a)?).await),
        "senderThreads" => reply(core.sender_threads(arg(a)?, arg(a)?).await),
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
        "sendLater" => {
            let draft: Draft = arg(a)?;
            let uploads = user.uploads();
            if !draft.attachments.iter().all(|file| inside(&file.path, &uploads)) {
                return Err(fail(StatusCode::FORBIDDEN, "attachment outside uploads"));
            }
            // The uploads stay (swept once stale): after an undo the same draft is sent again.
            reply(core.send_later(draft, arg(a)?).await)
        }
        "cancelSend" => reply(core.cancel_send(arg(a)?).await),
        "scheduledSends" => reply(core.scheduled_sends().await),
        "syncNow" => {
            core.sync_now(arg(a)?);
            reply(Ok(()))
        }
        "openMailbox" => reply(core.open_mailbox(arg(a)?).await),
        "loadOlder" => reply(core.load_older(arg(a)?).await),
        // Device sync (this server's user as a chain member), through this server's own store:
        // no `server` argument, the server never fetches a URL given by a client.
        "syncStatus" => {
            let mut status = serde_json::to_value(sync_device(user)?.status()).unwrap_or_default();
            status["serverDevice"] = json!(true);
            status["serverDeviceNotice"] = json!(SERVER_DEVICE_NOTICE);
            reply::<Value>(Ok(status))
        }
        "syncDevices" => reply(Ok(sync_device(user)?.devices())),
        "syncRecords" => reply(Ok(sync_device(user)?.records())),
        "syncCreate" => {
            let words = sync_device(user)?.create_chain_in(sync_store(user)).await;
            if words.is_ok() {
                publish_after_change(user).await;
            }
            reply(words)
        }
        "syncRestore" => {
            let status = sync_device(user)?.restore_in(sync_store(user), arg(a)?).await;
            reply(if status.is_ok() { publish_listed(user).await } else { status })
        }
        "syncOfferQr" => reply(sync_device(user)?.offer_qr_in(sync_store(user)).await),
        "syncAddDevice" => reply(sync_device(user)?.add_device_from_qr_in(sync_store(user), arg(a)?).await),
        // Pulls, then publishes what this server holds and the chain lacks (`publish_accounts`).
        "syncPull" | "syncPublishAccounts" => reply(publish_listed(user).await),
        "syncPush" => reply(sync_device(user)?.push_in(sync_store(user), arg(a)?).await),
        "syncRevoke" => reply(sync_device(user)?.revoke_in(sync_store(user), arg(a)?).await),
        "onForeground" => {
            core.on_foreground();
            reply(Ok(()))
        }
        _ => return Err(fail(StatusCode::NOT_FOUND, "unknown method")),
    })
}

/// Shown by the apps next to the server's device (`syncStatus.serverDeviceNotice`).
pub const SERVER_DEVICE_NOTICE: &str = "Ce serveur est un appareil de votre chaîne : il lit les données synchronisées \
(comptes, mots de passe des boîtes mail, réglages) et y publie les comptes qu'il connaît, mots de passe compris. \
Retirez-le de la chaîne si vous ne voulez pas lui confier ces données.";

/// `account/<email>` `config`: exactly the bytes the phone builds (src/core/deviceSync.ts,
/// `JSON.stringify({username, imap, smtp, pop3})`, `pop3` absent for IMAP accounts).
#[derive(serde::Serialize)]
struct Servers {
    username: String,
    imap: ServerEndpoint,
    smtp: ServerEndpoint,
    #[serde(skip_serializing_if = "Option::is_none")]
    pop3: Option<Pop3Options>,
}

/// What this server holds of the accounts, as chain records (`object\nfield` → value): `config`,
/// `password` (from the vault) and the `identity` `name`. Labels, aliases, signatures and settings
/// belong to the apps.
fn account_records(accounts: &[Account], password: impl Fn(&str) -> Option<String>) -> HashMap<String, String> {
    let mut records = HashMap::new();
    for account in accounts {
        let servers = Servers {
            username: account.username.clone(),
            imap: account.imap.clone(),
            smtp: account.smtp.clone(),
            pop3: account.pop3.clone(),
        };
        let object = format!("account/{}", account.email);
        records.insert(format!("{object}\nconfig"), serde_json::to_string(&servers).unwrap());
        if let Some(password) = password(&account.id) {
            records.insert(format!("{object}\npassword"), password);
        }
        records.insert(format!("identity/{}\nname", account.email), account.display_name.clone());
    }
    records
}

/// Publishes the accounts to the user's chain when the server's device is a member (opt-in: only
/// once the user enrolled it). A field is pushed when this server's value changed since it last
/// published it (or was never published) and the chain holds another value; a value another
/// device wrote since is left alone (the apps and the desktop apply it here). An account removed
/// here is removed from the chain. `sync-published.json` remembers keyed digests, never values.
async fn publish_accounts(user: &UserCore, accounts: Vec<Account>) -> Result<mail_ffi::device_sync::ChainStatus, CoreError> {
    use sha2::Digest;
    let _one = user.publishing.lock().await;
    let locked = |_| CoreError::Storage { message: "vault locked".into() };
    let device = sync_device(user).map_err(locked)?;
    let store = sync_store(user);
    let mut status = device.clone().pull_in(store.clone()).await?;
    if !status.member {
        return Ok(status);
    }
    let remote: HashMap<String, String> =
        device.records().into_iter().filter_map(|r| Some((format!("{}\n{}", r.object, r.field), r.value?))).collect();
    let (mine, key) = user
        .with_secrets(|s| Ok((account_records(&accounts, |id| s.get(id).map(str::to_owned)), mail_crypto::derive_key(&*s.sync_key(), "mail-web/published"))))
        .map_err(locked)?;
    let digest = |name: &str, value: &str| -> String {
        let hash = sha2::Sha256::new().chain_update(*key).chain_update(name).chain_update([0]).chain_update(value).finalize();
        hash.iter().map(|byte| format!("{byte:02x}")).collect()
    };
    let path = user.dir.join("sync-published.json");
    let base: HashMap<String, String> = std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
    let record = |name: &str, value: Option<&String>| {
        let (object, field) = name.split_once('\n').unwrap_or((name, ""));
        mail_ffi::device_sync::SyncRecord { object: object.into(), field: field.into(), value: value.cloned() }
    };
    let mut push = Vec::new();
    let mut published = HashMap::new();
    for (name, value) in &mine {
        let sum = digest(name, value);
        if remote.get(name) != Some(value) && base.get(name) != Some(&sum) {
            push.push(record(name, Some(value)));
        }
        published.insert(name.clone(), sum);
    }
    for name in base.keys().filter(|name| !mine.contains_key(*name) && remote.contains_key(*name)) {
        push.push(record(name, None));
    }
    if !push.is_empty() {
        status = device.push_in(store, push).await?;
    }
    let json = serde_json::to_vec(&published).unwrap_or_default();
    secrets::write_private(&path, &json).map_err(|e| CoreError::Storage { message: e.to_string() })?;
    Ok(status)
}

async fn publish_listed(user: &UserCore) -> Result<mail_ffi::device_sync::ChainStatus, CoreError> {
    publish_accounts(user, user.core.list_accounts().await?).await
}

/// After an account change made here: published if the server's device is a chain member.
async fn publish_after_change(user: &UserCore) {
    if let Err(error) = publish_listed(user).await {
        eprintln!("mail-web: publishing accounts to the sync chain: {error:?}");
    }
}

/// The user's sync device, its state sealed under their unlocked vault.
fn sync_device(user: &UserCore) -> Result<Arc<SyncDevice>, Response> {
    let key = user.with_secrets(|s| Ok(s.sync_key()))?;
    SyncDevice::open_with(&user.dir.join("device"), &key).map_err(|e| reply::<()>(Err(e)))
}

/// The user's chain on this server, read and written in-process (same files as `/api/sync`).
fn sync_store(user: &UserCore) -> Arc<dyn mail_ffi::device_sync::SyncStore> {
    Arc::new(sync::Local { user: user.name.clone(), dir: user.dir.join("sync") })
}

async fn events(
    State(app): State<Shared>,
    headers: HeaderMap,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, Response> {
    let user = app.user(&headers).await?;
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
    let user = match app.user(&headers).await {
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
                let (kind, inline) = attachment_type(&name);
                let disposition = format!(
                    "{}; filename*=UTF-8''{}",
                    if inline { "inline" } else { "attachment" },
                    name.bytes()
                        .map(|b| if b.is_ascii_alphanumeric() || b".-_".contains(&b) {
                            (b as char).to_string()
                        } else {
                            format!("%{b:02X}")
                        })
                        .collect::<String>()
                );
                let mut response = ([(header::CONTENT_TYPE, kind.to_owned()), (header::CONTENT_DISPOSITION, disposition)], bytes).into_response();
                // Opened directly, the file is its own sandboxed origin without scripts (not PDF:
                // browsers refuse to show a sandboxed PDF).
                if kind != "application/pdf" {
                    response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, header::HeaderValue::from_static("default-src 'none'; img-src 'self' data:; sandbox"));
                }
                response
            }
            Err(error) => fail(StatusCode::INTERNAL_SERVER_ERROR, error),
        },
        Err(error) => reply::<()>(Err(error)),
    };
    let _ = tokio::fs::remove_dir_all(&dir).await;
    response
}

/// (Content-Type, shown inline) by extension: raster images and PDF open in the browser; anything
/// else (HTML, SVG, scripts…) is a download.
fn attachment_type(name: &str) -> (&'static str, bool) {
    let extension = name.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).unwrap_or_default();
    match extension.as_str() {
        "png" => ("image/png", true),
        "jpg" | "jpeg" => ("image/jpeg", true),
        "gif" => ("image/gif", true),
        "webp" => ("image/webp", true),
        "pdf" => ("application/pdf", true),
        _ => ("application/octet-stream", false),
    }
}

/// Room for files waiting to be sent, per user.
const UPLOAD_QUOTA: u64 = 200 * 1024 * 1024;
/// Uploads never sent (draft abandoned) are removed after this.
const UPLOAD_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Removes stale uploads; returns the size of those left.
fn sweep_uploads(dir: &Path) -> u64 {
    let mut used = 0;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let stale = entry.metadata().and_then(|meta| meta.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|age| age > UPLOAD_MAX_AGE));
        if stale {
            let _ = std::fs::remove_dir_all(entry.path());
            continue;
        }
        for file in std::fs::read_dir(entry.path()).into_iter().flatten().flatten() {
            used += file.metadata().map_or(0, |meta| meta.len());
        }
    }
    used
}

async fn upload(
    State(app): State<Shared>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let user = match app.user(&headers).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    let uploads = user.uploads();
    let used = tokio::task::spawn_blocking(move || sweep_uploads(&uploads)).await.unwrap_or(0);
    if used + body.len() as u64 > UPLOAD_QUOTA {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, "upload quota reached");
    }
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
            let [a, b, c, _] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || a == 0
                || (a == 100 && (b & 0xc0) == 64)
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b & 0xfe) == 18)
                || a >= 240)
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            // IPv4 inside IPv6: mapped (::ffff:0:0/96), compatible (::/96), NAT64 (64:ff9b::/96),
            // 6to4 (2002::/16): judged by the IPv4 address they reach.
            let embedded = |high: [u16; 2]| std::net::Ipv4Addr::from((u32::from(high[0]) << 16) | u32::from(high[1]));
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            if segments[..6] == [0; 6] || segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return is_public(IpAddr::V4(embedded([segments[6], segments[7]])));
            }
            if segments[0] == 0x2002 {
                return is_public(IpAddr::V4(embedded([segments[1], segments[2]])));
            }
            let first = segments[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || (first == 0x2001 && segments[1] == 0xdb8))
        }
    }
}

/// The image proxy's resolver: every address of the host must be public, and the connection goes
/// to exactly those addresses (no second lookup an attacker's DNS could answer differently).
#[derive(Debug)]
struct PublicOnly(ureq::unversioned::resolver::DefaultResolver);

impl ureq::unversioned::resolver::Resolver for PublicOnly {
    fn resolve(
        &self,
        uri: &axum::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let addresses = self.0.resolve(uri, config, timeout)?;
        if addresses.iter().all(|address| is_public(address.ip())) { Ok(addresses) } else { Err(ureq::Error::HostNotFound) }
    }
}

const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

/// Fetches a public https image: sender avatars (favicons send no CORS headers) and mail images
/// whose site refuses hotlinking.
/// Every hop of a redirect is checked so the proxy never reaches the local network.
fn fetch_image(mut url: url::Url) -> Option<(String, Vec<u8>)> {
    let config = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .proxy(None)
        .timeout_global(Some(std::time::Duration::from_secs(10)))
        .user_agent("Mozilla/5.0 (compatible; OpenMailbox-web)")
        .build();
    let agent = ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::new(),
        PublicOnly(ureq::unversioned::resolver::DefaultResolver::default()),
    );
    for _ in 0..4 {
        if url.scheme() != "https" {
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
    if let Err(response) = app.user(&headers).await {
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
        // No logo is the usual answer (Gravatar, favicons): 204, not an error in every console.
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

/// How to sign in, so the desktop app needs only the server address.
async fn auth_config(State(app): State<Shared>) -> Response {
    let oidc = app.oidc.as_ref().map(|oidc| json!({ "issuer": oidc.config.issuer, "clientId": oidc.config.client_id, "name": app.oidc_name() }));
    let view = app.login_view();
    Json(json!({
        "password": view.password,
        "passkey": view.passkey,
        "oidc": oidc,
        "webLogin": view.oidc.is_some(),
        "autoRedirect": view.auto_redirect,
    }))
    .into_response()
}

/// Version of the protocol described in PROTOCOL.md.
pub const PROTOCOL_VERSION: &str = "1";

/// `/.well-known/openmailbox`: public metadata for other clients and servers, no user data.
async fn well_known(State(app): State<Shared>) -> Response {
    let mut auth = Vec::new();
    if app.password_login() {
        auth.push("password");
    }
    if app.oidc.is_some() {
        auth.push("oidc");
    }
    if app.redirect_uri().is_some() {
        auth.push("oidc-web");
    }
    if !app.user_header.is_empty() {
        auth.push("proxy");
    } else if app.single_user.is_some() && app.access_token.is_none() {
        auth.push("none");
    }
    let mut body = json!({
        "protocol": "openmailbox",
        "version": PROTOCOL_VERSION,
        "name": app.server_name,
        "server_version": env!("CARGO_PKG_VERSION"),
        "capabilities": ["rpc", "events", "attachments", "upload", "image", "sync"],
        "auth": auth,
    });
    if let Some(oidc) = &app.oidc {
        body["oidc"] = json!({ "issuer": oidc.config.issuer, "client_id": oidc.config.client_id, "name": app.oidc_name() });
    }
    ([(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")], Json(body)).into_response()
}

pub use axum::Router;

/// Serves with the peer address, which `TRUSTED_PROXIES` is checked against.
pub async fn serve(listener: tokio::net::TcpListener, router: Router) -> std::io::Result<()> {
    axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>()).await
}

const TOKEN_COOKIE: &str = "omw_token";

/// Desktop app: the window opens this once with the launch token, which becomes an HttpOnly cookie,
/// so other local programs and web pages can't use the local server.
async fn desktop_login(State(app): State<Shared>, Query(query): Query<HashMap<String, String>>) -> Response {
    match (&app.access_token, query.get("token")) {
        (Some(token), Some(given)) if auth::same(token, given) => (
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

#[derive(Default)]
pub struct Options {
    pub data_dir: PathBuf,
    /// The Expo web build; `None` = back-only (API only).
    pub web_dir: Option<PathBuf>,
    /// Reverse-proxy header naming the user (Authentik, Home Assistant); empty trusts no header.
    pub user_header: String,
    /// Peers whose `user_header`, `X-Ingress-Path` and `X-Forwarded-Prefix` are believed.
    pub trusted_proxies: Vec<Cidr>,
    /// User for every request when no `user_header` is configured (local and desktop use).
    pub single_user: Option<String>,
    /// Required as a cookie set by `/desktop-login?token=` when present.
    pub access_token: Option<String>,
    /// Accepts `Authorization: Bearer` access tokens from this provider.
    pub oidc: Option<OidcConfig>,
    /// Where browsers reach this server (with any sub-path): enables the OIDC browser sign-in.
    pub public_url: Option<String>,
    /// Key of the passwords vault for users without a login password, instead of `vault.key`.
    pub vault_key: Option<[u8; 32]>,
    /// IMAP/SMTP passwords in plaintext `secrets.json` instead of `secrets.enc`.
    pub plaintext_secrets: bool,
    /// Sources besides `'self'` allowed to frame the app (`frame-ancestors`).
    pub frame_ancestors: String,
    /// Fixed sub-path the app is served under, when the proxy strips it without saying so.
    pub base_path: String,
    /// Front-only mode: every `/api` request goes to this server.
    pub remote_api: Option<String>,
    /// Shown by `/.well-known/openmailbox`.
    pub server_name: String,
    pub login: LoginOptions,
    pub signup: Signup,
}

/// `SIGNUP`: `on` (default) = any signed-in user gets a space on first use; `oidc` = only users of
/// the OIDC provider; `off` = none (password users, the single user and existing spaces only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Signup {
    #[default]
    On,
    Oidc,
    Off,
}

impl std::str::FromStr for Signup {
    type Err = String;

    fn from_str(text: &str) -> Result<Signup, String> {
        match text {
            "on" => Ok(Signup::On),
            "oidc" => Ok(Signup::Oidc),
            "off" => Ok(Signup::Off),
            _ => Err(format!("on, oidc or off (got {text:?})")),
        }
    }
}

fn app(options: Options) -> App {
    App {
        root: options.data_dir.clone(),
        user_header: options.user_header.to_lowercase(),
        single_user: options.single_user,
        access_token: options.access_token,
        oidc: options.oidc.map(|config| Arc::new(auth::Oidc::new(config))),
        key_dir: std::env::var_os("VAULT_KEY_DIR").map_or_else(|| options.data_dir.clone(), PathBuf::from),
        vault_key: options.vault_key.map(zeroize::Zeroizing::new),
        sessions: auth::Sessions::open(&options.data_dir),
        users: Mutex::default(),
        plaintext_secrets: options.plaintext_secrets,
        public_url: options.public_url,
        server_name: if options.server_name.is_empty() { "Open Mailbox".into() } else { options.server_name },
        limiter: auth::Limiter::default(),
        login: options.login,
        signup: options.signup,
        argon: tokio::sync::Semaphore::new(ARGON_PERMITS),
    }
}

/// Refuses settings that would be unsafe: plain-http providers, an unprotected proxy header.
fn check(options: &Options) -> Result<(), String> {
    if !options.user_header.is_empty() && options.trusted_proxies.is_empty() {
        return Err("USER_HEADER needs TRUSTED_PROXIES (the proxies allowed to set it)".into());
    }
    if let Some(oidc) = &options.oidc {
        if !secure_url(&oidc.issuer) || !oidc.discovery_url.as_deref().is_none_or(secure_url) {
            return Err("OIDC_ISSUER and OIDC_DISCOVERY_URL must be https (http only to localhost)".into());
        }
        if oidc.client_id.is_empty() {
            return Err("OIDC_CLIENT_ID missing".into());
        }
    }
    if options.public_url.as_deref().is_some_and(|url| !secure_url(url)) {
        return Err("PUBLIC_URL must be https (http only to localhost)".into());
    }
    if options.login.oidc == Toggle::On && (options.oidc.is_none() || options.public_url.is_none()) {
        return Err("LOGIN_OIDC=on needs OIDC_ISSUER, OIDC_CLIENT_ID and PUBLIC_URL".into());
    }
    if let Some(single) = &options.single_user {
        if !valid_password_user(single) {
            return Err("SINGLE_USER: letters, digits and ._-@, not oidc-… or proxy-…".into());
        }
        // Every request without another identity would be this user: only where nobody else
        // signs in (the desktop's launch token is a sign-in of its own).
        let others = options.oidc.is_some() || options.public_url.is_some() || !auth::load_users(&options.data_dir).is_empty();
        if others && options.access_token.is_none() && options.user_header.is_empty() {
            return Err("SINGLE_USER cannot be combined with OIDC, PUBLIC_URL or password users: \
                        anyone not signed in would be that user"
                .into());
        }
    }
    Ok(())
}

/// Like a mail app that stays open: at launch, every user the server can unlock by itself starts
/// syncing, without waiting for an app to connect. Password users wait for their sign-in (their
/// vault key comes with it).
async fn sync_everyone(app: Shared) {
    let Ok(entries) = std::fs::read_dir(&app.root) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if valid_name(&name) && entry.path().join("mail").is_dir() && !app.sessions.is_password_user(&name) {
            if let Err(error) = app.open_user(&name, false).await {
                eprintln!("sync at launch: {name}: {}", error.status());
            }
        }
    }
}

pub fn router(options: Options) -> Result<Router, String> {
    check(&options)?;
    let mut front = front::Front::new(
        options.web_dir.clone(),
        &options.base_path,
        options.trusted_proxies.clone(),
        &options.user_header,
        &options.frame_ancestors,
    )?;
    if let Some(remote) = &options.remote_api {
        return Ok(front::wrap(front::remote_router(front::Remote::new(remote)?), front));
    }
    let shared = Arc::new(app(options));
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(sync_everyone(shared.clone()));
    }
    let viewer = shared.clone();
    front.login = Some(Box::new(move || viewer.login_view()));
    // Raw bodies: never a type an HTML form or a cross-site `fetch` may send without preflight.
    let raw = Router::new()
        .route("/api/upload", post(upload))
        .route("/api/sync/blocks", get(sync::get_blocks).post(sync::post_blocks))
        .route("/api/sync/state", get(sync::get_state).put(sync::put_state))
        .route("/api/sync/rendezvous/{id}", get(sync::get_rendezvous).put(sync::put_rendezvous))
        .layer(axum::middleware::from_fn(no_simple_bodies));
    // Read before anyone is known: small bodies only.
    let public = Router::new()
        .route("/api/auth-config", get(auth_config))
        .route("/api/login", post(login))
        .route("/api/login/passkeys", post(passkey_options))
        .route("/api/passkeys", get(passkeys).post(add_passkey))
        .route("/api/passkeys/delete", post(remove_passkey))
        .route("/api/oidc/login", get(oidc_login))
        .route("/api/oidc/callback", get(oidc_callback))
        .route("/api/logout", post(logout))
        .route("/.well-known/openmailbox", get(well_known))
        .route("/desktop-login", get(desktop_login))
        // AI assistants' OAuth sign-in (mcp.rs).
        .route("/.well-known/oauth-protected-resource", get(mcp::resource_metadata))
        .route("/.well-known/oauth-protected-resource/api/mcp", get(mcp::resource_metadata))
        .route("/.well-known/oauth-authorization-server", get(mcp::server_metadata))
        .route("/api/oauth/register", post(mcp::register))
        .route("/api/oauth/token", post(mcp::token))
        .route("/oauth/authorize", get(mcp::authorize).post(mcp::decide))
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024));
    let api = Router::new()
        .route("/api/rpc/{method}", post(rpc))
        .route("/api/mcp", post(mcp::endpoint))
        .route("/api/events", get(events))
        .route("/api/attachment/{email}/{index}", get(attachment))
        .route("/api/image", get(image))
        .merge(raw)
        .layer(axum::extract::DefaultBodyLimit::max(50 * 1024 * 1024))
        .merge(public)
        .with_state(shared);
    Ok(front::wrap(api, front))
}

/// `415` for bodies an HTML form or a cross-site request without preflight can send (form
/// encodings, `text/plain`), and for any request a browser marks as coming from another site.
async fn no_simple_bodies(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let kind = request.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default().to_ascii_lowercase();
    let simple = ["application/x-www-form-urlencoded", "multipart/form-data", "text/plain"].iter().any(|t| kind.starts_with(t));
    let cross_site = request.headers().get("sec-fetch-site").is_some_and(|site| site == "cross-site" || site == "same-site");
    if simple || cross_site {
        return fail(StatusCode::UNSUPPORTED_MEDIA_TYPE, "use application/octet-stream");
    }
    next.run(request).await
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

    async fn spawn_server(options: Options) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(serve(listener, router(options).unwrap()));
        url
    }

    /// (status, content-security-policy, access-control-allow-origin, body)
    async fn http_get(url: String, headers: &[(&'static str, &'static str)]) -> (u16, String, String, String) {
        let headers = headers.to_vec();
        tokio::task::spawn_blocking(move || {
            let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
            let mut request = agent.get(&url);
            for (name, value) in headers {
                request = request.header(name, value);
            }
            let mut response = request.call().unwrap();
            let header = |name| response.headers().get(name).map(|v: &header::HeaderValue| v.to_str().unwrap().to_owned()).unwrap_or_default();
            let (csp, cors) = (header("content-security-policy"), header("access-control-allow-origin"));
            (response.status().as_u16(), csp, cors, response.body_mut().read_to_string().unwrap())
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn closed_signup_refuses_new_users_only() {
        let root = std::env::temp_dir().join(format!("mail-web-signup-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("proxy-anna")).unwrap();
        let server = spawn_server(Options {
            data_dir: root.clone(),
            user_header: "X-Remote-User-Name".into(),
            trusted_proxies: parse_proxies("127.0.0.1").unwrap(),
            signup: Signup::Oidc,
            ..Options::default()
        })
        .await;
        // 404 = signed in, no sync state yet; 403 = no space may be created for this user (a proxy
        // user, not one of the OIDC provider).
        assert_eq!(http_get(format!("{server}/api/sync/state"), &[("x-remote-user-name", "anna")]).await.0, 404);
        assert_eq!(http_get(format!("{server}/api/sync/state"), &[("x-remote-user-name", "bob")]).await.0, 403);
        assert!(!root.join("proxy-bob").exists());
    }

    #[tokio::test]
    async fn proxy_headers_frames_base_path_and_discovery() {
        let root = std::env::temp_dir().join(format!("mail-web-front-{}", uuid::Uuid::new_v4().simple()));
        let web = root.join("web");
        std::fs::create_dir_all(&web).unwrap();
        std::fs::write(web.join("index.html"), "<html><head></head><script src=\"/_expo/a.js\"></script></html>").unwrap();
        std::fs::write(web.join("a.js"), "1").unwrap();
        std::fs::create_dir_all(web.join("_expo/static/js")).unwrap();
        std::fs::write(web.join("_expo/static/js/b.js"), "fetch(\"/__omw_base__/assets/x.png\")").unwrap();
        let options = |trusted: &str| Options {
            data_dir: root.join("data"),
            web_dir: Some(web.clone()),
            user_header: "X-Remote-User-Name".into(),
            trusted_proxies: parse_proxies(trusted).unwrap(),
            single_user: Some("fallback".into()),
            frame_ancestors: "https://cloud.example".into(),
            server_name: "test".into(),
            ..Options::default()
        };
        // The test client is 127.0.0.1: trusted by one server, not by the other.
        let trusted = spawn_server(options("127.0.0.1")).await;
        let untrusted = spawn_server(options("172.30.32.2")).await;
        let user = [("x-remote-user-name", "louis")];

        // Proxy header: believed only from a trusted peer; without it, never the single user.
        // 404 = signed in, no sync state yet; 401 = no user.
        assert_eq!(http_get(format!("{trusted}/api/sync/state"), &user).await.0, 404);
        assert_eq!(http_get(format!("{untrusted}/api/sync/state"), &user).await.0, 401);
        assert_eq!(http_get(format!("{trusted}/api/sync/state"), &[]).await.0, 401);

        // Base path from a trusted ingress, injected into the app page (SPA fallback included).
        let ingress = [("x-ingress-path", "/api/hassio_ingress/AbC_1")];
        let (status, csp, _, page) = http_get(format!("{trusted}/mailbox/7"), &ingress).await;
        assert_eq!(status, 200);
        // The page policy: scripts from here, plus our inline one by its nonce.
        let nonce = csp.split("'nonce-").nth(1).and_then(|rest| rest.split('\'').next()).unwrap().to_owned();
        assert!(csp.starts_with("default-src 'self'; script-src 'self' 'nonce-") && csp.contains("object-src 'none'; base-uri 'none'"), "{csp}");
        assert!(csp.ends_with("frame-ancestors 'self' https://cloud.example"), "{csp}");
        assert!(page.contains(&format!("<script nonce=\"{nonce}\">window.__OMW_BASE__=")), "{page}");
        assert_ne!(http_get(format!("{trusted}/"), &[]).await.1, csp, "nonce reused");
        assert!(page.contains("window.__OMW_BASE__=\"/api/hassio_ingress/AbC_1\""), "{page}");
        assert!(page.contains("src=\"/api/hassio_ingress/AbC_1/_expo/a.js\""), "{page}");
        let (_, _, _, page) = http_get(format!("{untrusted}/"), &ingress).await;
        assert!(page.contains("window.__OMW_BASE__=\"\"") && page.contains("src=\"/_expo/a.js\""), "{page}");
        let (_, _, _, page) = http_get(format!("{trusted}/index.html"), &[("x-ingress-path", "/x\"><script>alert(1)</script>")]).await;
        assert!(!page.contains("alert") && page.contains("window.__OMW_BASE__=\"\""), "{page}");
        let (_, _, _, login) = http_get(format!("{trusted}/login"), &ingress).await;
        assert!(login.contains("window.__OMW_BASE__=\"/api/hassio_ingress/AbC_1\""));
        assert!(!login.contains("<script>"), "login.html script without nonce");
        // Bundles of a placeholder build get the base too; traversal refused.
        let (status, _, _, bundle) = http_get(format!("{trusted}/_expo/static/js/b.js"), &ingress).await;
        assert_eq!((status, bundle.as_str()), (200, "fetch(\"/api/hassio_ingress/AbC_1/assets/x.png\")"));
        assert_eq!(http_get(format!("{untrusted}/_expo/static/js/b.js"), &ingress).await.3, "fetch(\"/assets/x.png\")");
        assert_eq!(http_get(format!("{trusted}/_expo/static/js/..%2F..%2F..%2Fa.js"), &[]).await.0, 404);
        // Static files and API answers carry frame-ancestors too.
        let (status, csp, _, _) = http_get(format!("{trusted}/a.js"), &[]).await;
        assert_eq!((status, csp.as_str()), (200, "frame-ancestors 'self' https://cloud.example"));

        // Discovery: public, CORS open, no paths or users.
        let (status, _, cors, body) = http_get(format!("{untrusted}/.well-known/openmailbox"), &[]).await;
        assert_eq!((status, cors.as_str()), (200, "*"));
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!((body["protocol"].as_str(), body["version"].as_str(), body["name"].as_str()), (Some("openmailbox"), Some("1"), Some("test")));
        // No password users: no password sign-in offered (LOGIN_PASSWORD=auto).
        assert_eq!(body["auth"], json!(["proxy"]));
        assert!(body.get("oidc").is_none());
        assert!(!body.to_string().contains(root.to_str().unwrap()) && !body.to_string().contains("louis"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn back_only_serves_no_front_and_front_only_proxies() {
        let root = std::env::temp_dir().join(format!("mail-web-modes-{}", uuid::Uuid::new_v4().simple()));
        let back = spawn_server(Options {
            data_dir: root.clone(),
            oidc: Some(OidcConfig { issuer: "https://idp.example".into(), client_id: "mail".into(), ..OidcConfig::default() }),
            ..Options::default()
        })
        .await;
        assert_eq!(http_get(format!("{back}/"), &[]).await.0, 404);
        assert_eq!(http_get(format!("{back}/mailbox/1"), &[]).await.0, 404);
        let (_, _, _, body) = http_get(format!("{back}/.well-known/openmailbox"), &[]).await;
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["auth"], json!(["oidc"]));
        assert_eq!(body["name"], "Open Mailbox");
        assert_eq!(body["oidc"]["client_id"], "mail");
        // No PUBLIC_URL: no browser sign-in.
        assert_eq!(http_get(format!("{back}/api/oidc/login"), &[]).await.0, 404);

        let web = root.join("web");
        std::fs::create_dir_all(&web).unwrap();
        std::fs::write(web.join("index.html"), "<head></head>").unwrap();
        let front = spawn_server(Options { web_dir: Some(web), remote_api: Some(back.clone()), ..Options::default() }).await;
        let (status, _, cors, body) = http_get(format!("{front}/.well-known/openmailbox"), &[]).await;
        assert_eq!((status, cors.as_str()), (200, "*"));
        assert!(body.contains("\"openmailbox\""));
        // Relayed: the back answers (nobody signed in).
        assert_eq!(http_get(format!("{front}/api/sync/state"), &[]).await.0, 401);
        assert_eq!(http_get(format!("{front}/api/rpc/nothing"), &[]).await.0, 405);
        for sneaky in ["/api/%2e%2e/.well-known/openmailbox", "/api//sync/state", "/api/sync/%2Fstate"] {
            assert_eq!(http_get(format!("{front}{sneaky}"), &[]).await.0, 400, "{sneaky}");
        }
        assert!(http_get(format!("{front}/"), &[]).await.3.contains("__OMW_BASE__"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn every_client_of_a_user_gets_the_events() {
        let root = std::env::temp_dir().join(format!("mail-web-events-{}", uuid::Uuid::new_v4().simple()));
        let app = app(Options { data_dir: root.clone(), single_user: Some("louis".into()), ..Options::default() });
        // Two clients (browser, desktop) of the same user share one core and one event channel.
        let (browser, desktop) = (app.user(&HeaderMap::new()).await.unwrap(), app.user(&HeaderMap::new()).await.unwrap());
        let (mut first, mut second) = (browser.events.subscribe(), desktop.events.subscribe());
        Sink(browser.events.clone()).on_event(CoreEvent::MailboxesChanged { mailbox_ids: vec!["7".into()] });
        let expected = r#"{"tag":"MailboxesChanged","inner":{"mailboxIds":["7"]}}"#;
        assert_eq!(first.recv().await.unwrap(), expected);
        assert_eq!(second.recv().await.unwrap(), expected);
        let _ = std::fs::remove_dir_all(root);
    }

    /// (status, body) of a JSON POST.
    async fn http_post(url: String, bearer: Option<String>, body: Value) -> (u16, String) {
        tokio::task::spawn_blocking(move || {
            let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
            let mut request = agent.post(&url);
            if let Some(token) = bearer {
                request = request.header("authorization", format!("Bearer {token}"));
            }
            let mut response = request.send_json(body).unwrap();
            (response.status().as_u16(), response.body_mut().read_to_string().unwrap())
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn passkey_sign_in_opens_the_vault() {
        let root = std::env::temp_dir().join(format!("mail-web-passkey-{}", uuid::Uuid::new_v4().simple()));
        auth::set_password(&root, "anna", "long enough pw").unwrap();
        let server = spawn_server(Options { data_dir: root.clone(), ..Options::default() }).await;
        let (_, body) = http_post(format!("{server}/api/login"), None, json!({"username": "anna", "password": "long enough pw"})).await;
        let token: String = serde_json::from_str::<Value>(&body).unwrap()["token"].as_str().unwrap().into();
        let (prf, salt, id) = (to_base64url(&[7; 32]), to_base64url(&[1; 32]), to_base64url(b"cred-1"));
        let new = |password: &str| json!({"password": password, "credentialId": id, "salt": salt, "prf": prf, "name": "Laptop"});

        // Unknown and passkey-less names get the same decoy every time, never an empty list.
        let options = |name: &'static str| http_post(format!("{server}/api/login/passkeys"), None, json!({"username": name}));
        let (status, decoy) = options("nobody").await;
        assert_eq!((status, decoy.clone()), (200, options("nobody").await.1));
        assert_eq!(serde_json::from_str::<Value>(&decoy).unwrap()["credentials"].as_array().unwrap().len(), 1);
        let (_, before) = options("anna").await;
        assert_ne!(before, decoy);

        // Adding needs the password again (checked alone first, before the authenticator is asked).
        assert_eq!(http_post(format!("{server}/api/passkeys"), Some(token.clone()), json!({"password": "wrong"})).await.0, 401);
        assert_eq!(http_post(format!("{server}/api/passkeys"), Some(token.clone()), json!({"password": "long enough pw"})).await.0, 200);
        assert_eq!(http_post(format!("{server}/api/passkeys"), Some(token.clone()), new("wrong")).await.0, 401);
        assert_eq!(http_post(format!("{server}/api/passkeys"), Some(token.clone()), new("long enough pw")).await.0, 200);
        let (_, listed) = http_get_bearer(format!("{server}/api/passkeys"), &token).await;
        assert_eq!(serde_json::from_str::<Value>(&listed).unwrap(), json!({"user": "anna", "passkeys": [{"id": id, "name": "Laptop"}]}));
        let (_, real) = options("anna").await;
        assert_eq!(serde_json::from_str::<Value>(&real).unwrap(), json!({"credentials": [{"id": id, "salt": salt}]}));

        // Sign-in with the PRF output: a session like a password one; a wrong output is refused.
        let login = |prf: String| http_post(format!("{server}/api/login"), None, json!({"username": "anna", "credentialId": id, "prf": prf}));
        assert_eq!(login(to_base64url(&[8; 32])).await, (401, "bad credentials".into()));
        let (status, body) = login(prf.clone()).await;
        assert_eq!(status, 200, "{body}");
        let passkey_token: String = serde_json::from_str::<Value>(&body).unwrap()["token"].as_str().unwrap().into();
        assert_eq!(http_get_bearer(format!("{server}/api/passkeys"), &passkey_token).await.0, 200);

        assert_eq!(http_post(format!("{server}/api/passkeys/delete"), Some(token.clone()), json!({"credentialId": id})).await.0, 200);
        assert_eq!(login(prf).await.0, 401);
        let _ = std::fs::remove_dir_all(root);
    }

    async fn http_get_bearer(url: String, token: &str) -> (u16, String) {
        let header = format!("Bearer {token}");
        let (status, _, _, body) = http_get(url, &[("authorization", Box::leak(header.into_boxed_str()))]).await;
        (status, body)
    }

    #[tokio::test]
    async fn password_user_vault_opens_at_login_and_locks_at_logout() {
        let root = std::env::temp_dir().join(format!("mail-web-vault-{}", uuid::Uuid::new_v4().simple()));
        auth::set_password(&root, "anna", "long enough pw").unwrap();
        let make = || app(Options { data_dir: root.clone(), ..Options::default() });
        let with_token = |token: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
            headers
        };
        let app = make();
        let token = app.sessions.login("anna", "long enough pw").unwrap();
        // Session but no vault key (fresh process): refused until the next login.
        assert!(app.user(&with_token(&token)).await.is_err());
        let user = app.core_for("anna").unwrap();
        user.unlock(&mail_crypto::Unlock::Passphrase("long enough pw"), true).unwrap();
        user.with_secrets(|s| s.set("acc".into(), "imap pw".into())).unwrap();
        assert!(app.user(&with_token(&token)).await.is_ok());
        let on_disk = std::fs::read(root.join("anna/secrets.enc")).unwrap();
        assert!(!String::from_utf8_lossy(&on_disk).contains("imap pw"));
        user.lock();
        assert!(user.with_secrets(|_| Ok(())).is_err());
        // "Restart": a new App reopens the same vault with the login password.
        let user = make().core_for("anna").unwrap();
        user.unlock(&mail_crypto::Unlock::Passphrase("long enough pw"), true).unwrap();
        assert_eq!(user.with_secrets(|s| Ok(s.get("acc").map(str::to_owned))).unwrap().as_deref(), Some("imap pw"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// (status, headers, body) of any request; `headers` as (name, value).
    async fn http(method: &'static str, url: String, headers: Vec<(&'static str, String)>, body: Vec<u8>) -> (u16, HeaderMap, String) {
        tokio::task::spawn_blocking(move || {
            let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).max_redirects(0).build().into();
            let mut request = axum::http::Request::builder().method(method).uri(&url);
            for (name, value) in headers {
                request = request.header(name, value);
            }
            let mut response = agent.run(request.body(body).unwrap()).unwrap();
            let headers = response.headers().clone();
            (response.status().as_u16(), headers, response.body_mut().read_to_string().unwrap_or_default())
        })
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn password_and_proxy_users_of_the_same_name_are_different_people() {
        let root = std::env::temp_dir().join(format!("mail-web-namespaces-{}", mail_crypto::random_token()));
        auth::set_password(&root, "louis", "long enough pw").unwrap();
        // A proxy user `louis` from an older version: its directory moves into the proxy namespace.
        std::fs::create_dir_all(root.join("anna/mail")).unwrap();
        let server = spawn_server(Options {
            data_dir: root.clone(),
            user_header: "X-Remote-User-Name".into(),
            trusted_proxies: parse_proxies("127.0.0.1").unwrap(),
            ..Options::default()
        })
        .await;
        let (_, headers, body) = http("POST", format!("{server}/api/login"), vec![("content-type", "application/json".into())],
            br#"{"username":"louis","password":"long enough pw"}"#.to_vec()).await;
        let token = serde_json::from_str::<Value>(&body).unwrap()["token"].as_str().unwrap().to_owned();
        let cookie = headers[header::SET_COOKIE].to_str().unwrap();
        assert!(cookie.starts_with("__Host-omw_session=") && cookie.contains("Max-Age=2592000") && cookie.contains("Secure"), "{cookie}");
        let octets = || ("content-type", "application/octet-stream".to_owned());
        // The proxy's `louis` writes sync state; the password user `louis` does not see it.
        let proxy = || ("x-remote-user-name", "louis".to_owned());
        assert_eq!(http("PUT", format!("{server}/api/sync/state"), vec![proxy(), octets()], b"proxy".to_vec()).await.0, 200);
        assert!(root.join("proxy-louis/sync/state").exists() && !root.join("louis/sync").exists());
        let session = || ("authorization", format!("Bearer {token}"));
        assert_eq!(http("GET", format!("{server}/api/sync/state"), vec![session()], vec![]).await.0, 404);
        // The cookie of earlier versions still signs in.
        let old = ("cookie", format!("omw_session={token}"));
        assert_eq!(http("PUT", format!("{server}/api/sync/state"), vec![old, octets()], b"mine".to_vec()).await.0, 200);
        assert_eq!(http("GET", format!("{server}/api/sync/state"), vec![proxy()], vec![]).await.2, "proxy");
        // Reserved names, and the other namespace, are not proxy users.
        assert_eq!(http("GET", format!("{server}/api/sync/state"), vec![("x-remote-user-name", "../louis".into())], vec![]).await.0, 400);
        // Old proxy directory migrated on first use.
        assert_eq!(http("GET", format!("{server}/api/rpc/listAccounts"), vec![("x-remote-user-name", "anna".into())], vec![]).await.0, 405);
        assert_eq!(http("POST", format!("{server}/api/rpc/listAccounts"), vec![("x-remote-user-name", "anna".into()), ("content-type", "application/json".into())], b"[]".to_vec()).await.0, 200);
        assert!(root.join("proxy-anna/mail").is_dir() && !root.join("anna").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unauthenticated_routes_are_small_rate_limited_and_raw_bodies_typed() {
        let root = std::env::temp_dir().join(format!("mail-web-limits-{}", mail_crypto::random_token()));
        auth::set_password(&root, "anna", "long enough pw").unwrap();
        let server = spawn_server(Options { data_dir: root.clone(), ..Options::default() }).await;
        let json = || ("content-type", "application/json".to_owned());
        let wrong = || br#"{"username":"anna","password":"wrong"}"#.to_vec();
        // Body limit before anyone is known.
        let huge = format!(r#"{{"username":"anna","password":"{}"}}"#, "x".repeat(100 * 1024));
        assert_eq!(http("POST", format!("{server}/api/login"), vec![json()], huge.into_bytes()).await.0, 413);
        // Ten failures from one address, then 429 without checking the password (the right one too).
        let attempts: Vec<_> = (0..10).map(|_| tokio::spawn(http("POST", format!("{server}/api/login"), vec![json()], wrong()))).collect();
        for attempt in attempts {
            assert_eq!(attempt.await.unwrap().0, 401);
        }
        let right = br#"{"username":"anna","password":"long enough pw"}"#.to_vec();
        let (status, headers, _) = http("POST", format!("{server}/api/login"), vec![json()], right).await;
        assert_eq!((status, headers.get(header::RETRY_AFTER).is_some()), (429, true));
        // Raw bodies: no form types, nothing a browser marks cross-site.
        let anna = spawn_server(Options { data_dir: root.join("single"), single_user: Some("anna".into()), ..Options::default() }).await;
        let upload = |kind: &'static str, site: &'static str| {
            let mut headers = vec![("content-type", kind.to_owned())];
            if !site.is_empty() {
                headers.push(("sec-fetch-site", site.to_owned()));
            }
            http("POST", format!("{anna}/api/upload?name=a.txt"), headers, b"hello".to_vec())
        };
        assert_eq!(upload("text/plain", "").await.0, 415);
        assert_eq!(upload("application/x-www-form-urlencoded", "").await.0, 415);
        assert_eq!(upload("application/octet-stream", "cross-site").await.0, 415);
        assert_eq!(upload("application/octet-stream", "same-origin").await.0, 200);
        let (status, headers, _) = upload("application/octet-stream", "").await;
        assert_eq!((status, headers[header::X_CONTENT_TYPE_OPTIONS].to_str().unwrap()), (200, "nosniff"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn single_user_only_where_nobody_else_signs_in() {
        let root = std::env::temp_dir().join(format!("mail-web-single-{}", mail_crypto::random_token()));
        let single = || Options { data_dir: root.clone(), single_user: Some("louis".into()), ..Options::default() };
        assert!(router(single()).is_ok());
        let oidc = OidcConfig { issuer: "https://idp.example".into(), client_id: "mail".into(), ..OidcConfig::default() };
        assert!(router(Options { oidc: Some(oidc.clone()), ..single() }).is_err());
        assert!(router(Options { public_url: Some("https://mail.example".into()), ..single() }).is_err());
        assert!(router(Options { single_user: Some("proxy-x".into()), ..single() }).is_err());
        auth::set_password(&root, "anna", "long enough pw").unwrap();
        assert!(router(single()).is_err());
        // The desktop's local server: its launch token is the sign-in.
        assert!(router(Options { access_token: Some("t".into()), oidc: Some(oidc), ..single() }).is_ok());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn attachments_and_image_addresses() {
        assert_eq!(attachment_type("scan.PDF"), ("application/pdf", true));
        assert_eq!(attachment_type("photo.jpeg"), ("image/jpeg", true));
        for download in ["page.html", "logo.svg", "run.js", "noextension"] {
            assert_eq!(attachment_type(download), ("application/octet-stream", false), "{download}");
        }
        for private in [
            "198.18.0.1", "198.19.255.255", "240.0.0.1", "255.255.255.254", "224.0.0.1", "192.0.0.8", "0.1.2.3",
            "64:ff9b::a00:1", "2002:c0a8:101::1", "::10.0.0.1", "::ffff:127.0.0.1", "ff02::1", "2001:db8::1",
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
        for public in ["1.1.1.1", "2606:4700:4700::1111", "64:ff9b::101:101", "2002:101:101::1"] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
    }

    /// Stale uploads go, and each user has a quota.
    #[test]
    fn uploads_are_swept() {
        let dir = std::env::temp_dir().join(format!("mail-web-uploads-{}", mail_crypto::random_token()));
        std::fs::create_dir_all(dir.join("fresh")).unwrap();
        std::fs::write(dir.join("fresh/a"), [0; 10]).unwrap();
        std::fs::create_dir_all(dir.join("old")).unwrap();
        std::fs::write(dir.join("old/b"), [0; 10]).unwrap();
        let old = std::fs::File::open(dir.join("old")).unwrap();
        old.set_modified(std::time::SystemTime::now() - UPLOAD_MAX_AGE - std::time::Duration::from_secs(60)).unwrap();
        assert_eq!(sweep_uploads(&dir), 10);
        assert!(!dir.join("old").exists() && dir.join("fresh/a").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The server's device publishes the accounts it holds, passwords included: a phone restored
    /// from the 24 words gets them. A value another device wrote since is never overwritten, and
    /// an account removed elsewhere is not brought back.
    #[tokio::test(flavor = "multi_thread")]
    async fn server_device_publishes_accounts_with_passwords() {
        use mail_ffi::device_sync::{SyncDevice, SyncRecord, SyncServer};
        let root = std::env::temp_dir().join(format!("mail-web-publish-{}", mail_crypto::random_token()));
        let url = spawn_server(Options { data_dir: root.clone(), single_user: Some("louis".into()), ..Options::default() }).await;
        let server = SyncServer { url, token: None };
        let app = app(Options { data_dir: root.clone(), single_user: Some("louis".into()), ..Options::default() });
        let user = app.user(&HeaderMap::new()).await.unwrap();
        let endpoint = |host: &str, port, security| ServerEndpoint { host: host.into(), port, security };
        let account = Account {
            id: "acc-1".into(),
            email: "a@example.fr".into(),
            display_name: "Anna".into(),
            username: "a@example.fr".into(),
            imap: endpoint("imap.example.fr", 993, Security::Tls),
            smtp: endpoint("smtp.example.fr", 587, Security::StartTls),
            color: 0,
            pop3: None,
        };
        user.with_secrets(|s| s.set("acc-1".into(), "imap pw".into())).unwrap();
        // Not a member yet: nothing published, no chain created.
        assert!(!publish_accounts(&user, vec![account.clone()]).await.unwrap().member);
        let words = sync_device(&user).unwrap().create_chain_in(sync_store(&user)).await.unwrap();
        publish_accounts(&user, vec![account.clone()]).await.unwrap();

        let phone = SyncDevice::open_with(&root.join("phone"), &[4; 32]).unwrap();
        assert!(phone.clone().restore(server.clone(), words).await.unwrap().member);
        let value = |object: &str, field: &str| {
            phone.records().into_iter().find(|r| r.object == object && r.field == field).and_then(|r| r.value)
        };
        assert_eq!(value("account/a@example.fr", "password").as_deref(), Some("imap pw"));
        // Byte for byte what the phone builds (deviceSync.ts, desktop's records_match_mobile).
        assert_eq!(
            value("account/a@example.fr", "config").as_deref(),
            Some(r#"{"username":"a@example.fr","imap":{"host":"imap.example.fr","port":993,"security":0},"smtp":{"host":"smtp.example.fr","port":587,"security":1}}"#)
        );
        assert_eq!(value("identity/a@example.fr", "name").as_deref(), Some("Anna"));
        let status = rpc(&user, "syncStatus").await;
        assert_eq!((status["serverDevice"].as_bool(), status["member"].as_bool()), (Some(true), Some(true)));

        // The phone changes the password: the server's older one does not come back.
        let set = |field: &str, value: Option<&str>| SyncRecord { object: "account/a@example.fr".into(), field: field.into(), value: value.map(Into::into) };
        phone.clone().push(server.clone(), vec![set("password", Some("phone pw"))]).await.unwrap();
        publish_accounts(&user, vec![account.clone()]).await.unwrap();
        phone.clone().pull(server.clone()).await.unwrap();
        assert_eq!(value("account/a@example.fr", "password").as_deref(), Some("phone pw"));
        // A new password set here is published.
        user.with_secrets(|s| s.set("acc-1".into(), "server pw".into())).unwrap();
        publish_accounts(&user, vec![account.clone()]).await.unwrap();
        phone.clone().pull(server.clone()).await.unwrap();
        assert_eq!(value("account/a@example.fr", "password").as_deref(), Some("server pw"));
        // Removed on the phone: not brought back. Removed here: removed from the chain.
        phone.clone().push(server.clone(), vec![set("config", None)]).await.unwrap();
        publish_accounts(&user, vec![account.clone()]).await.unwrap();
        phone.clone().pull(server.clone()).await.unwrap();
        assert_eq!(value("account/a@example.fr", "config"), None);
        publish_accounts(&user, vec![]).await.unwrap();
        phone.clone().pull(server.clone()).await.unwrap();
        assert_eq!((value("account/a@example.fr", "password"), value("identity/a@example.fr", "name")), (None, None));
        let published = std::fs::read_to_string(root.join("louis/sync-published.json")).unwrap();
        assert!(!published.contains("pw"), "published.json holds a password");
        let _ = std::fs::remove_dir_all(root);
    }

    async fn rpc(user: &UserCore, method: &str) -> Value {
        let (Ok(response) | Err(response)) = dispatch(user, method, vec![]).await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn users_sync_from_launch_except_password_users() {
        let root = std::env::temp_dir().join(format!("mail-web-launch-{}", mail_crypto::random_token()));
        for name in ["oidc-anna", "bob", "notes"] {
            std::fs::create_dir_all(root.join(name).join(if name == "notes" { "other" } else { "mail" })).unwrap();
        }
        auth::set_password(&root, "bob", "long enough pw").unwrap();
        let shared = Arc::new(app(Options { data_dir: root.clone(), ..Options::default() }));
        sync_everyone(shared.clone()).await;
        let users = shared.users.lock().unwrap();
        assert!(users.get("oidc-anna").is_some_and(|user| user.unlocked()));
        assert!(!users.contains_key("bob") && !users.contains_key("notes"));
        drop(users);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn oidc_sign_in_sets_the_state_cookie() {
        // A stand-in provider: only its discovery document is read before the redirect.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let idp = format!("http://{}", listener.local_addr().unwrap());
        let document = json!({ "authorization_endpoint": format!("{idp}/authorize") });
        tokio::spawn(serve(listener, Router::new().route("/discovery", get(move || async move { Json(document) }))));
        let server = spawn_server(Options {
            data_dir: std::env::temp_dir().join(format!("mail-web-oidc-{}", mail_crypto::random_token())),
            oidc: Some(OidcConfig { issuer: idp.clone(), client_id: "openmailbox".into(), discovery_url: Some(format!("{idp}/discovery")), ..OidcConfig::default() }),
            public_url: Some("https://mail.example".into()),
            ..Options::default()
        })
        .await;
        let (status, headers, _) = http("GET", format!("{server}/api/oidc/login"), vec![], vec![]).await;
        let cookies: Vec<_> = headers.get_all(header::SET_COOKIE).iter().map(|v| v.to_str().unwrap().to_owned()).collect();
        let state = headers[header::LOCATION].to_str().unwrap().split("state=").nth(1).unwrap().split('&').next().unwrap().to_owned();
        assert_eq!(status, 303);
        assert!(cookies.iter().any(|c| c.starts_with(&format!("{OIDC_COOKIE}={state};"))), "{cookies:?}");
        assert!(cookies.iter().any(|c| c.starts_with(&format!("{NEXT_COOKIE}="))), "{cookies:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sign_in_page_follows_the_login_settings() {
        let root = std::env::temp_dir().join(format!("mail-web-login-{}", mail_crypto::random_token()));
        let options = |login: LoginOptions| Options {
            data_dir: root.clone(),
            oidc: Some(OidcConfig { issuer: "https://auth.example/application/o/mail/".into(), client_id: "openmailbox".into(), ..OidcConfig::default() }),
            public_url: Some("https://mail.example".into()),
            login,
            ..Options::default()
        };
        let json = || ("content-type", "application/json".to_owned());
        let password = br#"{"username":"anna","password":"long enough pw"}"#.to_vec();
        // OIDC only (no password users): the named button alone; auto redirect unless an error came back.
        let named = LoginOptions { oidc_name: Some("Croci Connect".into()), auto_redirect: true, ..LoginOptions::default() };
        let server = spawn_server(options(named)).await;
        let (status, headers, _) = http("GET", format!("{server}/login"), vec![], vec![]).await;
        assert_eq!((status, headers[header::LOCATION].to_str().unwrap()), (303, "api/oidc/login"));
        let (status, _, page) = http("GET", format!("{server}/login?error=oidc"), vec![], vec![]).await;
        assert!(status == 200 && page.contains(">Se connecter avec Croci Connect</a>") && page.contains("id=\"local\" hidden"), "{page}");
        let (_, _, config) = http("GET", format!("{server}/api/auth-config"), vec![], vec![]).await;
        let config: Value = serde_json::from_str(&config).unwrap();
        assert_eq!((config["password"].as_bool(), config["webLogin"].as_bool(), config["oidc"]["name"].as_str()), (Some(false), Some(true), Some("Croci Connect")));
        let (_, _, known) = http("GET", format!("{server}/.well-known/openmailbox"), vec![], vec![]).await;
        let known: Value = serde_json::from_str(&known).unwrap();
        assert_eq!((known["auth"].clone(), known["oidc"]["name"].as_str()), (json!(["oidc", "oidc-web"]), Some("Croci Connect")));
        // A failed callback goes back to the page with the error, never to the provider.
        let (status, headers, _) = http("GET", format!("{server}/api/oidc/callback?error=access_denied"), vec![], vec![]).await;
        assert_eq!((status, headers[header::LOCATION].to_str().unwrap()), (303, "../../login?error=oidc"));

        // A password user appears: the form comes back, folded under OIDC; no more auto redirect.
        auth::set_password(&root, "anna", "long enough pw").unwrap();
        let (status, _, page) = http("GET", format!("{server}/login"), vec![], vec![]).await;
        assert!(status == 200 && page.contains("id=\"local\">") && page.contains("Autre méthode"), "{page}");
        // Default label: the issuer's host. LOGIN_PASSWORD=off closes the route too; off OIDC is 404.
        let off = spawn_server(options(LoginOptions { password: Toggle::Off, oidc: Toggle::Off, ..LoginOptions::default() })).await;
        assert_eq!(http("POST", format!("{off}/api/login"), vec![json()], password.clone()).await.0, 403);
        assert_eq!(http("GET", format!("{off}/api/oidc/login"), vec![], vec![]).await.0, 404);
        let (_, _, page) = http("GET", format!("{off}/login"), vec![], vec![]).await;
        assert!(page.contains("id=\"local\" hidden") && page.contains("Aucune méthode"), "{page}");
        let host = spawn_server(options(LoginOptions::default())).await;
        assert!(http("GET", format!("{host}/login"), vec![], vec![]).await.2.contains(">Se connecter avec auth.example</a>"));
        assert_eq!(http("POST", format!("{host}/api/login"), vec![json()], password).await.0, 200);
        let _ = std::fs::remove_dir_all(root);
    }
}
