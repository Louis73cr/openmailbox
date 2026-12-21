//! Who is calling: the server's own users (argon2id passwords, session tokens) and, optionally,
//! access tokens of an OIDC provider. Each source names users in its own namespace of
//! `<data>/<dir>/` directories, so one source can never reach another's mail:
//! password users and the single user `<name>`, OIDC `oidc-<issuer hash>-<sub>`, proxy header
//! `proxy-<name>` (see [`oidc_dir`], [`proxy_dir`], [`valid_password_user`]).

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Digest;

/// Letters, digits and `._-@`, not starting with a dot (`..` would leave the data directory), and
/// not a file the server keeps next to the user directories (`vault.key`, Home Assistant's
/// `options.json`).
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name.chars().all(|c| c.is_alphanumeric() || "._-@".contains(c))
        && !matches!(name, "vault.key" | "options.json")
        && !name.starts_with("vault.key.")
}

/// Prefixes of the OIDC and proxy namespaces.
const NAMESPACES: [&str; 2] = ["oidc-", "proxy-"];

/// A name the server's own (password) users may have: outside the OIDC and proxy namespaces.
pub fn valid_password_user(name: &str) -> bool {
    valid_name(name) && !NAMESPACES.iter().any(|prefix| name.starts_with(prefix))
}

/// Directory of a user named by the reverse-proxy header.
pub fn proxy_dir(name: &str) -> Option<String> {
    valid_name(name).then(|| format!("proxy-{name}"))
}

/// Directory of an OIDC user: the issuer (hashed) and its stable `sub`, never a display name that
/// the provider lets users change. A `sub` with other characters, or a long one, is hashed
/// (`.` instead of `-` after the issuer, so the two forms never meet).
pub fn oidc_dir(issuer: &str, sub: &str) -> Option<String> {
    if sub.is_empty() {
        return None;
    }
    let issuer = &sha256(issuer)[..8];
    let plain = sub.len() <= 64 && sub.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-@".contains(&b));
    Some(if plain { format!("oidc-{issuer}-{sub}") } else { format!("oidc-{issuer}.{}", &sha256(sub)[..32]) })
}

/// Constant-time string equality (tokens, OAuth `state`).
pub fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

pub(crate) fn sha256(value: &str) -> String {
    sha2::Sha256::digest(value.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn write_private(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    std::fs::create_dir_all(path.parent().unwrap())?;
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, serde_json::to_vec_pretty(value).unwrap())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(temporary, path)
}

/// Absolute lifetimes, never extended by use: a stolen token ends with them.
pub const PASSWORD_SESSION_SECONDS: u64 = 30 * 24 * 3600;
/// OIDC sessions are shorter: past this the provider is asked again (and can refuse).
pub const OIDC_SESSION_SECONDS: u64 = 7 * 24 * 3600;

/// `Session::key` of OIDC sessions (a password session holds a hex digest, never this).
const OIDC_KEY: &str = "oidc";

fn users_path(root: &Path) -> PathBuf {
    root.join(".auth/users.json")
}

/// Name → argon2id PHC string.
pub fn load_users(root: &Path) -> HashMap<String, String> {
    std::fs::read(users_path(root)).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

/// PHC string, argon2id with the vault's parameters (256 MiB, t=3): a stolen `users.json` is no
/// easier to attack than the vault. Older hashes (crate defaults) still verify: their parameters are
/// in the string.
pub fn hash_password(password: &str) -> String {
    let random = mail_crypto::random_key().expect("OS random generator");
    let salt = SaltString::encode_b64(&random[..16]).unwrap();
    // Tests hash many passwords at once: 256 MiB each would exhaust the machine.
    let params = if cfg!(test) { mail_crypto::Argon2Params::INSECURE_TEST } else { mail_crypto::Argon2Params::DEFAULT };
    let mail_crypto::Argon2Params { m_kib, t, p } = params;
    let params = argon2::Params::new(m_kib, t, p, None).unwrap();
    Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
        .hash_password(password.as_bytes(), &salt)
        .unwrap()
        .to_string()
}

fn verify_password(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|hash| Argon2::default().verify_password(password.as_bytes(), &hash).is_ok())
}

/// Adds the user or changes their password; their sessions end (they name the old hash).
pub fn set_password(root: &Path, name: &str, password: &str) -> std::io::Result<()> {
    if !valid_password_user(name) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "nom réservé ou invalide"));
    }
    let mut users = load_users(root);
    users.insert(name.to_owned(), hash_password(password));
    write_private(&users_path(root), &users)
}

