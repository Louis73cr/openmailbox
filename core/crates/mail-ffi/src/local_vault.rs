//! Local vault for the mobile app: the SQLCipher key (DEK) wrapped by unlock slots.
//! Stateless: the app stores the header JSON and the keystore / hardware secrets itself.

use mail_crypto::{Argon2Params, SlotKind, Unlock, Vault, VaultHeader};

use crate::{CoreError, CoreResult};

/// Secret presented to create or open a slot. Keys and hardware secrets are 32 bytes.
#[derive(uniffi::Enum)]
pub enum VaultUnlock {
    Passphrase {
        passphrase: String,
    },
    Keystore {
        key: Vec<u8>,
    },
    Pin {
        pin: String,
        hardware_secret: Vec<u8>,
    },
    /// The WebAuthn PRF output (32 bytes) of this passkey on its slot's salt.
    Prf {
        credential_id: Vec<u8>,
        output: Vec<u8>,
    },
    /// The 24 words of the vault's recovery slot (`vault_add_recovery_slot`).
    Recovery {
        words: String,
    },
}

/// A passkey slot of the vault (not secret): what `navigator.credentials.get` needs.
#[derive(uniffi::Record)]
pub struct VaultPasskey {
    pub credential_id: Vec<u8>,
    pub salt: Vec<u8>,
    pub name: String,
}

#[derive(uniffi::Record)]
pub struct OpenedVault {
    /// Persist it; it is not secret.
    pub header_json: String,
    /// The database key, for `MailCore::open_encrypted`.
    pub key: Vec<u8>,
}

fn key32(bytes: &[u8]) -> CoreResult<[u8; 32]> {
    bytes.try_into().map_err(|_| CoreError::InvalidInput {
        message: "vault keys must be 32 bytes".into(),
    })
}

fn crypto(error: mail_crypto::Error) -> CoreError {
    match error {
        mail_crypto::Error::Decrypt => CoreError::Auth,
        other => CoreError::InvalidInput {
            message: other.to_string(),
        },
    }
}

/// Runs `work` with the `Unlock` view of `how`.
fn with_unlock<T>(
    how: &VaultUnlock,
    work: impl FnOnce(&Unlock) -> mail_crypto::Result<T>,
) -> CoreResult<T> {
    match how {
        VaultUnlock::Passphrase { passphrase } => work(&Unlock::Passphrase(passphrase)),
        VaultUnlock::Keystore { key } => work(&Unlock::Keystore(&key32(key)?)),
        VaultUnlock::Pin {
            pin,
            hardware_secret,
        } => work(&Unlock::Pin {
            pin,
            hw_secret: &key32(hardware_secret)?,
        }),
        VaultUnlock::Prf {
            credential_id,
            output,
        } => work(&Unlock::Prf {
            credential_id,
            output: &zeroize::Zeroizing::new(key32(output)?),
        }),
        VaultUnlock::Recovery { words } => work(&Unlock::Recovery(
            &*mail_crypto::words_to_seed(words).map_err(crypto)?,
        )),
    }
    .map_err(crypto)
}

/// Argon2id costs off the JS thread (256 MiB, about a second on a phone).
async fn off_thread<T: Send + 'static>(
    work: impl FnOnce() -> CoreResult<T> + Send + 'static,
) -> CoreResult<T> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || sender.send(work()));
    receiver.await.map_err(|_| CoreError::Storage {
        message: "vault thread stopped".into(),
    })?
}

fn opened(vault: &Vault) -> OpenedVault {
    OpenedVault {
        header_json: vault.header().to_json(),
        key: vault.dek().to_vec(),
    }
}

/// 32 random bytes from the OS generator, for keys the app keeps in the keystore.
#[uniffi::export]
pub fn vault_random_key() -> CoreResult<Vec<u8>> {
    Ok(mail_crypto::random_key().map_err(crypto)?.to_vec())
}

/// A new vault with a fresh random database key, openable by `how`.
#[uniffi::export]
pub async fn vault_create(how: VaultUnlock) -> CoreResult<OpenedVault> {
    off_thread(move || {
        with_unlock(&how, |u| Vault::create(u, Argon2Params::DEFAULT)).map(|v| opened(&v))
    })
    .await
}

