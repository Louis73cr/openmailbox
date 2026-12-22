//! The mail-web JSON RPC, spoken to the in-process server (this computer) or to an Open Mailbox
//! server. There the desktop is a pure client: accounts, passwords and mail stay on the server,
//! signed in with a server user (session token) or OIDC (authorization code + PKCE, loopback).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine as _;
use mail_ffi::CoreEvent;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest;
use zeroize::Zeroizing;

/// A token or key held in memory, wiped on drop.
type Secret = Zeroizing<String>;

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/tmp".into())
}

/// mail-web's single user in local mode.
pub(crate) const LOCAL_USER: &str = "local";

pub fn data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".local/share")).join("openmailbox")
}

pub(crate) fn settings_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
        .join("openmailbox/settings.json")
}

pub fn downloads_dir() -> PathBuf {
    Command::new("xdg-user-dir")
        .arg("DOWNLOAD")
        .output()
        .ok()
        .map(|output| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()))
        .filter(|dir| dir.is_dir())
        .unwrap_or_else(|| home().join("Downloads"))
}

/// A link in the browser, a file in its app. Through GTK's launchers (desktop portal + activation
/// token), so the browser comes to the front: from `xdg-open`, Wayland let the tab open behind,
/// unseen. Callable from any thread.
pub fn open_externally(target: &str) {
    use gtk::prelude::*;
    let target = target.to_owned();
    gtk::glib::MainContext::default().invoke(move || {
        let window = gtk::gio::Application::default().and_downcast::<gtk::Application>().and_then(|app| app.active_window());
        let fallback = target.clone();
        let done = move |result: Result<(), gtk::glib::Error>| {
            if result.is_err() {
                let _ = Command::new("xdg-open").arg(&fallback).status();
            }
        };
        if target.contains(':') && !target.starts_with('/') {
            gtk::UriLauncher::new(&target).launch(window.as_ref(), gtk::gio::Cancellable::NONE, done);
        } else {
            gtk::FileLauncher::new(Some(&gtk::gio::File::for_path(&target))).launch(window.as_ref(), gtk::gio::Cancellable::NONE, done);
        }
    });
}

/// `server: None` keeps the mail on this computer.
#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Settings {
    pub server: Option<String>,
    /// Signed in as a server user.
    pub session_token: Option<String>,
    /// Signed in with the server's OIDC provider.
    pub client_id: Option<String>,
    pub token_endpoint: Option<String>,
    pub refresh_token: Option<String>,
    /// The keyring could not be read at load: `refresh_token: None` then means "unknown", and
    /// `save` must not delete the stored token.
    #[serde(skip)]
    keyring_unread: bool,
}

/// Returned when the server no longer accepts our credentials: sign in again.
pub const SIGNED_OUT: &str = "Session expirée : reconnectez-vous au serveur";
/// The server or its sign-in provider cannot be reached (no network yet after a wake-up, DNS,
/// outage): the session is kept and the next request tries again.
pub const OFFLINE: &str = "Serveur injoignable : nouvel essai dès que le réseau revient";

const KEYRING_ATTRS: [(&str, &str); 2] = [("application", "fr.croci.openmailbox"), ("kind", "oidc-refresh-token")];

/// Runs a keyring future on one runtime kept for the whole process, from a plain thread (callers
/// may already sit inside a runtime). The D-Bus connection's tasks live on that runtime: a
/// runtime per call left the next call waiting forever on a connection whose runtime was gone,
/// which lost rotated refresh tokens and froze every request behind the token lock. 5 s at most.
pub(crate) fn keyring<T: Send>(f: impl std::future::Future<Output = oo7::Result<T>> + Send) -> Option<T> {
    static RUNTIME: std::sync::LazyLock<Option<tokio::runtime::Runtime>> = std::sync::LazyLock::new(|| {
        tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name("keyring").enable_all().build().ok()
    });
    let runtime = RUNTIME.as_ref()?;
    std::thread::scope(|s| {
        s.spawn(|| match runtime.block_on(async { tokio::time::timeout(Duration::from_secs(5), f).await }) {
            Ok(result) => result.ok(),
            Err(_) => {
                eprintln!("keyring: no answer after 5 s");
                None
            }
        })
        .join()
        .ok()
        .flatten()
    })
}

/// `None` when the keyring is unavailable (headless, locked, not ready), `Some(None)` when it
/// holds no token.
fn keyring_get() -> Option<Option<String>> {
    let secret = keyring(async {
        let items = oo7::Keyring::new().await?.search_items(&KEYRING_ATTRS).await?;
        match items.first() {
            Some(item) => Ok(Some(item.secret().await?)),
            None => Ok(None),
        }
    })?;
    Some(secret.and_then(|secret| String::from_utf8(secret.as_bytes().to_vec()).ok()))
}

