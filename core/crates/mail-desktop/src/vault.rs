//! "Sur cet ordinateur": the mail database (SQLCipher) and mail-web's password store are encrypted
//! under a vault (`desktop-vault.json`). No hardware keystore on the desktop: the vault opens with
//! a real passphrase (Argon2id), and optionally with a key kept in the session keyring (libsecret).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use mail_crypto::{Argon2Params, Key32, SlotKind, Unlock, Vault, VaultHeader, derive_key, random_key};
use zeroize::Zeroizing;

#[cfg(not(test))]
const PARAMS: Argon2Params = Argon2Params::DEFAULT;
#[cfg(test)]
const PARAMS: Argon2Params = Argon2Params::INSECURE_TEST;

pub const MIN_PASSPHRASE: usize = 12;

const KEYRING_ATTRS: [(&str, &str); 2] = [("application", "fr.croci.openmailbox"), ("kind", "vault-key")];

/// The unlocked vault, for the preferences (passphrase, keyring).
pub static OPEN: OnceLock<Mutex<Vault>> = OnceLock::new();

fn header_path(dir: &Path) -> PathBuf {
    dir.join("desktop-vault.json")
}

pub fn exists(dir: &Path) -> bool {
    header_path(dir).exists()
}

/// `(database key, mail-web passwords key)`.
pub fn keys(vault: &Vault) -> (Key32, Key32) {
    (derive_key(vault.dek(), "desktop/sqlcipher"), derive_key(vault.dek(), "desktop/mail-web-secrets"))
}

fn save(dir: &Path, vault: &Vault) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    write_private(&header_path(dir), vault.header().to_json().as_bytes())
}

pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let temporary = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary).map_err(|e| e.to_string())?;
    file.write_all(bytes).and_then(|_| file.sync_all()).map_err(|e| e.to_string())?;
    std::fs::rename(temporary, path).map_err(|e| e.to_string())
}