/// The database key. `CoreError::Auth` when the secret is wrong.
#[uniffi::export]
pub async fn vault_unlock(header_json: String, how: VaultUnlock) -> CoreResult<Vec<u8>> {
    off_thread(move || {
        let header = VaultHeader::from_json(&header_json).map_err(crypto)?;
        with_unlock(&how, |u| Vault::unlock(header, u)).map(|v| v.dek().to_vec())
    })
    .await
}

/// Opens with `current`, then makes `next` the only unlock method (recovery and passkey slots are kept).
/// The database key does not change. Returns the header to persist.
#[uniffi::export]
pub async fn vault_replace_method(
    header_json: String,
    current: VaultUnlock,
    next: VaultUnlock,
) -> CoreResult<String> {
    off_thread(move || {
        let header = VaultHeader::from_json(&header_json).map_err(crypto)?;
        let mut vault = with_unlock(&current, |u| Vault::unlock(header, u))?;
        let old: Vec<u32> = vault
            .header()
            .slots
            .iter()
            .filter(|s| !matches!(s.kind, SlotKind::Recovery | SlotKind::Prf { .. }))
            .map(|s| s.id)
            .collect();
        with_unlock(&next, |u| vault.add_slot(u, Argon2Params::DEFAULT))?;
        for id in old {
            vault.remove_slot(id).map_err(crypto)?;
        }
        Ok(vault.header().to_json())
    })
    .await
}

#[derive(uniffi::Record)]
pub struct VaultRecovery {
    /// Persist it; it is not secret.
    pub header_json: String,
    /// Show once; `VaultUnlock::Recovery` opens the vault with them.
    pub words: String,
}

/// Opens with `current`, then gives the vault a fresh 24-word recovery slot (replacing any previous
/// one, whose words stop working). Returns the header to persist and the words.
#[uniffi::export]
pub async fn vault_add_recovery_slot(
    header_json: String,
    current: VaultUnlock,
) -> CoreResult<VaultRecovery> {
    off_thread(move || {
        let header = VaultHeader::from_json(&header_json).map_err(crypto)?;
        let mut vault = with_unlock(&current, |u| Vault::unlock(header, u))?;
        let old: Vec<u32> = vault
            .header()
            .slots
            .iter()
            .filter(|s| matches!(s.kind, SlotKind::Recovery))
            .map(|s| s.id)
            .collect();
        let seed = mail_crypto::random_key().map_err(crypto)?;
        vault
            .add_slot(&Unlock::Recovery(&seed), Argon2Params::DEFAULT)
            .map_err(crypto)?;
        for id in old {
            vault.remove_slot(id).map_err(crypto)?;
        }
        Ok(VaultRecovery {
            header_json: vault.header().to_json(),
            words: String::clone(&mail_crypto::seed_to_words(&seed)),
        })
    })
    .await
}

/// Whether the 24 words can open this vault.
#[uniffi::export]
pub fn vault_has_recovery(header_json: String) -> CoreResult<bool> {
    let header = VaultHeader::from_json(&header_json).map_err(crypto)?;
    Ok(header
        .slots
        .iter()
        .any(|s| matches!(s.kind, SlotKind::Recovery)))
}

fn secret_key(database_key: &[u8]) -> CoreResult<mail_crypto::Key32> {
    Ok(mail_crypto::derive_key(
        &*zeroize::Zeroizing::new(key32(database_key)?),
        "vault/account-secret",
    ))
}

fn secret_aad(account_id: &str) -> Vec<u8> {
    format!("omb/v1/vault/account-secret/{account_id}").into_bytes()
}

/// Seals an account password under a key derived from the database key, so the keystore copy is
/// useless without unlocking the vault. Bound to `account_id`.
#[uniffi::export]
pub fn vault_seal_secret(
    database_key: Vec<u8>,
    account_id: String,
    secret: String,
) -> CoreResult<Vec<u8>> {
    let secret = zeroize::Zeroizing::new(secret);
    mail_crypto::seal(
        &*secret_key(&database_key)?,
        secret.as_bytes(),
        &secret_aad(&account_id),
    )
    .map_err(crypto)
}

