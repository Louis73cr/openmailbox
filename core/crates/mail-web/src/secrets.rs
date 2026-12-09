//! IMAP/SMTP passwords at rest: `secrets.enc` (XChaCha20-Poly1305 under the vault's DEK) next to
//! `vault.json` (the vault header: DEK wrapped by VK, VK wrapped by one unlock slot).
//! Password users: slot = Argon2id(login password), opened at login, dropped at logout.
//! Other users (proxy header, OIDC, single user): slot = the server key file `vault.key`.
//! `SECRETS_ENCRYPTION=off` keeps the passwords in plaintext `secrets.json` (0600) instead; the
//! vault still exists (it keys the sync device). Each mode migrates the other's file at unlock.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use mail_crypto::{Argon2Params, Error, Unlock, Vault, VaultHeader, open, random_key, seal};
use zeroize::{Zeroize, Zeroizing};

#[cfg(not(test))]
const PARAMS: Argon2Params = Argon2Params::DEFAULT;
#[cfg(test)]
const PARAMS: Argon2Params = Argon2Params::INSECURE_TEST;

const AAD: &[u8] = b"omb/v1/mail-web/secrets";

pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temporary = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(temporary, path)
}

/// `None` only when the file does not exist: any other error must not lead to a new key.
fn read_key(path: &Path) -> Result<Option<mail_crypto::Key32>, String> {
    let mut bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("vault.key: {e}")),
    };
    let key = <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| "vault.key is not 32 bytes".to_owned());
    bytes.zeroize();
    key.map(|k| Some(Zeroizing::new(k)))
}

/// The server key for users without a password. Created on first use, 0600.
// ponytail: protects backups and a copied data dir, not a compromised running server (it reads
// this file). Real protection for OIDC users would be a KMS/TPM-held key or a per-user secret.
pub fn server_key(dir: &Path) -> Result<mail_crypto::Key32, String> {
    let path = dir.join("vault.key");
    if let Some(key) = read_key(&path)? {
        return Ok(key);
    }
    let key = random_key().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    // Concurrent first requests: each writes a whole key under its own name, then links it into
    // place. `hard_link` never replaces, so exactly one key wins and the others read it back.
    let temporary = dir.join(format!("vault.key.{}.tmp", uuid::Uuid::new_v4().simple()));
    write_private(&temporary, &*key).map_err(|e| e.to_string())?;
    let linked = std::fs::hard_link(&temporary, &path);
    let _ = std::fs::remove_file(&temporary);
    match linked {
        Ok(()) => Ok(key),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            read_key(&path)?.ok_or_else(|| "vault.key vanished".to_owned())
        }
        Err(e) => Err(format!("vault.key: {e}")),
    }
}

/// (credential id, salt) of the passkey slots of the vault in `dir`, read without unlocking it.
pub fn passkey_slots(dir: &Path) -> Vec<(Vec<u8>, [u8; 32])> {
    std::fs::read_to_string(dir.join("vault.json"))
        .ok()
        .and_then(|json| VaultHeader::from_json(&json).ok())
        .map(|header| header.prf_slots().map(|(_, id, salt)| (id.to_vec(), *salt)).collect())
        .unwrap_or_default()
}

/// `mail-web user passwd`: the login-password slot of the vault in `dir` re-wrapped under `new`.
/// The DEK does not change, so the stored IMAP passwords, passkeys and the sync device stay.
pub fn rewrap_vault(dir: &Path, old: &str, new: &str) -> Result<(), String> {
    let path = dir.join("vault.json");
    let header = VaultHeader::from_json(&std::fs::read_to_string(&path).map_err(|e| format!("vault.json: {e}"))?).map_err(|e| e.to_string())?;
    let mut vault = Vault::unlock(header, &Unlock::Passphrase(old)).map_err(|e| e.to_string())?;
    let slots: Vec<u32> = vault
        .header()
        .slots
        .iter()
        .filter(|slot| matches!(slot.kind, mail_crypto::SlotKind::Passphrase { .. }))
        .map(|slot| slot.id)
        .collect();
    for id in slots {
        vault.change_passphrase(id, new, PARAMS).map_err(|e| e.to_string())?;
    }
    write_private(&path, vault.header().to_json().as_bytes()).map_err(|e| e.to_string())
}