/// `false` when the keyring is unavailable. `None` removes the entry.
fn keyring_set(token: Option<&str>) -> bool {
    keyring(async {
        let keyring = oo7::Keyring::new().await?;
        match token {
            Some(t) => keyring.create_item("Open Mailbox refresh token", &KEYRING_ATTRS, oo7::Secret::text(t), true).await,
            None => keyring.delete(&KEYRING_ATTRS).await,
        }
    })
    .is_some()
}

impl Settings {
    /// The saved settings without the keyring (instant, safe on the main loop): which server,
    /// how, but no refresh token. `None` on first launch.
    pub fn without_secrets() -> Option<Settings> {
        let mut settings: Settings = serde_json::from_slice(&std::fs::read(settings_path()).ok()?).ok()?;
        settings.refresh_token = None;
        settings.session_token = None;
        Some(settings)
    }

    /// `None` on first launch.
    pub fn load() -> Option<Settings> {
        let mut settings: Settings = serde_json::from_slice(&std::fs::read(settings_path()).ok()?).ok()?;
        if settings.refresh_token.is_some() {
            // Token still in the file (old version, or no keyring last time): move it if we can.
            if keyring_set(settings.refresh_token.as_deref()) {
                settings.save();
            }
        } else if settings.token_endpoint.is_some() {
            match keyring_get() {
                Some(token) => settings.refresh_token = token,
                None => settings.keyring_unread = true,
            }
        }
        Some(settings)
    }

    /// What `save` writes to the keyring (`None` = leave it alone). A token the keyring failed
    /// to give us at load is not deleted just because it is missing from memory.
    fn keyring_write(&self) -> Option<Option<&str>> {
        match (&self.refresh_token, self.keyring_unread) {
            (None, true) => None,
            (token, _) => Some(token.as_deref()),
        }
    }

    /// The refresh token goes to the keyring; the 0600 file keeps it only when there is no keyring.
    pub fn save(&self) {
        let mut on_disk = self.clone();
        if let Some(token) = self.keyring_write()
            && keyring_set(token)
        {
            on_disk.refresh_token = None;
        }
        let path = settings_path();
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        let _ = std::fs::write(&path, serde_json::to_vec_pretty(&on_disk).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

struct Tokens {
    access: Secret,
    refresh: Option<Secret>,
    expires: Instant,
}

enum Auth {
    /// The in-process server's launch token.
    Cookie(Secret),
    Session(Secret),
    Oidc { client_id: String, token_endpoint: String, tokens: Mutex<Tokens> },
}

pub struct Client {
    pub base: String,
    auth: Auth,
    agent: ureq::Agent,
    _runtime: Option<tokio::runtime::Runtime>,
}

fn agent(timeout: Option<Duration>) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder().client_cert(client_cert_path().and_then(|path| load_client_cert(&path).ok())).build();
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(timeout)
        .user_agent("OpenMailbox-desktop")
        .tls_config(tls)
        .build()
        .into()
}

/// The mTLS certificate shown to the server (its firewall then skips the anti-bot check): the
/// path of a PEM file, kept apart from settings.json so signing out keeps it.
pub fn client_cert_path() -> Option<PathBuf> {
    let text = std::fs::read_to_string(settings_path().with_file_name("client-cert")).ok()?;
    Some(PathBuf::from(text.trim())).filter(|path| !path.as_os_str().is_empty())
}

/// `None` removes it. Checked first: a file without certificate or key is refused.
pub fn set_client_cert(path: Option<&std::path::Path>) -> Result<(), String> {
    let file = settings_path().with_file_name("client-cert");
    match path {
        Some(path) => {
            load_client_cert(path)?;
            let _ = std::fs::create_dir_all(file.parent().unwrap());
            std::fs::write(file, path.to_string_lossy().as_bytes()).map_err(|e| e.to_string())
        }
        None => std::fs::remove_file(file).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e.to_string()) }),
    }
}

/// Certificate chain and private key from one PEM file, or the key next to it (`.key`).
fn load_client_cert(path: &std::path::Path) -> Result<ureq::tls::ClientCert, String> {
    use ureq::tls::{PemItem, parse_pem};
    let mut pem = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if let Ok(key) = std::fs::read(path.with_extension("key")) {
        pem.push(b'\n');
        pem.extend(key);
    }
    let (mut chain, mut key) = (Vec::new(), None);
    for item in parse_pem(&pem) {
        match item.map_err(|e| e.to_string())? {
            PemItem::Certificate(cert) => chain.push(cert),
            PemItem::PrivateKey(found) => key = key.or(Some(found)),
            _ => {}
        }
    }
    let key = key.ok_or("pas de clé privée (PEM non chiffré) dans le fichier ni à côté (.key)")?;
    if chain.is_empty() {
        return Err("pas de certificat dans le fichier".into());
    }
    Ok(ureq::tls::ClientCert::new_with_certs(&chain, key))
}

type Response = ureq::http::Response<ureq::Body>;

fn read_error(mut response: Response) -> String {
    let status = response.status();
    let text = response.body_mut().read_to_string().unwrap_or_default();
    match serde_json::from_str::<mail_ffi::CoreError>(&text) {
        Ok(error) => error.to_string(),
        Err(_) if text.is_empty() => format!("HTTP {status}"),
        Err(_) => text,
    }
}