/// Whether `password` is the user's current one (CLI, before re-wrapping their vault).
pub fn password_matches(root: &Path, name: &str, password: &str) -> bool {
    load_users(root).get(name).is_some_and(|hash| verify_password(password, hash))
}

/// The mail directory stays: removing a user only revokes their access.
pub fn remove_user(root: &Path, name: &str) -> std::io::Result<bool> {
    let mut users = load_users(root);
    let removed = users.remove(name).is_some();
    write_private(&users_path(root), &users)?;
    Ok(removed)
}

#[derive(Serialize, Deserialize, Clone)]
struct Session {
    user: String,
    expires: u64,
    /// Digest of the password hash the session was opened with: a new password revokes it.
    /// `OIDC_KEY` for sessions opened by the OIDC provider.
    key: String,
}

#[derive(Default)]
struct Store {
    map: HashMap<String, Session>,
    /// Of `sessions.json` when last read or written: another process (`mail-web session revoke`)
    /// changing it makes the server read it again.
    mtime: Option<SystemTime>,
}

/// Sessions by token digest, persisted so a restart keeps everyone signed in.
pub struct Sessions {
    root: PathBuf,
    store: Mutex<Store>,
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|meta| meta.modified()).ok()
}

impl Sessions {
    pub fn open(root: &Path) -> Sessions {
        let sessions = Sessions { root: root.to_owned(), store: Mutex::default() };
        drop(sessions.store());
        sessions
    }

    fn path(&self) -> PathBuf {
        self.root.join(".auth/sessions.json")
    }