/// Unlocked passwords of one user; wiped on drop.
pub struct Secrets {
    dir: PathBuf,
    vault: Vault,
    map: HashMap<String, Zeroizing<String>>,
    plaintext: bool,
}

const SEALED: &str = "secrets.enc";
const PLAIN: &str = "secrets.json";

impl Secrets {
    /// Opens (or creates) the vault in `dir`, loads `secrets.enc` (or `secrets.json` when
    /// `plaintext`) and migrates the other file. `reset_on_mismatch`: a login password that no longer opens the vault
    /// (changed with `mail-web user passwd`) sets the old files aside instead of failing.
    pub fn open(dir: &Path, how: &Unlock, reset_on_mismatch: bool, plaintext: bool) -> Result<Secrets, String> {
        let (header_path, data_path) = (dir.join("vault.json"), dir.join("secrets.enc"));
        let existing = match std::fs::read_to_string(&header_path) {
            Ok(json) => Some(VaultHeader::from_json(&json).map_err(|e| e.to_string())?),
            Err(_) => None,
        };
        let vault = match existing {
            Some(header) => match Vault::unlock(header, how) {
                Ok(vault) => vault,
                Err(Error::Decrypt) if reset_on_mismatch => {
                    for path in [&header_path, &data_path] {
                        let _ = std::fs::rename(path, path.with_extension("stale"));
                    }
                    Self::create(&header_path, how)?
                }
                Err(e) => return Err(e.to_string()),
            },
            None => Self::create(&header_path, how)?,
        };
        let mut secrets = Secrets { dir: dir.to_owned(), vault, map: HashMap::new(), plaintext };
        let (current, other) = if plaintext { (PLAIN, SEALED) } else { (SEALED, PLAIN) };
        secrets.map = secrets.load(current)?.unwrap_or_default();
        secrets.migrate(current, other)?;
        Ok(secrets)
    }

    /// Key sealing this user's sync device state (`mail_ffi::device_sync`).
    pub fn sync_key(&self) -> mail_crypto::Key32 {
        mail_crypto::derive_key(self.vault.dek(), "mail-web/sync-device")
    }

    fn create(header_path: &Path, how: &Unlock) -> Result<Vault, String> {
        let vault = Vault::create(how, PARAMS).map_err(|e| e.to_string())?;
        write_private(header_path, vault.header().to_json().as_bytes()).map_err(|e| e.to_string())?;
        Ok(vault)
    }

    /// `None` when the file does not exist.
    fn load(&self, name: &str) -> Result<Option<HashMap<String, Zeroizing<String>>>, String> {
        let bytes = match std::fs::read(self.dir.join(name)) {
            Ok(bytes) => Zeroizing::new(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{name}: {e}")),
        };
        let plain = if name == SEALED { open(self.vault.dek(), &bytes, AAD).map_err(|e| e.to_string())? } else { bytes };
        let map: HashMap<String, String> = serde_json::from_slice(&plain).map_err(|_| format!("bad {name}"))?;
        Ok(Some(map.into_iter().map(|(id, secret)| (id, Zeroizing::new(secret))).collect()))
    }

    fn save(&self) -> Result<(), String> {
        let plain: HashMap<&str, &str> = self.map.iter().map(|(id, secret)| (id.as_str(), secret.as_str())).collect();
        let plain = Zeroizing::new(serde_json::to_vec(&plain).map_err(|e| e.to_string())?);
        if self.plaintext {
            return write_private(&self.dir.join(PLAIN), &plain).map_err(|e| e.to_string());
        }
        let sealed = seal(self.vault.dek(), &plain, AAD).map_err(|e| e.to_string())?;
        write_private(&self.dir.join(SEALED), &sealed).map_err(|e| e.to_string())
    }

    /// The other mode's file is removed only once the current one reads back identical.
    fn migrate(&mut self, current: &str, other: &str) -> Result<(), String> {
        let Some(previous) = self.load(other)? else { return Ok(()) };
        for (id, secret) in previous {
            self.map.entry(id).or_insert(secret);
        }
        self.save()?;
        if self.load(current)?.as_ref() != Some(&self.map) {
            return Err(format!("migrated secrets did not verify, {other} kept"));
        }
        std::fs::remove_file(self.dir.join(other)).map_err(|e| e.to_string())
    }

    /// (credential id, name) of the passkeys that open this vault.
    pub fn passkeys(&self) -> Vec<(Vec<u8>, String)> {
        self.vault
            .header()
            .slots
            .iter()
            .filter_map(|slot| match &slot.kind {
                mail_crypto::SlotKind::Prf { credential_id, name, .. } => Some((credential_id.clone(), name.clone())),
                _ => None,
            })
            .collect()
    }

    /// Adds a passkey slot next to the login-password one (`Vault::add_prf_slot`).
    pub fn add_passkey(&mut self, credential_id: &[u8], salt: [u8; 32], name: &str, output: &[u8; 32]) -> Result<(), String> {
        self.vault.add_prf_slot(credential_id, salt, name, output).map_err(|e| e.to_string())?;
        self.save_header()
    }

    pub fn remove_passkey(&mut self, credential_id: &[u8]) -> Result<(), String> {
        self.vault.remove_prf_slot(credential_id).map_err(|e| e.to_string())?;
        self.save_header()
    }

    fn save_header(&self) -> Result<(), String> {
        write_private(&self.dir.join("vault.json"), self.vault.header().to_json().as_bytes()).map_err(|e| e.to_string())
    }

    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.map.iter().map(|(id, secret)| (id.as_str(), secret.as_str()))
    }