/// The error says whether the provider refused the grant (`true`: sign in again) or could not
/// be reached or answered (`false`: try later, the refresh token is still good).
fn token_request(token_endpoint: &str, form: &[(&str, &str)]) -> Result<Tokens, (bool, String)> {
    let mut response = agent(Some(Duration::from_secs(30)))
        .post(token_endpoint)
        .send_form(form.iter().copied())
        .map_err(|e| (false, e.to_string()))?;
    let status = response.status();
    if !status.is_success() {
        return Err((status.is_client_error() && status != 429, read_error(response)));
    }
    let body: Value = response.body_mut().read_json().map_err(|e| (false, e.to_string()))?;
    Ok(Tokens {
        access: Secret::new(body["access_token"].as_str().ok_or((false, "no access_token".to_owned()))?.to_owned()),
        refresh: body["refresh_token"].as_str().map(|t| Secret::new(t.to_owned())),
        expires: Instant::now() + Duration::from_secs(body["expires_in"].as_u64().unwrap_or(300)),
    })
}

impl Client {
    /// Starts the mail core here, behind 127.0.0.1 and a per-launch token. With the vault's
    /// `(database, passwords)` keys, both are encrypted (a plaintext database is converted first).
    pub fn local(keys: Option<(&[u8; 32], &[u8; 32])>) -> Result<Client, String> {
        if let Some((database_key, secrets_key)) = keys {
            let user_dir = data_dir().join(LOCAL_USER);
            crate::vault::migrate_secrets(&data_dir(), &user_dir, secrets_key)?;
            // Same path mail-web opens (`<data>/<user>/mail`): MailCore keeps one core per directory,
            // so mail-web gets this encrypted one. Opening here also runs the plaintext → SQLCipher
            // conversion before the window, not inside an RPC with a timeout.
            std::fs::create_dir_all(user_dir.join("mail")).map_err(|e| e.to_string())?;
            mail_ffi::MailCore::open_encrypted(user_dir.join("mail").to_string_lossy().into_owned(), Some(database_key.to_vec()))
                .map_err(|e| e.to_string())?;
        }
        let token = random_token()?;
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).expect("bind 127.0.0.1");
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let router = mail_web::router(mail_web::Options {
            data_dir: data_dir(),
            single_user: Some(LOCAL_USER.into()),
            access_token: Some(token.to_string()),
            vault_key: keys.map(|(_, secrets_key)| *secrets_key),
            ..mail_web::Options::default()
        })?;
        runtime.spawn(async move {
            if let Err(error) = mail_web::serve(listener, router).await {
                eprintln!("mail server stopped: {error}");
            }
        });
        Ok(Client { base, auth: Auth::Cookie(token), agent: agent(Some(Duration::from_secs(120))), _runtime: Some(runtime) })
    }

    /// A signed-in server from the saved settings.
    pub fn remote(settings: &Settings) -> Option<Client> {
        let base = settings.server.clone()?.trim_end_matches('/').to_owned();
        if let Some(token) = &settings.session_token {
            let auth = Auth::Session(Secret::new(token.clone()));
            return Some(Client { base, auth, agent: agent(Some(Duration::from_secs(120))), _runtime: None });
        }
        Some(Client {
            base,
            auth: Auth::Oidc {
                client_id: settings.client_id.clone()?,
                token_endpoint: settings.token_endpoint.clone()?,
                tokens: Mutex::new(Tokens {
                    access: Secret::default(),
                    refresh: settings.refresh_token.clone().map(Secret::new),
                    expires: Instant::now(),
                }),
            },
            agent: agent(Some(Duration::from_secs(120))),
            _runtime: None,
        })
    }

    pub fn is_remote(&self) -> bool {
        !matches!(self.auth, Auth::Cookie(_))
    }

    /// Ends the server session (an OIDC sign-in just forgets its tokens).
    pub fn logout(&self) {
        if let Auth::Session(token) = &self.auth {
            let _ = self.agent.post(format!("{}/api/logout", self.base)).header("authorization", &*Secret::new(format!("Bearer {}", **token))).send_empty();
        }
    }

    fn auth_header(&self, force_refresh: bool) -> Result<(&'static str, Secret), String> {
        let (client_id, token_endpoint, tokens) = match &self.auth {
            Auth::Cookie(token) => return Ok(("cookie", Secret::new(format!("omw_token={}", **token)))),
            Auth::Session(token) => return Ok(("authorization", Secret::new(format!("Bearer {}", **token)))),
            Auth::Oidc { client_id, token_endpoint, tokens } => (client_id, token_endpoint, tokens),
        };
        let mut tokens = tokens.lock().unwrap();
        if force_refresh || tokens.expires < Instant::now() + Duration::from_secs(30) {
            // The keyring may not have been ready at launch (session just opened): ask it again.
            if tokens.refresh.is_none() {
                let settings = Settings::load().unwrap_or_default();
                if settings.keyring_unread {
                    return Err("Trousseau de clés pas encore disponible : nouvel essai dans un instant".into());
                }
                tokens.refresh = settings.refresh_token.map(Secret::new);
            }
            let refresh = tokens.refresh.clone().ok_or_else(|| {
                eprintln!("no refresh token (keyring unreadable or never saved)");
                SIGNED_OUT
            })?;
            let fresh = token_request(
                token_endpoint,
                &[("grant_type", "refresh_token"), ("refresh_token", &*refresh), ("client_id", client_id)],
            )
            .map_err(|(refused, error)| {
                eprintln!("token refresh failed: {error}");
                if refused { SIGNED_OUT } else { OFFLINE }.to_owned()
            })?;
            if fresh.refresh.is_some() && fresh.refresh != tokens.refresh {
                let mut settings = Settings::load().unwrap_or_default();
                settings.refresh_token = fresh.refresh.as_deref().cloned();
                settings.save();
            }
            let refresh = fresh.refresh.clone().or(tokens.refresh.take());
            *tokens = Tokens { refresh, ..fresh };
        }
        Ok(("authorization", Secret::new(format!("Bearer {}", *tokens.access))))
    }

    /// The header and claims of the current OIDC access token (public parts, not verified).
    fn token_parts(&self) -> Option<(Value, Value, usize)> {
        let Auth::Oidc { tokens, .. } = &self.auth else { return None };
        let access = tokens.lock().unwrap().access.clone();
        let decode = |part: Option<&str>| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(part.unwrap_or_default().trim_end_matches('='))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .unwrap_or_default()
        };
        let mut parts = access.split('.');
        Some((decode(parts.next()), decode(parts.next()), access.split('.').count()))
    }

    /// Who is signed in, as the provider names them (OIDC); `None` for a server session.
    pub fn identity(&self) -> Option<String> {
        let (_, claims, _) = self.token_parts()?;
        ["email", "preferred_username", "name", "sub"].iter().find_map(|key| claims[key].as_str().map(str::to_owned))
    }

    pub fn is_oidc(&self) -> bool {
        matches!(self.auth, Auth::Oidc { .. })
    }

    /// The access token's public header and issuer/audience, for the log (no signature, no secret).
    fn token_summary(&self) -> String {
        let Some((header, claims, count)) = self.token_parts() else { return "session".into() };
        format!(
            "kid {} alg {} iss {} aud {}, {} parts",
            header["kid"], header["alg"], claims["iss"], claims["aud"], count
        )
    }

    /// Sends with the credentials, once more with a refreshed token after a 401.
    fn request(&self, send: impl Fn(&str, &str) -> Result<Response, ureq::Error>) -> Result<Response, String> {
        let (name, value) = self.auth_header(false)?;
        let mut response = send(name, &value).map_err(|e| e.to_string())?;
        if response.status() == 401 && matches!(self.auth, Auth::Oidc { .. }) {
            let (name, value) = self.auth_header(true)?;
            response = send(name, &value).map_err(|e| e.to_string())?;
        }
        if response.status() == 401 && self.is_remote() {
            eprintln!("server refused the session: {} (token {})", read_error(response), self.token_summary());
            return Err(SIGNED_OUT.into());
        }
        Ok(response)
    }

    pub fn call<T: DeserializeOwned>(&self, method: &str, args: Value) -> Result<T, String> {
        let url = format!("{}/api/rpc/{method}", self.base);
        let mut response = self.request(|name, value| self.agent.post(&url).header(name, value).send_json(&args))?;
        if !response.status().is_success() {
            return Err(read_error(response));
        }
        let body = response.body_mut().with_config().limit(64 << 20).read_to_string().map_err(|e| e.to_string())?;
        parse_reply(&body)
    }

    /// A public image through the server's proxy (`/api/image`); `None` when there is none.
    pub fn image(&self, image_url: &str) -> Option<Vec<u8>> {
        let mut url = url::Url::parse(&format!("{}/api/image", self.base)).ok()?;
        url.query_pairs_mut().append_pair("url", image_url);
        let mut response = self.request(|name, value| self.agent.get(url.as_str()).header(name, value).call()).ok()?;
        if response.status() != 200 {
            return None;
        }
        response.body_mut().with_config().limit(2 << 20).read_to_vec().ok()
    }

    /// Copies a file to the server's uploads; drafts attach that path.
    pub fn upload(&self, path: &std::path::Path) -> Result<String, String> {
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut url = url::Url::parse(&format!("{}/api/upload", self.base)).map_err(|e| e.to_string())?;
        url.query_pairs_mut().append_pair("name", &name);
        let mut response = self.request(|header, value| self.agent.post(url.as_str()).header(header, value).send(&bytes[..]))?;
        if !response.status().is_success() {
            return Err(read_error(response));
        }
        let body: Value = response.body_mut().read_json().map_err(|e| e.to_string())?;
        body["path"].as_str().map(str::to_owned).ok_or_else(|| "no path".into())
    }

    /// Saves an attachment in Downloads (never overwriting) and returns its path.
    pub fn download(&self, email_id: &str, index: u32) -> Result<PathBuf, String> {
        let url = format!("{}/api/attachment/{email_id}/{index}", self.base);
        let mut response = self.request(|name, value| self.agent.get(&url).header(name, value).call())?;
        if !response.status().is_success() {
            return Err(read_error(response));
        }
        let name = response
            .headers()
            .get("content-disposition")
            .and_then(|value| value.to_str().ok())
            .and_then(attachment_name)
            .unwrap_or_else(|| "piece-jointe".into());
        let bytes = response.body_mut().with_config().limit(200 * 1024 * 1024).read_to_vec().map_err(|e| e.to_string())?;
        let directory = downloads_dir();
        let _ = std::fs::create_dir_all(&directory);
        let (stem, extension) = match name.rsplit_once('.') {
            Some((stem, extension)) => (stem.to_owned(), format!(".{extension}")),
            None => (name.clone(), String::new()),
        };
        let mut path = directory.join(&name);
        for copy in 1.. {
            if !path.exists() {
                break;
            }
            path = directory.join(format!("{stem} ({copy}){extension}"));
        }
        std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
        Ok(path)
    }

    /// Forwards the server's events until the receiver is gone, reconnecting after errors.
    pub fn events(self: std::sync::Arc<Self>, sender: async_channel::Sender<CoreEvent>) {
        std::thread::spawn(move || {
            let streaming = agent(None);
            let mut lost = false;
            while !sender.is_closed() {
                let url = format!("{}/api/events", self.base);
                if let Ok(response) = self.request(|name, value| streaming.get(&url).header(name, value).call())
                    && response.status().is_success()
                {
                    // Back after a cut (sleep, network): what changed meanwhile is fetched again.
                    if std::mem::take(&mut lost) && sender.send_blocking(CoreEvent::AccountsChanged).is_err() {
                        return;
                    }
                    for line in BufReader::new(response.into_body().into_reader()).lines() {
                        let Ok(line) = line else { break };
                        if let Some(event) = line.strip_prefix("data:").and_then(|data| serde_json::from_str(data.trim()).ok())
                            && sender.send_blocking(event).is_err()
                        {
                            return;
                        }
                    }
                }
                lost = true;
                std::thread::sleep(Duration::from_secs(5));
            }
        });
    }
}

