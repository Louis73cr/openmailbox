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

fn settings_path() -> PathBuf {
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

pub fn open_externally(target: &str) {
    let _ = Command::new("xdg-open").arg(target).spawn();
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
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(timeout)
        .user_agent("OpenMailbox-desktop")
        .build()
        .into()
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

fn token_request(token_endpoint: &str, form: &[(&str, &str)]) -> Result<Tokens, String> {
    let mut response = agent(Some(Duration::from_secs(30)))
        .post(token_endpoint)
        .send_form(form.iter().copied())
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(read_error(response));
    }
    let body: Value = response.body_mut().read_json().map_err(|e| e.to_string())?;
    Ok(Tokens {
        access: Secret::new(body["access_token"].as_str().ok_or("no access_token")?.to_owned()),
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
            let refresh = tokens.refresh.clone().ok_or_else(|| {
                eprintln!("no refresh token (keyring unreadable or never saved)");
                SIGNED_OUT
            })?;
            let fresh = token_request(
                token_endpoint,
                &[("grant_type", "refresh_token"), ("refresh_token", &*refresh), ("client_id", client_id)],
            )
            .map_err(|error| {
                eprintln!("token refresh failed: {error}");
                SIGNED_OUT.to_owned()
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

    /// Sends with the credentials, once more with a refreshed token after a 401.
    fn request(&self, send: impl Fn(&str, &str) -> Result<Response, ureq::Error>) -> Result<Response, String> {
        let (name, value) = self.auth_header(false)?;
        let mut response = send(name, &value).map_err(|e| e.to_string())?;
        if response.status() == 401 && matches!(self.auth, Auth::Oidc { .. }) {
            let (name, value) = self.auth_header(true)?;
            response = send(name, &value).map_err(|e| e.to_string())?;
        }
        if response.status() == 401 && self.is_remote() {
            eprintln!("server refused the session: {}", read_error(response));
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
        response.body_mut().read_json().map_err(|e| e.to_string())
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
            while !sender.is_closed() {
                let url = format!("{}/api/events", self.base);
                if let Ok(response) = self.request(|name, value| streaming.get(&url).header(name, value).call())
                    && response.status().is_success()
                {
                    for line in BufReader::new(response.into_body().into_reader()).lines() {
                        let Ok(line) = line else { break };
                        if let Some(event) = line.strip_prefix("data:").and_then(|data| serde_json::from_str(data.trim()).ok())
                            && sender.send_blocking(event).is_err()
                        {
                            return;
                        }
                    }
                }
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
    )?;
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

/// What the browser shows once back from the sign-in: the web app's look (src/theme.ts).
fn callback_page(ok: bool) -> String {
    let (color, mark, title, text) = if ok {
        ("#34c759", "M15 25l7 7 13-15", "Connexion réussie", "Vous pouvez fermer cet onglet et revenir à Open Mailbox.")
    } else {
        ("#d32f2f", "M17 17l16 16M33 17L17 33", "La connexion a échoué", "Revenez à Open Mailbox pour réessayer.")
    };
    format!(
        "<!doctype html><html lang=fr><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><title>Open Mailbox — {title}</title>\
         <style>body{{margin:0;min-height:100vh;display:grid;place-items:center;background:#f2f2f7;color:#1a1a1a;font:15px/1.45 system-ui,-apple-system,'Segoe UI',sans-serif}}\
         main{{background:#fff;border-radius:18px;padding:40px 36px;max-width:360px;text-align:center;box-shadow:0 8px 32px #0000001a}}\
         svg{{display:block;margin:0 auto 18px}}h1{{font-size:22px;margin:0 0 8px}}p{{margin:0;color:#555}}.brand{{margin-top:26px;font-size:13px;color:#888}}\
         @media(prefers-color-scheme:dark){{body{{background:#000;color:#f1f1f1}}main{{background:#1c1c1e}}p{{color:#aaa}}}}</style>\
         <main><svg width=64 height=64 viewBox=\"0 0 50 50\"><circle cx=25 cy=25 r=24 fill=\"{color}\"/><path d=\"{mark}\" fill=none stroke=#fff stroke-width=4.5 stroke-linecap=round stroke-linejoin=round/></svg>\
         <h1>{title}</h1><p>{text}</p><p class=brand>Open Mailbox</p></main>"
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
    use super::{Settings, attachment_name};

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