    /// The sessions, read again if the file changed since.
    // ponytail: a revoke landing between this read and our next write is lost; a lock file if
    // revocations race with logins in practice.
    fn store(&self) -> MutexGuard<'_, Store> {
        let mut store = self.store.lock().unwrap();
        let path = self.path();
        let mtime = modified(&path);
        if store.mtime.is_none() || mtime != store.mtime {
            store.map = std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
            store.mtime = mtime;
        }
        store
    }

    fn save(&self, store: &mut Store) {
        let path = self.path();
        let _ = write_private(&path, &store.map);
        store.mtime = modified(&path);
    }

    /// A new session token for a valid user and password.
    pub fn login(&self, user: &str, password: &str) -> Option<String> {
        self.check_password(user, password).then(|| self.login_verified(user)).flatten()
    }

    /// Whether this is the user's password (re-authentication before a sensitive change).
    pub fn check_password(&self, user: &str, password: &str) -> bool {
        let users = load_users(&self.root);
        // Unknown users cost the same hashing time as known ones.
        static DUMMY: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| hash_password("dummy"));
        let hash = users.get(user).unwrap_or(&DUMMY);
        verify_password(password, hash) && users.contains_key(user)
    }

    /// A password-user session for a caller proven otherwise (a passkey opened their vault);
    /// bound to the current password like any other, so a new password revokes it too.
    pub fn login_verified(&self, user: &str) -> Option<String> {
        let hash = load_users(&self.root).get(user).map(|hash| sha256(hash))?;
        Some(self.open_session(user, hash, PASSWORD_SESSION_SECONDS))
    }

    pub fn is_password_user(&self, user: &str) -> bool {
        load_users(&self.root).contains_key(user)
    }

    /// A session for a user the OIDC provider signed in (`user` = their [`oidc_dir`]).
    pub fn login_oidc(&self, user: &str) -> String {
        self.open_session(user, OIDC_KEY.to_owned(), OIDC_SESSION_SECONDS)
    }

    fn open_session(&self, user: &str, key: String, lifetime: u64) -> String {
        let token = mail_crypto::random_token();
        let mut store = self.store();
        store.map.retain(|_, session| session.expires > now());
        store.map.insert(sha256(&token), Session { user: user.to_owned(), expires: now() + lifetime, key });
        self.save(&mut store);
        token
    }

    /// The session's user and whether it is a password session.
    pub fn user(&self, token: &str) -> Option<(String, bool)> {
        let mut store = self.store();
        let digest = sha256(token);
        let session = store.map.get(&digest)?.clone();
        let password = session.key != OIDC_KEY;
        let current = if password { load_users(&self.root).get(&session.user).map(|hash| sha256(hash)) } else { None };
        if session.expires <= now() || (password && current.as_deref() != Some(session.key.as_str())) {
            store.map.remove(&digest);
            self.save(&mut store);
            return None;
        }
        Some((session.user, password))
    }

    pub fn has_user(&self, name: &str) -> bool {
        self.store().map.values().any(|s| s.user == name && s.expires > now())
    }

    pub fn logout(&self, token: &str) {
        let mut store = self.store();
        if store.map.remove(&sha256(token)).is_some() {
            self.save(&mut store);
        }
    }

    /// Ends every session of `user` (a directory name), or all of them; returns how many.
    pub fn revoke(&self, user: Option<&str>) -> usize {
        let mut store = self.store();
        let before = store.map.len();
        store.map.retain(|_, session| session.expires > now() && user.is_some_and(|user| session.user != user));
        let revoked = before - store.map.len();
        self.save(&mut store);
        revoked
    }

    /// (user, OIDC, expires) of the live sessions.
    pub fn list(&self) -> Vec<(String, bool, u64)> {
        let mut list: Vec<_> =
            self.store().map.values().filter(|s| s.expires > now()).map(|s| (s.user.clone(), s.key == OIDC_KEY, s.expires)).collect();
        list.sort();
        list
    }
}

/// Failed sign-ins per client address (IPv6 by /64): a bucket of `BURST` failures, refilled one
/// every `REFILL_SECONDS`. An empty bucket refuses before any password is hashed; successful
/// sign-ins cost nothing.
#[derive(Default)]
pub struct Limiter {
    buckets: Mutex<HashMap<IpAddr, (f64, Instant)>>,
}

const BURST: f64 = 10.0;
const REFILL_SECONDS: f64 = 30.0;
const MAX_BUCKETS: usize = 100_000;

impl Limiter {
    fn key(ip: IpAddr) -> IpAddr {
        match ip {
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => IpAddr::V4(v4),
                None => IpAddr::V6((u128::from(v6) & !((1u128 << 64) - 1)).into()),
            },
            v4 => v4,
        }
    }

    fn level((tokens, at): &(f64, Instant)) -> f64 {
        (tokens + at.elapsed().as_secs_f64() / REFILL_SECONDS).min(BURST)
    }

    pub fn allowed(&self, ip: IpAddr) -> bool {
        self.buckets.lock().unwrap().get(&Self::key(ip)).is_none_or(|bucket| Self::level(bucket) >= 1.0)
    }

    pub fn failed(&self, ip: IpAddr) {
        let mut buckets = self.buckets.lock().unwrap();
        if buckets.len() >= MAX_BUCKETS {
            buckets.retain(|_, bucket| Self::level(bucket) < BURST);
        }
        let bucket = buckets.entry(Self::key(ip)).or_insert((BURST, Instant::now()));
        *bucket = ((Self::level(bucket) - 1.0).max(0.0), Instant::now());
    }
}