fn get_json(url: &str) -> Result<Value, String> {
    let mut response = agent(Some(Duration::from_secs(30))).get(url).call().map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(read_error(response));
    }
    response.body_mut().read_json().map_err(|e| e.to_string())
}

pub fn normalize_server(server: &str) -> String {
    let server = server.trim().trim_end_matches('/');
    if server.contains("://") { server.to_owned() } else { format!("https://{server}") }
}

/// What `/.well-known/openmailbox` says about a server.
#[derive(Debug, PartialEq)]
pub struct ServerInfo {
    pub name: String,
    pub protocol_version: String,
    pub server_version: String,
    /// Server users with a name and password.
    pub password: bool,
    /// The OIDC provider `(issuer, client_id)`.
    pub oidc: Option<(String, String)>,
}

/// HTTPS, except on this machine.
pub fn secure_enough(server: &str) -> bool {
    let Ok(url) = url::Url::parse(server) else { return false };
    url.scheme() == "https"
        || (url.scheme() == "http" && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
}

fn parse_server_info(body: &Value) -> Option<ServerInfo> {
    if body["protocol"].as_str() != Some("openmailbox") {
        return None;
    }
    let text = |value: &Value| value.as_str().map(str::to_owned).or_else(|| value.as_u64().map(|n| n.to_string()));
    let auth = &body["auth"];
    // `auth` as a list of methods or as `{method: true}`.
    let offers = |method: &str| auth.as_array().is_some_and(|list| list.iter().any(|m| m == method)) || auth[method].as_bool() == Some(true);
    let oidc = &body["oidc"];
    Some(ServerInfo {
        name: text(&body["name"]).unwrap_or_default(),
        protocol_version: text(&body["version"])?,
        server_version: text(&body["server_version"]).unwrap_or_default(),
        password: offers("password"),
        oidc: oidc["issuer"]
            .as_str()
            .zip(oidc["clientId"].as_str().or(oidc["client_id"].as_str()))
            .map(|(issuer, client)| (issuer.to_owned(), client.to_owned())),
    })
}

/// Checks that `server` is an Open Mailbox server before anything is sent to it.
pub fn server_info(server: &str) -> Result<ServerInfo, String> {
    if !secure_enough(server) {
        return Err("Le serveur doit être en HTTPS (sauf sur cet ordinateur).".into());
    }
    let body = get_json(&format!("{server}/.well-known/openmailbox")).map_err(|e| format!("Ce n'est pas un serveur Open Mailbox ({e})"))?;
    let info = parse_server_info(&body).ok_or("Ce n'est pas un serveur Open Mailbox (réponse inattendue)")?;
    if info.protocol_version != "1" {
        return Err(format!("Protocole Open Mailbox v{} non pris en charge : mettez l'application à jour", info.protocol_version));
    }
    Ok(info)
}

/// Signs in as a server user.
pub fn password_login(server: &str, username: &str, password: &str) -> Result<Settings, String> {
    let mut response = agent(Some(Duration::from_secs(30)))
        .post(format!("{server}/api/login"))
        .send_json(json!({ "username": username, "password": password }))
        .map_err(|e| e.to_string())?;
    if response.status() == 401 {
        return Err("Nom d'utilisateur ou mot de passe incorrect".into());
    }
    if !response.status().is_success() {
        return Err(read_error(response));
    }
    let body: Value = response.body_mut().read_json().map_err(|e| e.to_string())?;
    Ok(Settings {
        server: Some(server.to_owned()),
        session_token: Some(body["token"].as_str().ok_or("no token")?.to_owned()),
        ..Settings::default()
    })
}

/// 32 random bytes, base64url (PKCE verifier, OAuth state, launch token).
fn random_token() -> Result<Secret, String> {
    let bytes = mail_crypto::random_key().map_err(|e| e.to_string())?;
    Ok(Secret::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes.as_slice())))
}

