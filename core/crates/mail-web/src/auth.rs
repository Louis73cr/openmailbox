//! Who is calling: the server's own users (argon2id passwords, session tokens) and, optionally,
//! access tokens of an OIDC provider. Both name a user whose mail lives in `<data>/<name>/`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Digest;

/// Letters, digits and `._-@`, not starting with a dot (`..` would leave the data directory).
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && name.chars().all(|c| c.is_alphanumeric() || "._-@".contains(c))
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn sha256(value: &str) -> String {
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

const SESSION_SECONDS: u64 = 30 * 24 * 3600;

fn users_path(root: &Path) -> PathBuf {
    root.join(".auth/users.json")
}

/// Name → argon2id PHC string.
pub fn load_users(root: &Path) -> HashMap<String, String> {
    std::fs::read(users_path(root)).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

pub fn hash_password(password: &str) -> String {
    let salt = SaltString::encode_b64(uuid::Uuid::new_v4().as_bytes()).unwrap();
    Argon2::default().hash_password(password.as_bytes(), &salt).unwrap().to_string()
}

fn verify_password(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|hash| Argon2::default().verify_password(password.as_bytes(), &hash).is_ok())
}

/// Adds the user or changes their password; their sessions end (they name the old hash).
pub fn set_password(root: &Path, name: &str, password: &str) -> std::io::Result<()> {
    let mut users = load_users(root);
    users.insert(name.to_owned(), hash_password(password));
    write_private(&users_path(root), &users)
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
    key: String,
}

/// Sessions by token digest, persisted so a restart keeps everyone signed in.
pub struct Sessions {
    root: PathBuf,
    sessions: Mutex<HashMap<String, Session>>,
}

impl Sessions {
    pub fn open(root: &Path) -> Sessions {
        let sessions = std::fs::read(root.join(".auth/sessions.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Sessions { root: root.to_owned(), sessions: Mutex::new(sessions) }
    }

    fn save(&self, sessions: &HashMap<String, Session>) {
        let _ = write_private(&self.root.join(".auth/sessions.json"), sessions);
    }

    /// A new session token for a valid user and password.
    pub fn login(&self, user: &str, password: &str) -> Option<String> {
        let users = load_users(&self.root);
        // Unknown users cost the same hashing time as known ones.
        static DUMMY: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| hash_password("dummy"));
        let hash = users.get(user).unwrap_or(&DUMMY);
        if !verify_password(password, hash) || !users.contains_key(user) {
            return None;
        }
        let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, session| session.expires > now());
        sessions.insert(sha256(&token), Session { user: user.to_owned(), expires: now() + SESSION_SECONDS, key: sha256(hash) });
        self.save(&sessions);
        Some(token)
    }

    /// The session's user; using it pushes the expiry back (saved at most once a day).
    pub fn user(&self, token: &str) -> Option<String> {
        let mut sessions = self.sessions.lock().unwrap();
        let digest = sha256(token);
        let session = sessions.get(&digest)?.clone();
        let current = load_users(&self.root).get(&session.user).map(|hash| sha256(hash));
        if session.expires <= now() || current.as_deref() != Some(session.key.as_str()) {
            sessions.remove(&digest);
            self.save(&sessions);
            return None;
        }
        if session.expires < now() + SESSION_SECONDS - 24 * 3600 {
            sessions.get_mut(&digest)?.expires = now() + SESSION_SECONDS;
            self.save(&sessions);
        }
        Some(session.user)
    }

    pub fn logout(&self, token: &str) {
        let mut sessions = self.sessions.lock().unwrap();
        if sessions.remove(&sha256(token)).is_some() {
            self.save(&sessions);
        }
    }
}

/// The OIDC provider whose access tokens name the user (`preferred_username`).
#[derive(Clone)]
pub struct OidcConfig {
    /// Exactly the provider's `issuer` (Authentik: `https://auth.example/application/o/<slug>/`).
    pub issuer: String,
    pub client_id: String,
}

pub struct Oidc {
    pub config: OidcConfig,
    jwks: Mutex<jsonwebtoken::jwk::JwkSet>,
}

#[derive(Deserialize)]
struct Claims {
    preferred_username: String,
}

/// Signature, `exp`, `iss` and `aud` (must contain our client id) checked; returns the user name.
fn token_user(
    token: &str,
    key: &jsonwebtoken::DecodingKey,
    algorithm: jsonwebtoken::Algorithm,
    config: &OidcConfig,
) -> Result<String, String> {
    let mut validation = jsonwebtoken::Validation::new(algorithm);
    validation.set_issuer(&[&config.issuer]);
    validation.set_audience(&[&config.client_id]);
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    jsonwebtoken::decode::<Claims>(token, key, &validation)
        .map(|data| data.claims.preferred_username)
        .map_err(|error| error.to_string())
}

fn fetch_jwks(issuer: &str) -> Result<jsonwebtoken::jwk::JwkSet, String> {
    let get = |url: &str| -> Result<Value, String> {
        ureq::get(url).call().map_err(|e| e.to_string())?.body_mut().read_json().map_err(|e| e.to_string())
    };
    let discovery = get(&format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/')))?;
    let jwks_uri = discovery["jwks_uri"].as_str().ok_or("no jwks_uri")?.to_owned();
    serde_json::from_value(get(&jwks_uri)?).map_err(|e| e.to_string())
}

impl Oidc {
    pub fn new(config: OidcConfig) -> Oidc {
        Oidc { config, jwks: Mutex::default() }
    }

    pub fn user(&self, token: &str) -> Result<String, String> {
        use jsonwebtoken::jwk::AlgorithmParameters;
        let header = jsonwebtoken::decode_header(token).map_err(|e| e.to_string())?;
        let kid = header.kid.ok_or("token without kid")?;
        let mut jwk = self.jwks.lock().unwrap().find(&kid).cloned();
        if jwk.is_none() {
            // ponytail: blocking fetch on a runtime worker, only when the provider rotates its key.
            let fresh = fetch_jwks(&self.config.issuer)?;
            jwk = fresh.find(&kid).cloned();
            *self.jwks.lock().unwrap() = fresh;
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
        token_user(token, &key, algorithm, &self.config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_root() -> PathBuf {
        let root = std::env::temp_dir().join(format!("mail-web-auth-{}", uuid::Uuid::new_v4().simple()));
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
        assert_eq!(sessions.user(&token).as_deref(), Some("louis"));
        // Survives a restart.
        assert_eq!(Sessions::open(&root).user(&token).as_deref(), Some("louis"));

        sessions.sessions.lock().unwrap().values_mut().for_each(|session| session.expires = now() - 1);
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
    fn user_names_stay_inside_the_data_directory() {
        assert!(valid_name("louis.croci@example.fr"));
        for bad in ["", "..", ".auth", "a/b", "a b"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn oidc_tokens_need_our_issuer_and_audience() {
        use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, encode};
        let config = OidcConfig { issuer: "https://auth.test/application/o/mail/".into(), client_id: "desk".into() };
        let token = |iss: &str, aud: &str, exp: u64| {
            let claims = serde_json::json!({"iss": iss, "aud": aud, "exp": exp, "preferred_username": "louis"});
            encode(&Header::new(Algorithm::HS256), &claims, &EncodingKey::from_secret(b"k").unwrap()).unwrap()
        };
        let key = DecodingKey::from_secret(b"k").unwrap();
        let later = 4_000_000_000;
        let check = |token: String| token_user(&token, &key, Algorithm::HS256, &config);
        assert_eq!(check(token(&config.issuer, "desk", later)).unwrap(), "louis");
        assert!(check(token("https://evil.test/", "desk", later)).is_err());
        assert!(check(token(&config.issuer, "other-app", later)).is_err());
        assert!(check(token(&config.issuer, "desk", 1_000)).is_err());
    }
}