    pub fn get(&self, id: &str) -> Option<&str> {
        self.map.get(id).map(|secret| secret.as_str())
    }

    pub fn set(&mut self, id: String, secret: String) -> Result<(), String> {
        self.map.insert(id, Zeroizing::new(secret));
        self.save()
    }

    pub fn remove(&mut self, id: &str) -> Result<(), String> {
        self.map.remove(id);
        self.save()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mail-web-secrets-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn migration_roundtrip_and_wrong_password() {
        let dir = temporary_dir();
        std::fs::write(dir.join("secrets.json"), br#"{"a":"hunter2"}"#).unwrap();
        let mut secrets = Secrets::open(&dir, &Unlock::Passphrase("login pw"), true, false).unwrap();
        assert_eq!(secrets.get("a"), Some("hunter2"));
        assert!(!dir.join("secrets.json").exists(), "plaintext kept");
        secrets.set("b".into(), "s3cret".into()).unwrap();
        let on_disk = std::fs::read(dir.join("secrets.enc")).unwrap();
        assert!(!String::from_utf8_lossy(&on_disk).contains("hunter2"));
        drop(secrets);

        let mut secrets = Secrets::open(&dir, &Unlock::Passphrase("login pw"), true, false).unwrap();
        assert_eq!((secrets.get("a"), secrets.get("b")), (Some("hunter2"), Some("s3cret")));
        secrets.remove("a").unwrap();
        drop(secrets);

        // A wrong password never opens the vault when resetting is off.
        assert!(Secrets::open(&dir, &Unlock::Passphrase("other"), false, false).is_err());
        // Changed login password: old files set aside, fresh empty vault.
        let secrets = Secrets::open(&dir, &Unlock::Passphrase("other"), true, false).unwrap();
        assert_eq!(secrets.get("b"), None);
        assert!(dir.join("secrets.stale").exists() && dir.join("vault.stale").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn new_login_password_keeps_the_vault() {
        let dir = temporary_dir();
        let mut secrets = Secrets::open(&dir, &Unlock::Passphrase("old pw"), true, false).unwrap();
        secrets.set("a".into(), "imap".into()).unwrap();
        let sync_key = *secrets.sync_key();
        drop(secrets);
        assert!(rewrap_vault(&dir, "wrong", "new pw").is_err());
        rewrap_vault(&dir, "old pw", "new pw").unwrap();
        assert!(Secrets::open(&dir, &Unlock::Passphrase("old pw"), false, false).is_err());
        let secrets = Secrets::open(&dir, &Unlock::Passphrase("new pw"), true, false).unwrap();
        assert_eq!(secrets.get("a"), Some("imap"));
        assert_eq!(*secrets.sync_key(), sync_key, "sync device key changed");
        assert!(!dir.join("vault.stale").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn passkey_opens_the_login_password_vault() {
        let dir = temporary_dir();
        let mut secrets = Secrets::open(&dir, &Unlock::Passphrase("login pw"), true, false).unwrap();
        secrets.set("a".into(), "imap".into()).unwrap();
        let (output, salt) = ([7u8; 32], [1u8; 32]);
        secrets.add_passkey(b"cred", salt, "Laptop", &output).unwrap();
        assert_eq!(secrets.passkeys(), [(b"cred".to_vec(), "Laptop".to_owned())]);
        drop(secrets);
        assert_eq!(passkey_slots(&dir), [(b"cred".to_vec(), salt)]);
        let prf = |output| Unlock::Prf { credential_id: b"cred", output };
        // A wrong PRF output is refused (callers never ask for a reset with a passkey).
        assert!(Secrets::open(&dir, &prf(&[8; 32]), false, false).is_err());
        let mut secrets = Secrets::open(&dir, &prf(&output), false, false).unwrap();
        assert_eq!(secrets.get("a"), Some("imap"));
        secrets.remove_passkey(b"cred").unwrap();
        drop(secrets);
        assert!(passkey_slots(&dir).is_empty());
        assert!(Secrets::open(&dir, &prf(&output), false, false).is_err());
        // No vault yet: a passkey cannot create one.
        let empty = temporary_dir();
        assert!(Secrets::open(&empty, &prf(&output), false, false).is_err());
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(empty);
    }

    #[test]
    fn encryption_can_be_turned_off_and_on_again() {
        let dir = temporary_dir();
        let key = server_key(&dir).unwrap();
        let how = Unlock::Keystore(&key);
        Secrets::open(&dir, &how, false, false).unwrap().set_and_forget();
        assert!(dir.join("secrets.enc").exists());
        // Off: decrypted into secrets.json (0600), secrets.enc gone, sync key unchanged.
        let sync_key = *Secrets::open(&dir, &how, false, false).unwrap().sync_key();
        let mut secrets = Secrets::open(&dir, &how, false, true).unwrap();
        assert_eq!(secrets.get("x"), Some("y"));
        assert_eq!(*secrets.sync_key(), sync_key);
        assert!(!dir.join("secrets.enc").exists());
        secrets.set("z".into(), "w".into()).unwrap();
        assert!(String::from_utf8(std::fs::read(dir.join("secrets.json")).unwrap()).unwrap().contains("\"z\":\"w\""));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.join("secrets.json")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        drop(secrets);
        // On again: sealed, plaintext removed.
        let secrets = Secrets::open(&dir, &how, false, false).unwrap();
        assert_eq!((secrets.get("x"), secrets.get("z")), (Some("y"), Some("w")));
        assert!(!dir.join("secrets.json").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn server_key_slot() {
        let dir = temporary_dir();
        let key = server_key(&dir).unwrap();
        assert_eq!(*key, *server_key(&dir).unwrap(), "key must persist");
        Secrets::open(&dir, &Unlock::Keystore(&key), false, false).unwrap().set_and_forget();
        let secrets = Secrets::open(&dir, &Unlock::Keystore(&key), false, false).unwrap();
        assert_eq!(secrets.get("x"), Some("y"));
        let other = random_key().unwrap();
        assert!(Secrets::open(&dir, &Unlock::Keystore(&other), false, false).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.join("vault.key")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn server_key_concurrent_creation_agrees() {
        let dir = temporary_dir();
        let barrier = std::sync::Barrier::new(16);
        let keys: Vec<[u8; 32]> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..16)
                .map(|_| s.spawn(|| { barrier.wait(); *server_key(&dir).unwrap() }))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(keys.iter().all(|k| *k == keys[0]), "requests got different keys");
        assert_eq!(*server_key(&dir).unwrap(), keys[0]);
        let leftovers = std::fs::read_dir(&dir).unwrap().filter(|e| e.as_ref().unwrap().path().extension() == Some("tmp".as_ref())).count();
        assert_eq!(leftovers, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    impl Secrets {
        fn set_and_forget(mut self) {
            self.set("x".into(), "y".into()).unwrap();
        }
    }
}