/// Signs in with the server's OIDC provider in the browser; the settings hold a refresh token.
pub fn oidc_login(server: &str, issuer: &str, client_id: &str) -> Result<Settings, String> {
    let discovery = get_json(&format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/')))?;
    let authorize = discovery["authorization_endpoint"].as_str().ok_or("authorization_endpoint manquant")?;
    let token_endpoint = discovery["token_endpoint"].as_str().ok_or("token_endpoint manquant")?;

    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let redirect = format!("http://127.0.0.1:{}/callback", listener.local_addr().unwrap().port());
    let verifier = random_token()?;
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes()));
    let state = random_token()?;
    let mut url = url::Url::parse(authorize).map_err(|e| e.to_string())?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", &redirect)
        .append_pair("scope", "openid profile email offline_access")
        .append_pair("state", &state)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");
    open_externally(url.as_str());

    let code = wait_for_code(&listener, &state)?;
    let tokens = token_request(
        token_endpoint,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &redirect),
            ("client_id", client_id),
            ("code_verifier", &*verifier),
        ],
    )
    .map_err(|(_, error)| error)?;
    Ok(Settings {
        server: Some(server.to_owned()),
        session_token: None,
        client_id: Some(client_id.to_owned()),
        token_endpoint: Some(token_endpoint.to_owned()),
        refresh_token: Some(tokens.refresh.as_deref().cloned().ok_or("le fournisseur n'a pas donné de refresh token (scope offline_access)")?),
        ..Settings::default()
    })
}