/// The OIDC provider: its access tokens name the user (`Authorization: Bearer`), and the browser
/// signs in through it (authorization code + PKCE) when the server knows its public URL.
#[derive(Clone, Default)]
pub struct OidcConfig {
    /// Exactly the provider's `issuer` (Authentik: `https://auth.example/application/o/<slug>/`).
    pub issuer: String,
    pub client_id: String,
    /// Confidential client (sent with HTTP Basic); `None` = public client, PKCE only.
    pub client_secret: Option<String>,
    /// Replaces `<issuer>/.well-known/openid-configuration` (Nextcloud: `…/index.php/.well-known/…`).
    pub discovery_url: Option<String>,
}

/// https, or http to this machine only.
pub fn secure_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| match (url.scheme(), url.host()) {
        ("https", Some(_)) => true,
        ("http", Some(url::Host::Domain(host))) => host == "localhost",
        ("http", Some(url::Host::Ipv4(ip))) => ip.is_loopback(),
        ("http", Some(url::Host::Ipv6(ip))) => ip.is_loopback(),
        _ => false,
    })
}

/// A browser sign-in between the redirect to the provider and its callback.
struct Pending {
    verifier: String,
    nonce: String,
    created: u64,
    /// Who started it: one address cannot fill the table for everyone.
    ip: IpAddr,
}

const FLOW_SECONDS: u64 = 600;
const MAX_PENDING: usize = 10_000;
const MAX_PENDING_PER_IP: usize = 20;
/// Unknown `kid`s fetch the JWKS again at most this often (a flood of forged tokens costs nothing).
const JWKS_REFRESH: std::time::Duration = std::time::Duration::from_secs(60);

pub struct Oidc {
    pub config: OidcConfig,
    discovery: Mutex<Option<Value>>,
    jwks: Mutex<(jsonwebtoken::jwk::JwkSet, Option<Instant>)>,
    /// Held during a JWKS fetch: concurrent requests (the app's first burst after a server
    /// restart) wait for it instead of being refused by the once-a-minute limit.
    jwks_fetch: Mutex<()>,
    pending: Mutex<HashMap<String, Pending>>,
}

/// Signature, `exp`, `iss`, `sub` and `aud` (must contain our client id) checked; returns the claims.
fn token_claims(
    token: &str,
    key: &jsonwebtoken::DecodingKey,
    algorithm: jsonwebtoken::Algorithm,
    config: &OidcConfig,
) -> Result<Value, String> {
    let mut validation = jsonwebtoken::Validation::new(algorithm);
    validation.set_issuer(&[&config.issuer]);
    validation.set_audience(&[&config.client_id]);
    validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    jsonwebtoken::decode::<Value>(token, key, &validation).map(|data| data.claims).map_err(|error| error.to_string())
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(std::time::Duration::from_secs(15))).build().into()
}

fn get_json(url: &str) -> Result<Value, String> {
    if !secure_url(url) {
        return Err(format!("not https: {url}"));
    }
    agent().get(url).call().map_err(|e| e.to_string())?.body_mut().read_json().map_err(|e| e.to_string())
}

pub const TOO_MANY_SIGN_INS: &str = "too many sign-ins in progress";

impl Oidc {
    pub fn new(config: OidcConfig) -> Oidc {
        Oidc { config, discovery: Mutex::default(), jwks: Mutex::default(), jwks_fetch: Mutex::default(), pending: Mutex::default() }
    }

    /// The user directory the verified claims name ([`oidc_dir`]).
    fn claim_user(&self, claims: &Value) -> Result<String, String> {
        oidc_dir(&self.config.issuer, claims["sub"].as_str().unwrap_or_default()).ok_or_else(|| "no sub".into())
    }

    fn endpoint(&self, name: &str) -> Result<String, String> {
        let cached = self.discovery.lock().unwrap().clone();
        let discovery = match cached {
            Some(discovery) => discovery,
            None => {
                let url = self.config.discovery_url.clone().unwrap_or_else(|| {
                    format!("{}/.well-known/openid-configuration", self.config.issuer.trim_end_matches('/'))
                });
                let discovery = get_json(&url)?;
                *self.discovery.lock().unwrap() = Some(discovery.clone());
                discovery
            }
        };
        let url = discovery[name].as_str().ok_or(format!("no {name}"))?;
        if !secure_url(url) {
            return Err(format!("{name} is not https"));
        }
        Ok(url.to_owned())
    }

