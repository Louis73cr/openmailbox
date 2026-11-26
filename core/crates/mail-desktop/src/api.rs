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

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/tmp".into())
}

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
}

/// Returned when the server no longer accepts our credentials: sign in again.
pub const SIGNED_OUT: &str = "Session expirée : reconnectez-vous au serveur";

impl Settings {
    /// `None` on first launch.
    pub fn load() -> Option<Settings> {
        serde_json::from_slice(&std::fs::read(settings_path()).ok()?).ok()
    }

    // ponytail: refresh token in a 0600 file, move it to libsecret if the keyring matters.
    pub fn save(&self) {
        let path = settings_path();
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        let _ = std::fs::write(&path, serde_json::to_vec_pretty(self).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

struct Tokens {
    access: String,
    refresh: Option<String>,
    expires: Instant,
}

enum Auth {
    /// The in-process server's launch token.
    Cookie(String),
    Session(String),
    Oidc { client_id: String, token_endpoint: String, tokens: Mutex<Tokens> },
}

pub struct Client {
    base: String,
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
        access: body["access_token"].as_str().ok_or("no access_token")?.to_owned(),
        refresh: body["refresh_token"].as_str().map(str::to_owned),
        expires: Instant::now() + Duration::from_secs(body["expires_in"].as_u64().unwrap_or(300)),
    })
}

impl Client {
    /// Starts the mail core here, behind 127.0.0.1 and a per-launch token.
    pub fn local() -> Client {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).expect("bind 127.0.0.1");
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let router = mail_web::router(mail_web::Options {
            data_dir: data_dir(),
            web_dir: data_dir().join("no-web-ui"),
            user_header: String::new(),
            single_user: Some("local".into()),
            access_token: Some(token.clone()),
            oidc: None,
        });
        runtime.spawn(async move {
            if let Err(error) = mail_web::serve(listener, router).await {
                eprintln!("mail server stopped: {error}");
            }
        });
        Client { base, auth: Auth::Cookie(token), agent: agent(Some(Duration::from_secs(120))), _runtime: Some(runtime) }
    }

    /// A signed-in server from the saved settings.
    pub fn remote(settings: &Settings) -> Option<Client> {
        let base = settings.server.clone()?.trim_end_matches('/').to_owned();
        if let Some(token) = &settings.session_token {
            let auth = Auth::Session(token.clone());
            return Some(Client { base, auth, agent: agent(Some(Duration::from_secs(120))), _runtime: None });
        }
        Some(Client {
            base,
            auth: Auth::Oidc {
                client_id: settings.client_id.clone()?,
                token_endpoint: settings.token_endpoint.clone()?,
                tokens: Mutex::new(Tokens {
                    access: String::new(),
                    refresh: settings.refresh_token.clone(),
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
            let _ = self.agent.post(format!("{}/api/logout", self.base)).header("authorization", format!("Bearer {token}")).send_empty();
        }
    }

    fn auth_header(&self, force_refresh: bool) -> Result<(&'static str, String), String> {
        let (client_id, token_endpoint, tokens) = match &self.auth {
            Auth::Cookie(token) => return Ok(("cookie", format!("omw_token={token}"))),
            Auth::Session(token) => return Ok(("authorization", format!("Bearer {token}"))),
            Auth::Oidc { client_id, token_endpoint, tokens } => (client_id, token_endpoint, tokens),
        };
        let mut tokens = tokens.lock().unwrap();
        if force_refresh || tokens.expires < Instant::now() + Duration::from_secs(30) {
            let refresh = tokens.refresh.clone().ok_or(SIGNED_OUT)?;
            let fresh = token_request(
                token_endpoint,
                &[("grant_type", "refresh_token"), ("refresh_token", &refresh), ("client_id", client_id)],
            )
            .map_err(|_| SIGNED_OUT.to_owned())?;
            if fresh.refresh.is_some() && fresh.refresh != tokens.refresh {
                let mut settings = Settings::load().unwrap_or_default();
                settings.refresh_token = fresh.refresh.clone();
                settings.save();
            }
            let refresh = fresh.refresh.clone().or(tokens.refresh.take());
            *tokens = Tokens { refresh, ..fresh };
        }
        Ok(("authorization", format!("Bearer {}", tokens.access)))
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

/// The server's OIDC provider `(issuer, client_id)`, if it has one; errors when it isn't a server.
pub fn auth_config(server: &str) -> Result<Option<(String, String)>, String> {
    let config = get_json(&format!("{server}/api/auth-config"))
        .map_err(|e| format!("Ce n'est pas un serveur Open Mailbox ({e})"))?;
    Ok(config["oidc"]["issuer"].as_str().zip(config["oidc"]["clientId"].as_str()).map(|(i, c)| (i.to_owned(), c.to_owned())))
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

/// Signs in with the server's OIDC provider in the browser; the settings hold a refresh token.
pub fn oidc_login(server: &str, issuer: &str, client_id: &str) -> Result<Settings, String> {
    let discovery = get_json(&format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/')))?;
    let authorize = discovery["authorization_endpoint"].as_str().ok_or("authorization_endpoint manquant")?;
    let token_endpoint = discovery["token_endpoint"].as_str().ok_or("token_endpoint manquant")?;

    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let redirect = format!("http://127.0.0.1:{}/callback", listener.local_addr().unwrap().port());
    let verifier = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes()));
    let state = uuid::Uuid::new_v4().simple().to_string();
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
            ("code_verifier", &verifier),
        ],
    )?;
    Ok(Settings {
        server: Some(server.to_owned()),
        session_token: None,
        client_id: Some(client_id.to_owned()),
        token_endpoint: Some(token_endpoint.to_owned()),
        refresh_token: Some(tokens.refresh.ok_or("le fournisseur n'a pas donné de refresh token (scope offline_access)")?),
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
        let page = if result.is_ok() {
            "Connexion réussie, vous pouvez fermer cet onglet et revenir à Open Mailbox."
        } else {
            "La connexion a échoué, revenez à Open Mailbox."
        };
        let html = format!("<!doctype html><meta charset=utf-8><title>Open Mailbox</title><p style=\"font:16px sans-serif;margin:3em\">{page}</p>");
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
            html.len()
        );
        return result;
    }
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
    use super::attachment_name;

    #[test]
    fn decodes_attachment_names() {
        assert_eq!(attachment_name("inline; filename*=UTF-8''facture%20n%C2%B01.pdf").as_deref(), Some("facture n°1.pdf"));
        assert_eq!(attachment_name("inline; filename*=UTF-8''..%2F..%2Fetc").as_deref(), None);
        assert_eq!(attachment_name("inline; filename*=UTF-8''a%2Fb").as_deref(), Some("a_b"));
        assert_eq!(attachment_name("inline").as_deref(), None);
    }
}
