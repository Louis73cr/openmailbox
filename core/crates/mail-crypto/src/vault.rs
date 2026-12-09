//! Local vault: a random DEK (e.g. SQLCipher key) wrapped by a random vault key VK,
//! VK itself wrapped once per unlock slot. Changing an unlock method never touches the DEK.

use crate::{Argon2Params, Error, Key32, Result, argon2id, derive_key, open, random_key, seal};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

pub const VAULT_VERSION: u32 = 1;

/// Persisted, non-secret vault description (store it as JSON next to the encrypted data).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultHeader {
    pub version: u32,
    /// DEK sealed under VK.
    pub wrapped_dek: Vec<u8>,
    pub slots: Vec<VaultSlot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultSlot {
    pub id: u32,
    pub kind: SlotKind,
    /// VK sealed under this slot's KEK.
    pub wrapped_vk: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SlotKind {
    /// KEK = HKDF(Argon2id(passphrase)).
    Passphrase {
        salt: [u8; 16],
        params: Argon2Params,
    },
    /// KEK = HKDF(32-byte key held by the OS keystore).
    Keystore,
    /// KEK = HKDF(Argon2id(PIN) || hardware-bound secret).
    Pin {
        salt: [u8; 16],
        params: Argon2Params,
    },
    /// KEK = HKDF(24-word recovery seed).
    Recovery,
    /// KEK = HKDF(WebAuthn PRF output of passkey `credential_id` evaluated on `salt`).
    /// Only ever added next to another kind of slot (`Vault::add_prf_slot`).
    Prf {
        credential_id: Vec<u8>,
        salt: [u8; 32],
        /// Shown to the user, not secret.
        #[serde(default)]
        name: String,
    },
}

/// Secret presented to create or open a slot.
pub enum Unlock<'a> {
    Passphrase(&'a str),
    Keystore(&'a [u8; 32]),
    Pin {
        pin: &'a str,
        hw_secret: &'a [u8; 32],
    },
    Recovery(&'a [u8; 32]),
    /// Opens the slot of this passkey only.
    Prf {
        credential_id: &'a [u8],
        output: &'a [u8; 32],
    },
}

impl Unlock<'_> {
    fn matches(&self, kind: &SlotKind) -> bool {
        matches!(
            (self, kind),
            (Unlock::Passphrase(_), SlotKind::Passphrase { .. })
                | (Unlock::Keystore(_), SlotKind::Keystore)
                | (Unlock::Pin { .. }, SlotKind::Pin { .. })
                | (Unlock::Recovery(_), SlotKind::Recovery)
        ) || matches!(
            (self, kind),
            (Unlock::Prf { credential_id, .. }, SlotKind::Prf { credential_id: slot, .. }) if credential_id == slot
        )
    }

    fn new_kind(&self, params: Argon2Params) -> Result<SlotKind> {
        let salt = || -> Result<[u8; 16]> {
            let mut s = [0u8; 16];
            getrandom::fill(&mut s).map_err(|_| Error::Rng)?;
            Ok(s)
        };
        Ok(match self {
            Unlock::Passphrase(_) => SlotKind::Passphrase {
                salt: salt()?,
                params,
            },
            Unlock::Keystore(_) => SlotKind::Keystore,
            Unlock::Pin { .. } => SlotKind::Pin {
                salt: salt()?,
                params,
            },
            Unlock::Recovery(_) => SlotKind::Recovery,
            Unlock::Prf { .. } => return Err(Error::Invalid("add passkeys with add_prf_slot")),
        })
    }

    fn kek(&self, kind: &SlotKind) -> Result<Key32> {
        match (self, kind) {
            (Unlock::Passphrase(p), SlotKind::Passphrase { salt, params }) => Ok(derive_key(
                &*argon2id(p.as_bytes(), salt, *params)?,
                "vault/kek/passphrase",
            )),
            (Unlock::Keystore(k), SlotKind::Keystore) => Ok(derive_key(*k, "vault/kek/keystore")),
            (Unlock::Pin { pin, hw_secret }, SlotKind::Pin { salt, params }) => {
                let mut ikm = Zeroizing::new([0u8; 64]);
                ikm[..32].copy_from_slice(&*argon2id(pin.as_bytes(), salt, *params)?);
                ikm[32..].copy_from_slice(*hw_secret);
                Ok(derive_key(&*ikm, "vault/kek/pin"))
            }
            (Unlock::Recovery(seed), SlotKind::Recovery) => {
                Ok(derive_key(*seed, "vault/kek/recovery"))
            }
            (Unlock::Prf { output, .. }, SlotKind::Prf { .. }) => Ok(derive_key(*output, "vault/kek/prf")),
            _ => Err(Error::Invalid("unlock method does not match slot")),
        }
    }
}

/// AAD binds a wrapped VK to its slot id and kind, so slots cannot be swapped around.
fn slot_aad(id: u32, kind: &SlotKind) -> Vec<u8> {
    let tag = match kind {
        SlotKind::Passphrase { .. } => "passphrase",
        SlotKind::Keystore => "keystore",
        SlotKind::Pin { .. } => "pin",
        SlotKind::Recovery => "recovery",
        SlotKind::Prf { .. } => "prf",
    };
    format!("omb/v1/vault/slot/{id}/{tag}").into_bytes()
}

const DEK_AAD: &[u8] = b"omb/v1/vault/dek";

/// An unlocked vault. VK and DEK are wiped on drop.
pub struct Vault {
    header: VaultHeader,
    vk: Key32,
    dek: Key32,
}

impl Vault {
    /// New vault with fresh random VK and DEK, openable by `first`.
    pub fn create(first: &Unlock, params: Argon2Params) -> Result<Self> {
        let vk = random_key()?;
        let dek = random_key()?;
        let header = VaultHeader {
            version: VAULT_VERSION,
            wrapped_dek: seal(&vk, &*dek, DEK_AAD)?,
            slots: Vec::new(),
        };
        let mut v = Self { header, vk, dek };
        v.add_slot(first, params)?;
        Ok(v)
    }

    /// Tries every slot of the matching kind.
    pub fn unlock(header: VaultHeader, how: &Unlock) -> Result<Self> {
        if header.version != VAULT_VERSION {
            return Err(Error::Invalid("unsupported vault version"));
        }
        for slot in header.slots.iter().filter(|s| how.matches(&s.kind)) {
            let kek = how.kek(&slot.kind)?;
            let Ok(vk) = open(&kek, &slot.wrapped_vk, &slot_aad(slot.id, &slot.kind)) else {
                continue;
            };
            let vk = to_key(&vk)?;
            let dek = to_key(&open(&vk, &header.wrapped_dek, DEK_AAD)?)?;
            return Ok(Self { header, vk, dek });
        }
        Err(Error::Decrypt)
    }

    pub fn dek(&self) -> &[u8; 32] {
        &self.dek
    }

    /// Persist this after every change.
    pub fn header(&self) -> &VaultHeader {
        &self.header
    }

    /// Returns the new slot id.
    pub fn add_slot(&mut self, how: &Unlock, params: Argon2Params) -> Result<u32> {
        self.push_slot(how.new_kind(params)?, how)
    }

    /// Adds a passkey slot: `output` is the PRF result of `credential_id` on `salt` (random,
    /// chosen by the caller before asking the authenticator). Never the vault's only method.
    pub fn add_prf_slot(
        &mut self,
        credential_id: &[u8],
        salt: [u8; 32],
        name: &str,
        output: &[u8; 32],
    ) -> Result<u32> {
        if credential_id.is_empty() {
            return Err(Error::Invalid("empty credential id"));
        }
        if self.header.prf_slots().any(|(_, id, _)| id == credential_id) {
            return Err(Error::Invalid("passkey already added"));
        }
        let kind = SlotKind::Prf {
            credential_id: credential_id.to_vec(),
            salt,
            name: name.to_owned(),
        };
        self.push_slot(
            kind,
            &Unlock::Prf {
                credential_id,
                output,
            },
        )
    }

    /// Removes the slot of this passkey (header only, see `VaultHeader::remove_prf_slot`).
    pub fn remove_prf_slot(&mut self, credential_id: &[u8]) -> Result<()> {
        self.header.remove_prf_slot(credential_id)
    }

    fn push_slot(&mut self, kind: SlotKind, how: &Unlock) -> Result<u32> {
        let id = self
            .header
            .slots
            .iter()
            .map(|s| s.id + 1)
            .max()
            .unwrap_or(0);
        let wrapped_vk = seal(&*how.kek(&kind)?, &*self.vk, &slot_aad(id, &kind))?;
        self.header.slots.push(VaultSlot {
            id,
            kind,
            wrapped_vk,
        });
        Ok(id)
    }

    /// Refuses to remove the last slot (that would lose the data), or the last one that is not a
    /// passkey (a passkey is never the only way in).
    pub fn remove_slot(&mut self, id: u32) -> Result<()> {
        let pos = self
            .header
            .slots
            .iter()
            .position(|s| s.id == id)
            .ok_or(Error::Invalid("no such slot"))?;
        if !self
            .header
            .slots
            .iter()
            .any(|s| s.id != id && !matches!(s.kind, SlotKind::Prf { .. }))
        {
            return Err(Error::Invalid("cannot remove the last slot"));
        }
        self.header.slots.remove(pos);
        Ok(())
    }

    /// Re-wraps VK in passphrase slot `id` under a new passphrase (new salt). DEK and VK unchanged.
    pub fn change_passphrase(&mut self, id: u32, new: &str, params: Argon2Params) -> Result<()> {
        let slot = self
            .header
            .slots
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or(Error::Invalid("no such slot"))?;
        if !matches!(slot.kind, SlotKind::Passphrase { .. }) {
            return Err(Error::Invalid("not a passphrase slot"));
        }
        let how = Unlock::Passphrase(new);
        slot.kind = how.new_kind(params)?;
        slot.wrapped_vk = seal(
            &*how.kek(&slot.kind)?,
            &*self.vk,
            &slot_aad(slot.id, &slot.kind),
        )?;
        Ok(())
    }
}

impl VaultHeader {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("header serializes")
    }

    /// (slot id, credential id, salt) of every passkey slot.
    pub fn prf_slots(&self) -> impl Iterator<Item = (u32, &[u8], &[u8; 32])> {
        self.slots.iter().filter_map(|s| match &s.kind {
            SlotKind::Prf {
                credential_id,
                salt,
                ..
            } => Some((s.id, credential_id.as_slice(), salt)),
            _ => None,
        })
    }

    /// Dropping a passkey needs no secret: it only takes a way in away, the other slots stay.
    pub fn remove_prf_slot(&mut self, credential_id: &[u8]) -> Result<()> {
        let before = self.slots.len();
        self.slots.retain(|s| {
            !matches!(&s.kind, SlotKind::Prf { credential_id: c, .. } if c == credential_id)
        });
        if self.slots.len() == before {
            return Err(Error::Invalid("no such passkey"));
        }
        Ok(())
    }

    pub fn from_json(s: &str) -> Result<Self> {
        let h: Self = serde_json::from_str(s).map_err(|_| Error::Invalid("vault header"))?;
        if h.version != VAULT_VERSION {
            return Err(Error::Invalid("unsupported vault version"));
        }
        Ok(h)
    }
}

fn to_key(bytes: &[u8]) -> Result<Key32> {
    if bytes.len() != 32 {
        return Err(Error::Decrypt);
    }
    let mut k = Zeroizing::new([0u8; 32]);
    k.copy_from_slice(bytes);
    Ok(k)
}