    /// A token of this provider for this client: access token (desktop) or ID token (browser).
    fn verify(&self, token: &str) -> Result<Value, String> {
        use jsonwebtoken::jwk::AlgorithmParameters;
        let header = jsonwebtoken::decode_header(token).map_err(|e| e.to_string())?;
        let kid = header.kid.ok_or("token without kid")?;
        let mut jwk = self.jwks.lock().unwrap().0.find(&kid).cloned();
        let _fetching = jwk.is_none().then(|| self.jwks_fetch.lock().unwrap());
        if jwk.is_none() {
            jwk = self.jwks.lock().unwrap().0.find(&kid).cloned();
        }
        if jwk.is_none() && self.jwks.lock().unwrap().1.is_none_or(|fetched| fetched.elapsed() >= JWKS_REFRESH) {
            self.jwks.lock().unwrap().1 = Some(Instant::now());
            // Blocking fetch: callers run this off the async workers (`spawn_blocking`).
            let fresh: jsonwebtoken::jwk::JwkSet =
                serde_json::from_value(get_json(&self.endpoint("jwks_uri")?)?).map_err(|e| e.to_string())?;
            jwk = fresh.find(&kid).cloned();
            self.jwks.lock().unwrap().0 = fresh;
        }
        let jwk = jwk.ok_or("unknown signing key")?;
        let algorithm = match jwk.common.key_algorithm {
            Some(algorithm) => jsonwebtoken::Algorithm::from_str(&algorithm.to_string()).map_err(|e| e.to_string())?,
            None => header.alg,
        };
        // Only the provider's asymmetric keys: a token can't pick HS256 with a public key as secret.
        if !matches!(jwk.algorithm, AlgorithmParameters::RSA(_) | AlgorithmParameters::EllipticCurve(_)) || algorithm != header.alg {
            return Err("unexpected token algorithm".into());
        }
        let key = jsonwebtoken::DecodingKey::from_jwk(&jwk).map_err(|e| e.to_string())?;
        token_claims(token, &key, algorithm, &self.config)
    }

    /// The user directory of a bearer access token. Blocking (JWKS refresh): call it from
    /// `spawn_blocking`.
    pub fn user(&self, token: &str) -> Result<String, String> {
        self.claim_user(&self.verify(token)?)
    }