/// The browser comes back to `/callback?code=…&state=…`; 5 minutes to sign in.
fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String, String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Err("connexion expirée".into()),
            Err(error) => return Err(error.to_string()),
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut line = String::new();
        let _ = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?).take(8192).read_line(&mut line);
        let path = line.split_whitespace().nth(1).unwrap_or("/");
        let Ok(url) = url::Url::parse(&format!("http://127.0.0.1{path}")) else { continue };
        if url.path() != "/callback" {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
            continue;
        }
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        let result = match (query.get("code"), query.get("state"), query.get("error")) {
            (Some(code), Some(given), _) if given == state => Ok(code.clone()),
            (_, _, Some(error)) => Err(format!("connexion refusée : {error}")),
            _ => Err("réponse de connexion invalide".into()),
        };
        let html = callback_page(result.is_ok());
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
            html.len()
        );
        return result;
    }
}

/// What the browser shows once back from the sign-in: the app icon, a badge that pops in.
fn callback_page(ok: bool) -> String {
    let logo = base64::engine::general_purpose::STANDARD.encode(include_bytes!("logo.png"));
    let (color, mark, title, text) = if ok {
        ("#34c759", "M7 12.5l3.2 3.2L17 9", "Connexion réussie", "Vous pouvez fermer cet onglet et revenir à Open Mailbox.")
    } else {
        ("#ff3b30", "M8.5 8.5l7 7M15.5 8.5l-7 7", "La connexion a échoué", "Revenez à Open Mailbox pour réessayer.")
    };
    format!(
        "<!doctype html><html lang=fr><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><title>Open Mailbox</title>\
         <link rel=icon href=\"data:image/png;base64,{logo}\">\
         <style>\
         body{{margin:0;min-height:100vh;display:grid;place-items:center;background:#fff;color:#1d1d1f;\
         font:17px/1.4 -apple-system,BlinkMacSystemFont,'SF Pro Text','Inter','Segoe UI',system-ui,sans-serif;-webkit-font-smoothing:antialiased}}\
         main{{text-align:center;padding:24px}}\
         .icon{{position:relative;width:112px;height:112px;margin:0 auto 28px;animation:pop .7s cubic-bezier(.34,1.56,.64,1) both}}\
         .icon img{{width:100%;height:100%;filter:drop-shadow(0 10px 24px rgba(0,122,255,.28))}}\
         .badge{{position:absolute;right:-6px;bottom:-6px;width:40px;height:40px;border-radius:50%;background:{color};\
         box-shadow:0 0 0 4px #fff;animation:pop .5s .45s cubic-bezier(.34,1.56,.64,1) both}}\
         .badge path{{stroke-dasharray:20;stroke-dashoffset:20;animation:draw .35s .8s ease-out forwards}}\
         h1{{font-size:28px;font-weight:600;letter-spacing:-.02em;margin:0 0 8px;animation:rise .6s .25s ease-out both}}\
         p{{margin:0;color:#86868b;animation:rise .6s .35s ease-out both}}\
         @keyframes pop{{from{{transform:scale(.4);opacity:0}}to{{transform:none;opacity:1}}}}\
         @keyframes rise{{from{{transform:translateY(8px);opacity:0}}to{{transform:none;opacity:1}}}}\
         @keyframes draw{{to{{stroke-dashoffset:0}}}}\
         @media(prefers-color-scheme:dark){{body{{background:#000;color:#f5f5f7}}.badge{{box-shadow:0 0 0 4px #000}}}}\
         @media(prefers-reduced-motion:reduce){{*{{animation:none!important}}.badge path{{stroke-dashoffset:0}}}}\
         </style>\
         <main><div class=icon><img src=\"data:image/png;base64,{logo}\" alt=\"\">\
         <svg class=badge viewBox=\"0 0 24 24\"><path d=\"{mark}\" fill=none stroke=#fff stroke-width=2.6 stroke-linecap=round stroke-linejoin=round/></svg></div>\
         <h1>{title}</h1><p>{text}</p></main>"
    )
}