/// Inverse of `vault_seal_secret`; `CoreError::Auth` with another key or account.
#[uniffi::export]
pub fn vault_open_secret(
    database_key: Vec<u8>,
    account_id: String,
    sealed: Vec<u8>,
) -> CoreResult<String> {
    let plain = mail_crypto::open(
        &*secret_key(&database_key)?,
        &sealed,
        &secret_aad(&account_id),
    )
    .map_err(crypto)?;
    String::from_utf8(plain.to_vec()).map_err(|_| CoreError::InvalidInput {
        message: "sealed secret is not UTF-8".into(),
    })
}

/// The passkeys that can open this vault.
#[uniffi::export]
pub fn vault_prf_slots(header_json: String) -> CoreResult<Vec<VaultPasskey>> {
    let header = VaultHeader::from_json(&header_json).map_err(crypto)?;
    Ok(header
        .slots
        .iter()
        .filter_map(|slot| match &slot.kind {
            SlotKind::Prf {
                credential_id,
                salt,
                name,
            } => Some(VaultPasskey {
                credential_id: credential_id.clone(),
                salt: salt.to_vec(),
                name: name.clone(),
            }),
            _ => None,
        })
        .collect())
}

/// Opens with `current` (another method: a passkey is never the only one), then adds a passkey
/// slot. `output` is the PRF result of `credential_id` on `salt` (32 random bytes picked before
/// asking the authenticator, e.g. `vault_random_key`). Returns the header to persist.
#[uniffi::export]
pub async fn vault_add_prf_slot(
    header_json: String,
    current: VaultUnlock,
    credential_id: Vec<u8>,
    salt: Vec<u8>,
    name: String,
    output: Vec<u8>,
) -> CoreResult<String> {
    off_thread(move || {
        let header = VaultHeader::from_json(&header_json).map_err(crypto)?;
        let mut vault = with_unlock(&current, |u| Vault::unlock(header, u))?;
        let output = zeroize::Zeroizing::new(key32(&output)?);
        vault
            .add_prf_slot(&credential_id, key32(&salt)?, &name, &output)
            .map_err(crypto)?;
        Ok(vault.header().to_json())
    })
    .await
}

/// Drops a passkey slot; needs no secret (the other methods stay). Returns the header to persist.
#[uniffi::export]
pub fn vault_remove_prf_slot(header_json: String, credential_id: Vec<u8>) -> CoreResult<String> {
    let mut header = VaultHeader::from_json(&header_json).map_err(crypto)?;
    header.remove_prf_slot(&credential_id).map_err(crypto)?;
    Ok(header.to_json())
}