    /// Browser sign-in, step 1: the provider's authorization URL and the `state` for the cookie.
    pub fn start(&self, redirect_uri: &str, ip: IpAddr) -> Result<(String, String), String> {
        use base64::Engine;
        let mut url = url::Url::parse(&self.endpoint("authorization_endpoint")?).map_err(|e| e.to_string())?;
        let (state, nonce, verifier) = (mail_crypto::random_token(), mail_crypto::random_token(), mail_crypto::random_token());
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes()));
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.config.client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("scope", "openid profile email")
            .append_pair("state", &state)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");
        let mut pending = self.pending.lock().unwrap();
        pending.retain(|_, flow| flow.created + FLOW_SECONDS > now());
        if pending.len() >= MAX_PENDING || pending.values().filter(|flow| flow.ip == ip).count() >= MAX_PENDING_PER_IP {
            return Err(TOO_MANY_SIGN_INS.into());
        }
        pending.insert(state.clone(), Pending { verifier, nonce, created: now(), ip });
        Ok((url.into(), state))
    }

    /// Step 2: `state` must be the browser's own (cookie) and is single-use; the code is exchanged
    /// server-side with the PKCE verifier, the ID token checked (signature, iss, aud, exp, sub,
    /// nonce). Returns the user directory ([`oidc_dir`]).
    pub fn finish(&self, state: &str, cookie_state: Option<&str>, code: &str, redirect_uri: &str) -> Result<String, String> {
        if !cookie_state.is_some_and(|cookie| same(cookie, state)) {
            return Err("state mismatch".into());
        }
        let flow = self
            .pending
            .lock()
            .unwrap()
            .remove(state)
            .filter(|flow| flow.created + FLOW_SECONDS > now())
            .ok_or("unknown or expired sign-in")?;
        let tokens = self.exchange(code, redirect_uri, &flow.verifier)?;
        let claims = self.verify(tokens["id_token"].as_str().ok_or("no id_token")?)?;
        if !claims["nonce"].as_str().is_some_and(|nonce| same(nonce, &flow.nonce)) {
            return Err("nonce mismatch".into());
        }
        self.claim_user(&claims)
    }

    fn exchange(&self, code: &str, redirect_uri: &str, verifier: &str) -> Result<Value, String> {
        use base64::Engine;
        let mut request = agent().post(&self.endpoint("token_endpoint")?);
        if let Some(secret) = &self.config.client_secret {
            let encode = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
            let pair = format!("{}:{}", encode(&self.config.client_id), encode(secret));
            request = request.header("Authorization", format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(pair)));
        }
        request
            .send_form([
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("code_verifier", verifier),
                ("client_id", &self.config.client_id),
            ])
            .map_err(|e| format!("token endpoint: {e}"))?
            .body_mut()
            .read_json()
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_root() -> PathBuf {
        let root = std::env::temp_dir().join(format!("mail-web-auth-{}", mail_crypto::random_token()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn passwords_and_sessions() {
        let root = temporary_root();
        set_password(&root, "louis", "correct horse").unwrap();
        let sessions = Sessions::open(&root);
        assert!(sessions.login("louis", "wrong").is_none());
        assert!(sessions.login("nobody", "correct horse").is_none());
        let token = sessions.login("louis", "correct horse").unwrap();
        assert_eq!(sessions.user(&token), Some(("louis".into(), true)));
        assert!(sessions.check_password("louis", "correct horse") && !sessions.check_password("louis", "wrong"));
        assert!(sessions.login_verified("nobody").is_none());
        let verified = sessions.login_verified("louis").unwrap();
        assert_eq!(sessions.user(&verified), Some(("louis".into(), true)));
        // Survives a restart.
        assert_eq!(Sessions::open(&root).user(&token), Some(("louis".into(), true)));
        // OIDC sessions: no password behind them, not revoked by one either.
        let oidc = sessions.login_oidc("oidc-user");
        assert_eq!(sessions.user(&oidc), Some(("oidc-user".into(), false)));

        sessions.store.lock().unwrap().map.values_mut().for_each(|session| session.expires = now() - 1);
        assert!(sessions.user(&token).is_none(), "expired session accepted");

        let token = sessions.login("louis", "correct horse").unwrap();
        set_password(&root, "louis", "new password").unwrap();
        assert!(sessions.user(&token).is_none(), "password change keeps old sessions");
        let token = sessions.login("louis", "new password").unwrap();
        sessions.logout(&token);
        assert!(sessions.user(&token).is_none());
        assert!(remove_user(&root, "louis").unwrap());
        assert!(sessions.login("louis", "new password").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn sessions_have_absolute_lifetimes_and_can_be_revoked_from_another_process() {
        let root = temporary_root();
        set_password(&root, "anna", "long enough pw").unwrap();
        let server = Sessions::open(&root);
        let (password, oidc) = (server.login("anna", "long enough pw").unwrap(), server.login_oidc("oidc-1234abcd-u1"));
        let expiry = |user: &str| server.list().into_iter().find(|s| s.0 == user).unwrap().2;
        assert!(expiry("anna").abs_diff(now() + PASSWORD_SESSION_SECONDS) < 5);
        assert!(expiry("oidc-1234abcd-u1").abs_diff(now() + OIDC_SESSION_SECONDS) < 5);
        // Use never pushes the expiry back.
        server.user(&oidc).unwrap();
        assert!(expiry("oidc-1234abcd-u1") <= now() + OIDC_SESSION_SECONDS);

        // `mail-web session revoke`: another process edits the file, the server sees it.
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(Sessions::open(&root).revoke(Some("oidc-1234abcd-u1")), 1);
        assert!(server.user(&oidc).is_none(), "revoked OIDC session still accepted");
        assert!(server.user(&password).is_some());
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(Sessions::open(&root).revoke(None), 1);
        assert!(server.user(&password).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn failed_sign_ins_are_limited_per_address() {
        let limiter = Limiter::default();
        let (attacker, other): (IpAddr, IpAddr) = ("203.0.113.9".parse().unwrap(), "198.51.100.2".parse().unwrap());
        for _ in 0..BURST as usize {
            assert!(limiter.allowed(attacker));
            limiter.failed(attacker);
        }
        assert!(!limiter.allowed(attacker) && limiter.allowed(other));
        // An IPv6 /64 is one address; refill brings it back.
        limiter.failed("2001:db8::1".parse().unwrap());
        for _ in 0..BURST as usize {
            limiter.failed("2001:db8::ffff".parse().unwrap());
        }
        assert!(!limiter.allowed("2001:db8::2".parse().unwrap()) && limiter.allowed("2001:db8:0:1::1".parse().unwrap()));
        limiter.buckets.lock().unwrap().values_mut().for_each(|bucket| bucket.1 -= std::time::Duration::from_secs(REFILL_SECONDS as u64));
        assert!(limiter.allowed(attacker));
    }

    #[test]
    fn each_identity_source_has_its_own_namespace() {
        let issuer = "https://auth.example/application/o/openmailbox/";
        let oidc = oidc_dir(issuer, "louis").unwrap();
        assert!(oidc.starts_with("oidc-") && oidc.ends_with("-louis") && valid_name(&oidc), "{oidc}");
        assert_ne!(oidc, oidc_dir("https://other.example/", "louis").unwrap());
        assert_eq!(proxy_dir("louis").as_deref(), Some("proxy-louis"));
        // Same name from three sources: three directories.
        assert!(valid_password_user("louis") && oidc != "louis" && oidc != "proxy-louis");
        // A password user cannot take a name of the other namespaces.
        for taken in [oidc.as_str(), "proxy-louis", "oidc-x"] {
            assert!(!valid_password_user(taken), "{taken}");
        }
        let root = temporary_root();
        assert!(set_password(&root, "proxy-louis", "long enough pw").is_err());
        // Any sub stays one safe directory name; odd ones are hashed, never mixed up.
        for sub in ["a/b", "../x", "vault.key", &"x".repeat(200), "é"] {
            let dir = oidc_dir(issuer, sub).unwrap();
            assert!(valid_name(&dir) && dir.starts_with("oidc-"), "{dir}");
        }
        assert_ne!(oidc_dir(issuer, "a/b"), oidc_dir(issuer, "a_b"));
        assert!(oidc_dir(issuer, "").is_none());
        // Reserved files next to the user directories.
        for reserved in ["vault.key", "options.json", "vault.key.123.tmp"] {
            assert!(!valid_name(reserved) && proxy_dir(reserved).is_none_or(|dir| dir != reserved), "{reserved}");
        }
        assert!(same("abc", "abc") && !same("abc", "abd") && !same("abc", "ab"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn user_names_stay_inside_the_data_directory() {
        assert!(valid_name("louis.croci@example.fr"));
        for bad in ["", "..", ".auth", "a/b", "a b"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn oidc_tokens_need_our_issuer_and_audience() {
        use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, encode};
        let config = OidcConfig {
            issuer: "https://auth.test/application/o/mail/".into(),
            client_id: "desk".into(),
            ..OidcConfig::default()
        };
        let token = |iss: &str, aud: &str, exp: u64| {
            let claims = serde_json::json!({"iss": iss, "aud": aud, "exp": exp, "sub": "u1", "preferred_username": "louis"});
            encode(&Header::new(Algorithm::HS256), &claims, &EncodingKey::from_secret(b"k").unwrap()).unwrap()
        };
        let key = DecodingKey::from_secret(b"k").unwrap();
        let later = 4_000_000_000;
        let check = |token: String| token_claims(&token, &key, Algorithm::HS256, &config);
        assert_eq!(check(token(&config.issuer, "desk", later)).unwrap()["preferred_username"], "louis");
        assert!(check(token("https://evil.test/", "desk", later)).is_err());
        assert!(check(token(&config.issuer, "other-app", later)).is_err());
        assert!(check(token(&config.issuer, "desk", 1_000)).is_err());
    }

    #[test]
    fn oidc_browser_flow_state_and_pkce() {
        let oidc = Oidc::new(OidcConfig { issuer: "https://idp.test".into(), client_id: "web".into(), ..OidcConfig::default() });
        // Discovery cached as if fetched: no network in tests.
        *oidc.discovery.lock().unwrap() = Some(serde_json::json!({
            "authorization_endpoint": "https://idp.test/authorize",
            "token_endpoint": "http://evil.test/token",
        }));
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        let (url, state) = oidc.start("https://mail.test/api/oidc/callback", ip).unwrap();
        let url = url::Url::parse(&url).unwrap();
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(query["state"], state);
        assert_eq!((query["code_challenge_method"].as_str(), query["response_type"].as_str()), ("S256", "code"));
        let pending = oidc.pending.lock().unwrap();
        let flow = &pending[&state];
        use base64::Engine;
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(flow.verifier.as_bytes()));
        assert_eq!(query["code_challenge"], challenge);
        assert_eq!(query["nonce"], flow.nonce);
        assert!(!url.as_str().contains(&flow.verifier), "verifier leaked to the browser");
        drop(pending);

        let redirect = "https://mail.test/api/oidc/callback";
        // Another browser's state (login CSRF), or none: refused, and the flow stays usable.
        assert_eq!(oidc.finish(&state, Some("other"), "code", redirect).unwrap_err(), "state mismatch");
        assert_eq!(oidc.finish(&state, None, "code", redirect).unwrap_err(), "state mismatch");
        assert_eq!(oidc.finish("forged", Some("forged"), "code", redirect).unwrap_err(), "unknown or expired sign-in");
        // Right state: consumed even though the exchange fails (token endpoint not https).
        assert!(oidc.finish(&state, Some(&state), "code", redirect).unwrap_err().contains("not https"));
        assert_eq!(oidc.finish(&state, Some(&state), "code", redirect).unwrap_err(), "unknown or expired sign-in");
        // Expired flows are refused.
        let (_, state) = oidc.start(redirect, ip).unwrap();
        oidc.pending.lock().unwrap().get_mut(&state).unwrap().created = now() - FLOW_SECONDS - 1;
        assert_eq!(oidc.finish(&state, Some(&state), "code", redirect).unwrap_err(), "unknown or expired sign-in");
        // One address cannot fill the table: others still get in.
        while oidc.start(redirect, ip).is_ok() {}
        assert_eq!(oidc.start(redirect, ip).unwrap_err(), TOO_MANY_SIGN_INS);
        assert!(oidc.start(redirect, "198.51.100.1".parse().unwrap()).is_ok());

        // Unknown kid: the JWKS is fetched again at most once a minute.
        use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some("k9".into());
        let forged = encode(&header, &serde_json::json!({"sub": "x"}), &EncodingKey::from_secret(b"k").unwrap()).unwrap();
        assert_eq!(oidc.user(&forged).unwrap_err(), "no jwks_uri", "first unknown kid refreshes");
        assert_eq!(oidc.user(&forged).unwrap_err(), "unknown signing key", "refreshed again within a minute");
    }

    #[test]
    fn provider_urls_must_be_https() {
        for good in ["https://idp.example/", "http://localhost:9000/x", "http://127.0.0.1/", "http://[::1]:8080/"] {
            assert!(secure_url(good), "{good}");
        }
        for bad in ["http://idp.example/", "ftp://idp.example/", "http://localhost.evil.test/", "nonsense"] {
            assert!(!secure_url(bad), "{bad}");
        }
    }
}