/// `filename*=UTF-8''name%20x.pdf` as sent by mail-web.
pub fn attachment_name(disposition: &str) -> Option<String> {
    let encoded = disposition.split("filename*=UTF-8''").nth(1)?.split(';').next()?;
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?, 16)
        {
            decoded.push(byte);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let name = String::from_utf8_lossy(&decoded).replace(['/', '\\', '\0'], "_");
    (!name.is_empty() && !name.starts_with('.')).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::{Settings, attachment_name, load_client_cert};

    /// A throwaway self-signed test certificate (CN=test-client), no real use.
    const TEST_CERT: &str = "-----BEGIN CERTIFICATE-----
MIIBgjCCASegAwIBAgIUCsvTQPPJGjIyWSX+YuID1ITrpbwwCgYIKoZIzj0EAwIw
FjEUMBIGA1UEAwwLdGVzdC1jbGllbnQwHhcNMjYxMjIyMTUwMDI2WhcNMzYxMjE5
MTUwMDI2WjAWMRQwEgYDVQQDDAt0ZXN0LWNsaWVudDBZMBMGByqGSM49AgEGCCqG
SM49AwEHA0IABPQeGAVcs6/h9no3BL58lSTUB/fDQi2MLrvzEPHMikjY+3x+vLg8
mqCxJG8Nge7yiL7Muh0mba+ePZktkWlSURKjUzBRMB0GA1UdDgQWBBSsVNUUI35B
6TuNuy6UQy2lb/Qw7jAfBgNVHSMEGDAWgBSsVNUUI35B6TuNuy6UQy2lb/Qw7jAP
BgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0kAMEYCIQD1W4Bwo8QormQwPg6D
o6RU8ZgpMUS+kj+I/Mi1S7EeZgIhAM6yasdPIOJ520FyEdi/EWpC7zXINuHkv6Qn
8/NHCKde
-----END CERTIFICATE-----";
    const TEST_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgi7yvErof75qUGG8p
jdYyV5nEWhsauuJgIrXRrIfNSMShRANCAAT0HhgFXLOv4fZ6NwS+fJUk1Af3w0It
jC678xDxzIpI2Pt8fry4PJqgsSRvDYHu8oi+zLodJm2vnj2ZLZFpUlES
-----END PRIVATE KEY-----";

    #[test]
    fn client_cert_reads_one_pem_or_the_key_next_to_it() {
        let dir = std::env::temp_dir().join(format!("omb-cert-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let both = dir.join("both.pem");
        std::fs::write(&both, format!("{TEST_CERT}\n{TEST_KEY}\n")).unwrap();
        assert!(load_client_cert(&both).is_ok());
        let crt = dir.join("louis-pc.crt");
        std::fs::write(&crt, TEST_CERT).unwrap();
        assert!(load_client_cert(&crt).unwrap_err().contains("clé privée"));
        std::fs::write(dir.join("louis-pc.key"), TEST_KEY).unwrap();
        assert!(load_client_cert(&crt).is_ok());
        let key_only = dir.join("key-only.pem");
        std::fs::write(&key_only, TEST_KEY).unwrap();
        assert!(load_client_cert(&key_only).unwrap_err().contains("certificat"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unread_keyring_token_is_never_deleted() {
        let mut settings = Settings { token_endpoint: Some("https://idp/token".into()), keyring_unread: true, ..Settings::default() };
        // Keyring failed at load: saving an unrelated setting leaves the stored token alone.
        assert_eq!(settings.keyring_write(), None);
        // A token set since then (refresh) is still written.
        settings.refresh_token = Some("t".into());
        assert_eq!(settings.keyring_write(), Some(Some("t")));
        // Keyring read fine and holds nothing (or signed out): `None` deletes as before.
        let settings = Settings { refresh_token: None, ..Settings::default() };
        assert_eq!(settings.keyring_write(), Some(None));
        // The flag is runtime state only.
        assert!(!serde_json::to_string(&Settings { keyring_unread: true, ..Settings::default() }).unwrap().contains("keyring"));
    }

    #[test]
    fn local_mode_encrypts_database_and_passwords() {
        let dir = std::env::temp_dir().join(format!("omb-desktop-local-{}", uuid::Uuid::new_v4().simple()));
        // SAFETY: the only test reading XDG_DATA_HOME.
        unsafe { std::env::set_var("XDG_DATA_HOME", &dir) };
        let user = super::data_dir().join(super::LOCAL_USER);
        std::fs::create_dir_all(&user).unwrap();
        std::fs::write(user.join("secrets.json"), br#"{"acc":"imap pw"}"#).unwrap();
        let (database, secrets) = (mail_crypto::random_key().unwrap(), mail_crypto::random_key().unwrap());
        let client = super::Client::local(Some((&database, &secrets))).unwrap();
        // mail-web got the encrypted core and the vault key: the stored password is still there.
        assert!(client.call::<bool>("hasSecret", serde_json::json!(["acc"])).unwrap());
        assert!(client.call::<Vec<mail_ffi::Account>>("listAccounts", serde_json::json!([])).unwrap().is_empty());
        assert!(!user.join("secrets.json").exists());
        assert!(!dir.join("openmailbox/vault.key").exists(), "no key file next to the data");
        let header = std::fs::read(user.join("mail/mail.db")).unwrap();
        assert!(!header.starts_with(b"SQLite format 3"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn checks_open_mailbox_servers() {
        use super::{ServerInfo, parse_server_info, secure_enough};
        assert!(secure_enough("https://mail.example.fr") && secure_enough("http://localhost:8080") && secure_enough("http://127.0.0.1"));
        assert!(!secure_enough("http://mail.example.fr") && !secure_enough("mail.example.fr"));
        let body = serde_json::json!({
            "protocol": "openmailbox", "version": "1", "name": "Maison", "server_version": "0.4.0",
            "capabilities": ["sync"], "auth": ["password", "oidc"],
            "oidc": { "issuer": "https://id.example.fr", "clientId": "omb" }
        });
        assert_eq!(
            parse_server_info(&body),
            Some(ServerInfo {
                name: "Maison".into(),
                protocol_version: "1".into(),
                server_version: "0.4.0".into(),
                password: true,
                oidc: Some(("https://id.example.fr".into(), "omb".into())),
            })
        );
        assert!(!parse_server_info(&serde_json::json!({ "protocol": "openmailbox", "version": 1, "auth": { "password": false } })).unwrap().password);
        assert_eq!(parse_server_info(&serde_json::json!({ "status": "ok" })), None);
    }

    #[test]
    fn decodes_attachment_names() {
        assert_eq!(attachment_name("inline; filename*=UTF-8''facture%20n%C2%B01.pdf").as_deref(), Some("facture n°1.pdf"));
        assert_eq!(attachment_name("inline; filename*=UTF-8''..%2F..%2Fetc").as_deref(), None);
        assert_eq!(attachment_name("inline; filename*=UTF-8''a%2Fb").as_deref(), Some("a_b"));
        assert_eq!(attachment_name("inline").as_deref(), None);
    }
}

/// The server's JSON reply. A web page in its place is the anti-bot check (CrowdSec captcha) in
/// front of the server, which an app cannot pass.
fn parse_reply<T: DeserializeOwned>(body: &str) -> Result<T, String> {
    serde_json::from_str(body).map_err(|error| {
        if body.trim_start().starts_with('<') {
            "Le pare-feu du serveur demande une vérification anti-robot : ouvrez le site dans un navigateur, ou attendez qu'elle expire".into()
        } else {
            format!("Réponse illisible du serveur ({error})")
        }
    })
}

#[cfg(test)]
mod reply_tests {
    #[test]
    fn a_web_page_in_place_of_json_is_the_anti_bot_check() {
        assert_eq!(super::parse_reply::<Vec<u8>>("[1,2]").unwrap(), vec![1, 2]);
        assert!(super::parse_reply::<Vec<u8>>("<!DOCTYPE html><html>captcha").unwrap_err().contains("anti-robot"));
        assert!(super::parse_reply::<Vec<u8>>("").unwrap_err().contains("illisible"));
    }
}