/// Turns local encryption off: decrypts `<data_directory>/mail.db` in place (verified copy, then
/// rename). Call before the database is opened. Already plaintext: no-op; wrong key: `Storage` error.
#[uniffi::export]
pub async fn vault_decrypt_database(data_directory: String, key: Vec<u8>) -> CoreResult<()> {
    off_thread(move || {
        let key = zeroize::Zeroizing::new(key32(&key)?);
        let path = std::path::Path::new(&data_directory).join("mail.db");
        mail_store::decrypt_in_place(&path, &key).map_err(Into::into)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn create_unlock_replace() {
        let keystore = || VaultUnlock::Keystore { key: vec![7; 32] };
        let pin = |p: &str| VaultUnlock::Pin {
            pin: p.into(),
            hardware_secret: vec![9; 32],
        };
        let created = block(vault_create(keystore())).unwrap();
        assert_eq!(
            block(vault_unlock(created.header_json.clone(), keystore())).unwrap(),
            created.key
        );

        let header = block(vault_replace_method(
            created.header_json,
            keystore(),
            pin("1234"),
        ))
        .unwrap();
        assert_eq!(
            block(vault_unlock(header.clone(), pin("1234"))).unwrap(),
            created.key
        );
        assert!(matches!(
            block(vault_unlock(header.clone(), pin("0000"))),
            Err(CoreError::Auth)
        ));
        assert!(matches!(
            block(vault_unlock(header, keystore())),
            Err(CoreError::Auth)
        ));
    }

    #[test]
    fn recovery_slot_survives_method_changes() {
        let pin = |p: &str| VaultUnlock::Pin {
            pin: p.into(),
            hardware_secret: vec![9; 32],
        };
        let words = |w: &str| VaultUnlock::Recovery { words: w.into() };
        let created = block(vault_create(pin("123456"))).unwrap();
        assert!(!vault_has_recovery(created.header_json.clone()).unwrap());
        assert!(matches!(
            block(vault_add_recovery_slot(
                created.header_json.clone(),
                pin("000000")
            )),
            Err(CoreError::Auth)
        ));
        let first = block(vault_add_recovery_slot(created.header_json, pin("123456"))).unwrap();
        assert!(vault_has_recovery(first.header_json.clone()).unwrap());
        assert_eq!(first.words.split(' ').count(), 24);
        // Spaces and case do not matter.
        let typed = format!("  {}  ", first.words.to_uppercase().replace(' ', "\n "));
        assert_eq!(
            block(vault_unlock(first.header_json.clone(), words(&typed))).unwrap(),
            created.key
        );

        // A new phrase replaces the old one.
        let second = block(vault_add_recovery_slot(
            first.header_json.clone(),
            words(&first.words),
        ))
        .unwrap();
        assert_ne!(second.words, first.words);
        assert!(matches!(
            block(vault_unlock(
                second.header_json.clone(),
                words(&first.words)
            )),
            Err(CoreError::Auth)
        ));
        // The PIN can be replaced from the words (forgotten PIN); the words stay.
        let header = block(vault_replace_method(
            second.header_json,
            words(&second.words),
            pin("654321"),
        ))
        .unwrap();
        assert_eq!(
            block(vault_unlock(header.clone(), pin("654321"))).unwrap(),
            created.key
        );
        assert_eq!(
            block(vault_unlock(header.clone(), words(&second.words))).unwrap(),
            created.key
        );
        assert!(matches!(
            block(vault_unlock(header, words("not a phrase"))),
            Err(CoreError::InvalidInput { .. })
        ));
    }

    #[test]
    fn sealed_secrets() {
        let key = vec![4; 32];
        let sealed = vault_seal_secret(key.clone(), "a1".into(), "imap pw".into()).unwrap();
        assert_eq!(
            vault_open_secret(key.clone(), "a1".into(), sealed.clone()).unwrap(),
            "imap pw"
        );
        assert!(matches!(
            vault_open_secret(key, "a2".into(), sealed.clone()),
            Err(CoreError::Auth)
        ));
        assert!(matches!(
            vault_open_secret(vec![5; 32], "a1".into(), sealed),
            Err(CoreError::Auth)
        ));
    }

    #[test]
    fn passkey_slots() {
        let pin = |p: &str| VaultUnlock::Pin {
            pin: p.into(),
            hardware_secret: vec![9; 32],
        };
        let prf = |output: u8| VaultUnlock::Prf {
            credential_id: b"cred".to_vec(),
            output: vec![output; 32],
        };
        let created = block(vault_create(pin("123456"))).unwrap();
        // Adding needs the current method.
        let add = |header: String, current| {
            block(vault_add_prf_slot(
                header,
                current,
                b"cred".to_vec(),
                vec![3; 32],
                "Phone".into(),
                vec![5; 32],
            ))
        };
        assert!(matches!(
            add(created.header_json.clone(), pin("000000")),
            Err(CoreError::Auth)
        ));
        let header = add(created.header_json, pin("123456")).unwrap();
        let slots = vault_prf_slots(header.clone()).unwrap();
        assert_eq!(slots.len(), 1);
        assert_eq!(
            (slots[0].credential_id.as_slice(), slots[0].salt.as_slice()),
            (b"cred".as_slice(), [3u8; 32].as_slice())
        );
        assert_eq!(
            block(vault_unlock(header.clone(), prf(5))).unwrap(),
            created.key
        );
        assert!(matches!(
            block(vault_unlock(header.clone(), prf(6))),
            Err(CoreError::Auth)
        ));
        // Changing the method keeps the passkey.
        let header = block(vault_replace_method(
            header,
            pin("123456"),
            VaultUnlock::Passphrase {
                passphrase: "a long passphrase".into(),
            },
        ))
        .unwrap();
        assert_eq!(
            block(vault_unlock(header.clone(), prf(5))).unwrap(),
            created.key
        );
        let header = vault_remove_prf_slot(header, b"cred".to_vec()).unwrap();
        assert!(vault_prf_slots(header.clone()).unwrap().is_empty());
        assert!(matches!(
            block(vault_unlock(header, prf(5))),
            Err(CoreError::Auth)
        ));
    }
}