fn header(dir: &Path) -> Result<VaultHeader, String> {
    VaultHeader::from_json(&std::fs::read_to_string(header_path(dir)).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

/// `recovery`: the 24-word seed, a second way in when the passphrase is forgotten.
pub fn create(dir: &Path, passphrase: &str, recovery: Option<&[u8; 32]>) -> Result<Vault, String> {
    if passphrase.chars().count() < MIN_PASSPHRASE {
        return Err(format!("La phrase de passe doit faire au moins {MIN_PASSPHRASE} caractères"));
    }
    if exists(dir) {
        return Err("un coffre existe déjà".into());
    }
    let mut vault = Vault::create(&Unlock::Passphrase(passphrase), PARAMS).map_err(|e| e.to_string())?;
    if let Some(seed) = recovery {
        vault.add_slot(&Unlock::Recovery(seed), PARAMS).map_err(|e| e.to_string())?;
    }
    save(dir, &vault)?;
    Ok(vault)
}

pub fn unlock(dir: &Path, how: &Unlock) -> Result<Vault, String> {
    let wrong = if matches!(how, Unlock::Recovery(_)) { "Ces 24 mots n'ouvrent pas ce coffre" } else { "Phrase de passe incorrecte" };
    Vault::unlock(header(dir)?, how).map_err(|_| wrong.to_owned())
}

/// The vault also opens with the 24 recovery words.
pub fn has_recovery(dir: &Path) -> bool {
    header(dir).is_ok_and(|header| header.slots.iter().any(|slot| slot.kind == SlotKind::Recovery))
}

pub fn unlock_with_words(dir: &Path, words: &str) -> Result<Vault, String> {
    let seed = mail_crypto::words_to_seed(words).map_err(|_| "Ces 24 mots ne sont pas valides".to_owned())?;
    unlock(dir, &Unlock::Recovery(&seed))
}

pub fn uses_keyring(vault: &Vault) -> bool {
    vault.header().slots.iter().any(|slot| slot.kind == SlotKind::Keystore)
}

/// Opens with the key in the session keyring, when the vault has such a slot.
pub fn unlock_with_keyring(dir: &Path) -> Option<Vault> {
    if !header(dir).ok()?.slots.iter().any(|slot| slot.kind == SlotKind::Keystore) {
        return None;
    }
    let key = crate::api::keyring(async {
        let items = oo7::Keyring::new().await?.search_items(&KEYRING_ATTRS).await?;
        match items.first() {
            Some(item) => Ok(Some(item.secret().await?)),
            None => Ok(None),
        }
    })
    .flatten()?;
    let key = Key32::new(key.as_bytes().try_into().ok()?);
    unlock(dir, &Unlock::Keystore(&key)).ok()
}

/// Adds or removes the keyring slot (and the keyring entry).
pub fn set_keyring(dir: &Path, vault: &mut Vault, on: bool) -> Result<(), String> {
    let keystore_slots: Vec<u32> = vault.header().slots.iter().filter(|s| s.kind == SlotKind::Keystore).map(|s| s.id).collect();
    for id in keystore_slots {
        vault.remove_slot(id).map_err(|e| e.to_string())?;
    }
    if on {
        let key = random_key().map_err(|e| e.to_string())?;
        crate::api::keyring(async {
            oo7::Keyring::new()
                .await?
                .create_item("Open Mailbox vault key", &KEYRING_ATTRS, oo7::Secret::blob(*key), true)
                .await
        })
        .ok_or("Trousseau indisponible")?;
        vault.add_slot(&Unlock::Keystore(&key), PARAMS).map_err(|e| e.to_string())?;
    }
    save(dir, vault)?;
    if !on {
        crate::api::keyring(async { oo7::Keyring::new().await?.delete(&KEYRING_ATTRS).await });
    }
    Ok(())
}

pub fn change_passphrase(dir: &Path, vault: &mut Vault, new: &str) -> Result<(), String> {
    if new.chars().count() < MIN_PASSPHRASE {
        return Err(format!("La phrase de passe doit faire au moins {MIN_PASSPHRASE} caractères"));
    }
    let id = vault
        .header()
        .slots
        .iter()
        .find(|slot| matches!(slot.kind, SlotKind::Passphrase { .. }))
        .map(|slot| slot.id)
        .ok_or("pas de phrase de passe")?;
    vault.change_passphrase(id, new, PARAMS).map_err(|e| e.to_string())?;
    save(dir, vault)
}

/// mail-web's password store was opened by the `vault.key` file (earlier builds): re-wrap it for
/// `key` (DEK unchanged, `secrets.enc` untouched), then delete the file.
pub fn migrate_secrets(dir: &Path, user_dir: &Path, key: &[u8; 32]) -> Result<(), String> {
    let (file, header_path) = (dir.join("vault.key"), user_dir.join("vault.json"));
    let Ok(old) = std::fs::read(&file).map(Zeroizing::new) else { return Ok(()) };
    if let Ok(json) = std::fs::read_to_string(&header_path) {
        let header = VaultHeader::from_json(&json).map_err(|e| e.to_string())?;
        let old = Key32::new(old.as_slice().try_into().map_err(|_| "vault.key is not 32 bytes")?);
        match Vault::unlock(header.clone(), &Unlock::Keystore(&old)) {
            Ok(mut vault) => {
                let previous: Vec<u32> = vault.header().slots.iter().map(|s| s.id).collect();
                vault.add_slot(&Unlock::Keystore(key), PARAMS).map_err(|e| e.to_string())?;
                for id in previous {
                    vault.remove_slot(id).map_err(|e| e.to_string())?;
                }
                write_private(&header_path, vault.header().to_json().as_bytes())?;
            }
            // Already migrated (interrupted before the file was deleted).
            Err(_) if Vault::unlock(header, &Unlock::Keystore(key)).is_ok() => {}
            Err(e) => return Err(format!("vault.json: {e}")),
        }
    }
    std::fs::remove_file(file).map_err(|e| e.to_string())
}

fn disable_marker(dir: &Path) -> PathBuf {
    dir.join("desktop-vault.decrypt")
}

/// Turning encryption off waits for the next start: the database must not be open.
pub fn request_disable(dir: &Path) -> Result<(), String> {
    write_private(&disable_marker(dir), b"")
}

pub fn disable_requested(dir: &Path) -> bool {
    disable_marker(dir).exists()
}

/// Turns encryption off (database not open yet): decrypts the database, re-wraps mail-web's
/// password vault for the `vault.key` file (DEK unchanged: `secrets.enc` and the sync device stay
/// readable), then deletes the vault and its keyring entry, each step checked before the next.
/// A failure keeps `desktop-vault.json`: the next start re-encrypts whatever was converted
/// (`open_encrypted`, `migrate_secrets`). Tried once: the request is cleared first.
pub fn disable(dir: &Path, vault: &Vault) -> Result<(), String> {
    let _ = std::fs::remove_file(disable_marker(dir));
    let (database_key, secrets_key) = keys(vault);
    let user = dir.join(crate::api::LOCAL_USER);
    let database = user.join("mail/mail.db");
    mail_store::decrypt_in_place(&database, &database_key).map_err(|e| format!("base de données : {e}"))?;
    if database.exists() {
        let mut magic = [0u8; 16];
        std::io::Read::read_exact(&mut std::fs::File::open(&database).map_err(|e| e.to_string())?, &mut magic).map_err(|e| e.to_string())?;
        if &magic != b"SQLite format 3\0" {
            return Err("la base de données est encore chiffrée".into());
        }
    }
    let web_header = user.join("vault.json");
    if let Ok(json) = std::fs::read_to_string(&web_header) {
        let mut web = Vault::unlock(VaultHeader::from_json(&json).map_err(|e| e.to_string())?, &Unlock::Keystore(&secrets_key))
            .map_err(|e| format!("vault.json : {e}"))?;
        // mail-web's own key for users without a password (`secrets::server_key`, same file).
        let key_file = dir.join("vault.key");
        let server_key: Key32 = match std::fs::read(&key_file).map(Zeroizing::new) {
            Ok(bytes) => Key32::new(bytes.as_slice().try_into().map_err(|_| "vault.key is not 32 bytes")?),
            Err(_) => {
                let key = random_key().map_err(|e| e.to_string())?;
                write_private(&key_file, &*key)?;
                key
            }
        };
        let previous: Vec<u32> = web.header().slots.iter().map(|s| s.id).collect();
        web.add_slot(&Unlock::Keystore(&server_key), PARAMS).map_err(|e| e.to_string())?;
        for id in previous {
            web.remove_slot(id).map_err(|e| e.to_string())?;
        }
        write_private(&web_header, web.header().to_json().as_bytes())?;
        let reread = VaultHeader::from_json(&std::fs::read_to_string(&web_header).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        if Vault::unlock(reread, &Unlock::Keystore(&server_key)).map_err(|e| e.to_string())?.dek() != web.dek() {
            return Err("vault.json ne se relit pas".into());
        }
    }
    std::fs::remove_file(header_path(dir)).map_err(|e| e.to_string())?;
    if uses_keyring(vault) {
        crate::api::keyring(async { oo7::Keyring::new().await?.delete(&KEYRING_ATTRS).await });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passphrase_and_secrets_migration() {
        let dir = std::env::temp_dir().join(format!("omb-desktop-vault-{}", uuid::Uuid::new_v4().simple()));
        assert!(create(&dir, "court", None).is_err());
        let mut vault = create(&dir, "une longue phrase", None).unwrap();
        let (db, secrets) = keys(&vault);
        assert!(create(&dir, "une autre phrase", None).is_err(), "never overwrite a vault");
        assert!(unlock(&dir, &Unlock::Passphrase("mauvaise phrase")).is_err());
        change_passphrase(&dir, &mut vault, "nouvelle phrase longue").unwrap();
        let reopened = unlock(&dir, &Unlock::Passphrase("nouvelle phrase longue")).unwrap();
        assert_eq!((*keys(&reopened).0, *keys(&reopened).1), (*db, *secrets), "keys survive a passphrase change");
        assert!(!uses_keyring(&reopened));

        // mail-web's vault opened by vault.key → opened by the derived key, file removed.
        let user = dir.join("local");
        std::fs::create_dir_all(&user).unwrap();
        let old = random_key().unwrap();
        std::fs::write(dir.join("vault.key"), *old).unwrap();
        let web = Vault::create(&Unlock::Keystore(&old), PARAMS).unwrap();
        std::fs::write(user.join("vault.json"), web.header().to_json()).unwrap();
        migrate_secrets(&dir, &user, &secrets).unwrap();
        assert!(!dir.join("vault.key").exists());
        let header = VaultHeader::from_json(&std::fs::read_to_string(user.join("vault.json")).unwrap()).unwrap();
        assert!(Vault::unlock(header.clone(), &Unlock::Keystore(&old)).is_err());
        assert_eq!(Vault::unlock(header, &Unlock::Keystore(&secrets)).unwrap().dek(), web.dek());
        migrate_secrets(&dir, &user, &secrets).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recovery_words_open_the_vault() {
        let dir = std::env::temp_dir().join(format!("omb-desktop-recovery-{}", uuid::Uuid::new_v4().simple()));
        let seed = random_key().unwrap();
        let vault = create(&dir, "une longue phrase", Some(&seed)).unwrap();
        assert!(has_recovery(&dir));
        let words = mail_crypto::seed_to_words(&seed);
        assert_eq!(unlock_with_words(&dir, &words).unwrap().dek(), vault.dek());
        let other = mail_crypto::seed_to_words(&random_key().unwrap());
        assert!(unlock_with_words(&dir, &other).is_err() && unlock_with_words(&dir, "pas des mots").is_err());
        let _ = std::fs::remove_dir_all(&dir);
        create(&dir, "une longue phrase", None).unwrap();
        assert!(!has_recovery(&dir));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn disable_decrypts_and_hands_passwords_back() {
        let dir = std::env::temp_dir().join(format!("omb-desktop-disable-{}", uuid::Uuid::new_v4().simple()));
        let user = dir.join(crate::api::LOCAL_USER);
        std::fs::create_dir_all(user.join("mail")).unwrap();
        let vault = create(&dir, "une longue phrase", None).unwrap();
        let (database_key, secrets_key) = keys(&vault);
        let database = user.join("mail/mail.db");
        drop(mail_store::Store::open_with_key(&database, Some(&database_key)).unwrap());
        let web = Vault::create(&Unlock::Keystore(&secrets_key), PARAMS).unwrap();
        std::fs::write(user.join("vault.json"), web.header().to_json()).unwrap();
        let is_plain = || std::fs::read(&database).unwrap().starts_with(b"SQLite format 3\0");
        assert!(!is_plain());

        // Wrong vault: nothing changes, the request is cleared.
        request_disable(&dir).unwrap();
        let other = Vault::create(&Unlock::Passphrase("une autre phrase"), PARAMS).unwrap();
        assert!(disable(&dir, &other).is_err());
        assert!(!disable_requested(&dir) && exists(&dir) && !is_plain() && !dir.join("vault.key").exists());

        disable(&dir, &vault).unwrap();
        assert!(is_plain() && !exists(&dir));
        mail_store::Store::open(&database).unwrap();
        // mail-web opens the same password vault (same DEK) with vault.key now.
        let key: [u8; 32] = std::fs::read(dir.join("vault.key")).unwrap().try_into().unwrap();
        let header = VaultHeader::from_json(&std::fs::read_to_string(user.join("vault.json")).unwrap()).unwrap();
        assert!(Vault::unlock(header.clone(), &Unlock::Keystore(&secrets_key)).is_err());
        assert_eq!(Vault::unlock(header, &Unlock::Keystore(&key)).unwrap().dek(), web.dek());
        let _ = std::fs::remove_dir_all(dir);
    }
}
