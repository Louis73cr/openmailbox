//! Open Mailbox cryptography: hybrid post-quantum primitives and the local vault.
//! See `docs/vault/README.md`. Only RustCrypto building blocks; every secret is zeroized on drop.

pub mod chain;
pub mod sync;
mod vault;

pub use vault::{SlotKind, Unlock, VAULT_VERSION, Vault, VaultHeader, VaultSlot};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use ed25519_dalek::Signer as _;
use hkdf::Hkdf;
use ml_dsa::{EncodedSignature, EncodedVerifyingKey, ExpandedSigningKey, MlDsa65};
use serde::{Deserialize, Serialize};
use sha2::Sha512;
use x_wing::{Decapsulate, Encapsulate, KeyExport};
use zeroize::{Zeroize, Zeroizing};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("decryption failed: wrong key or corrupted data")]
    Decrypt,
    #[error("invalid signature")]
    BadSignature,
    #[error("invalid key")]
    InvalidKey,
    #[error("invalid input: {0}")]
    Invalid(&'static str),
    #[error("system random generator failed")]
    Rng,
    #[error("key derivation failed")]
    Kdf,
}

pub type Result<T> = std::result::Result<T, Error>;

/// A 32-byte secret, wiped on drop.
pub type Key32 = Zeroizing<[u8; 32]>;

/// Fresh random secret from the OS generator.
pub fn random_key() -> Result<Key32> {
    let mut k = Zeroizing::new([0u8; 32]);
    getrandom::fill(k.as_mut()).map_err(|_| Error::Rng)?;
    Ok(k)
}

/// Random 256-bit token, URL-safe (64 lowercase hex chars): session ids, OAuth state, PKCE
/// verifiers. Panics only if the OS random generator fails.
pub fn random_token() -> String {
    sync::hex(&*random_key().expect("OS random generator"))
}

// ---------------------------------------------------------------- KDFs

/// HKDF-SHA-512 with info = "omb/v1/" || label. `ikm` must already be high-entropy key material.
pub fn derive_key(ikm: &[u8], label: &str) -> Key32 {
    let mut info = Vec::with_capacity(7 + label.len());
    info.extend_from_slice(b"omb/v1/");
    info.extend_from_slice(label.as_bytes());
    let mut out = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha512>::new(None, ikm)
        .expand(&info, out.as_mut())
        .expect("32 bytes is a valid HKDF-SHA-512 output length");
    out
}

/// Argon2id cost parameters. Stored next to each passphrase/PIN slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Argon2Params {
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
}

impl Argon2Params {
    /// Release parameters: m = 256 MiB, t = 3, p = 1.
    pub const DEFAULT: Self = Self {
        m_kib: 256 * 1024,
        t: 3,
        p: 1,
    };
    /// Cheap parameters, for tests only.
    pub const INSECURE_TEST: Self = Self {
        m_kib: 64,
        t: 1,
        p: 1,
    };
}

/// Argon2id(secret, salt) -> 32-byte key.
pub fn argon2id(secret: &[u8], salt: &[u8; 16], params: Argon2Params) -> Result<Key32> {
    let p =
        argon2::Params::new(params.m_kib, params.t, params.p, Some(32)).map_err(|_| Error::Kdf)?;
    let mut out = Zeroizing::new([0u8; 32]);
    argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, p)
        .hash_password_into(secret, salt, out.as_mut())
        .map_err(|_| Error::Kdf)?;
    Ok(out)
}

// ---------------------------------------------------------------- AEAD

const NONCE_LEN: usize = 24;

/// XChaCha20-Poly1305. Output = random 24-byte nonce || ciphertext || tag.
pub fn seal(key: &[u8; 32], plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce).map_err(|_| Error::Rng)?;
    let ct = XChaCha20Poly1305::new(key.into())
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| Error::Invalid("plaintext too long"))?;
    let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Inverse of [`seal`]. Fails on wrong key, tampered ciphertext or wrong `aad`.
pub fn open(key: &[u8; 32], sealed: &[u8], aad: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    if sealed.len() < NONCE_LEN + 16 {
        return Err(Error::Decrypt);
    }
    let (nonce, ct) = sealed.split_at(NONCE_LEN);
    let nonce = XNonce::try_from(nonce).map_err(|_| Error::Decrypt)?;
    XChaCha20Poly1305::new(key.into())
        .decrypt(&nonce, Payload { msg: ct, aad })
        .map(Zeroizing::new)
        .map_err(|_| Error::Decrypt)
}

// ---------------------------------------------------------------- KEM: X-Wing (X25519 + ML-KEM-768)

pub const KEM_PUBLIC_KEY_LEN: usize = x_wing::ENCAPSULATION_KEY_SIZE;
pub const KEM_CIPHERTEXT_LEN: usize = x_wing::CIPHERTEXT_SIZE;

/// X-Wing decapsulation key (32-byte seed, expanded on use). Zeroized on drop by `x-wing`.
pub struct KemSecretKey(x_wing::DecapsulationKey);

#[derive(Clone, PartialEq, Eq)]
pub struct KemPublicKey(x_wing::EncapsulationKey);

impl KemSecretKey {
    pub fn generate() -> Result<Self> {
        Ok(Self::from_seed(&*random_key()?))
    }

    /// Deterministic: the X-Wing secret key *is* this 32-byte seed.
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self(x_wing::DecapsulationKey::from(*seed))
    }

    pub fn public(&self) -> KemPublicKey {
        KemPublicKey(x_wing::Decapsulator::encapsulation_key(&self.0).clone())
    }

    pub fn decapsulate(&self, ciphertext: &[u8]) -> Result<Key32> {
        let ct = x_wing::Ciphertext::try_from(ciphertext)
            .map_err(|_| Error::Invalid("KEM ciphertext length"))?;
        let mut ss = self.0.decapsulate(&ct);
        let out = Zeroizing::new(ss.0);
        ss.zeroize();
        Ok(out)
    }
}

impl KemPublicKey {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        x_wing::EncapsulationKey::try_from(bytes)
            .map(Self)
            .map_err(|_| Error::InvalidKey)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        self.0.to_bytes().to_vec()
    }

    /// Returns (ciphertext, shared secret).
    pub fn encapsulate(&self) -> (Vec<u8>, Key32) {
        let (ct, mut ss) = self.0.encapsulate();
        let out = Zeroizing::new(ss.0);
        ss.zeroize();
        (ct.to_vec(), out)
    }
}

// ---------------------------------------------------------------- Hybrid signature: Ed25519 + ML-DSA-65

const SIG_DOMAIN: &[u8] = b"omb/v1/hybrid-sig";
const ED_SIG_LEN: usize = 64;
const ED_PK_LEN: usize = 32;
pub const SIGNATURE_LEN: usize = ED_SIG_LEN + 3309;
pub const VERIFYING_KEY_LEN: usize = ED_PK_LEN + 1952;

/// Both secret halves zeroize themselves on drop.
pub struct SigningKey {
    ed: ed25519_dalek::SigningKey,
    pq: ExpandedSigningKey<MlDsa65>,
}

#[derive(Clone, PartialEq)]
pub struct VerifyingKey {
    ed: ed25519_dalek::VerifyingKey,
    pq: ml_dsa::VerifyingKey<MlDsa65>,
}

/// Message actually signed by both algorithms: domain || len(ctx) || ctx || msg.
fn signed_message(context: &[u8], msg: &[u8]) -> Result<Vec<u8>> {
    let len = u8::try_from(context.len())
        .map_err(|_| Error::Invalid("signature context longer than 255 bytes"))?;
    let mut m = Vec::with_capacity(SIG_DOMAIN.len() + 1 + context.len() + msg.len());
    m.extend_from_slice(SIG_DOMAIN);
    m.push(len);
    m.extend_from_slice(context);
    m.extend_from_slice(msg);
    Ok(m)
}

impl SigningKey {
    pub fn generate() -> Result<Self> {
        Ok(Self::from_seed(&*random_key()?))
    }

    /// Deterministic: each half gets its own HKDF-derived seed.
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        let ed = ed25519_dalek::SigningKey::from_bytes(&derive_key(seed, "sig/ed25519"));
        let pq_seed = derive_key(seed, "sig/ml-dsa-65");
        let mut pq_seed_arr = ml_dsa::Seed::from(*pq_seed);
        let pq = ExpandedSigningKey::<MlDsa65>::from_seed(&pq_seed_arr);
        pq_seed_arr.zeroize();
        Self { ed, pq }
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        VerifyingKey {
            ed: self.ed.verifying_key(),
            pq: self.pq.verifying_key(),
        }
    }

    /// Returns ed25519_sig (64) || ml_dsa_65_sig (3309). `context` (<= 255 bytes) says what is signed.
    pub fn sign(&self, context: &[u8], msg: &[u8]) -> Result<Vec<u8>> {
        let m = signed_message(context, msg)?;
        let ed = self.ed.sign(&m);
        let pq = self
            .pq
            .sign_randomized(&m, SIG_DOMAIN, &mut getrandom::SysRng)
            .map_err(|_| Error::Rng)?;
        let mut out = Vec::with_capacity(SIGNATURE_LEN);
        out.extend_from_slice(&ed.to_bytes());
        out.extend_from_slice(&pq.encode());
        Ok(out)
    }
}

impl VerifyingKey {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != VERIFYING_KEY_LEN {
            return Err(Error::InvalidKey);
        }
        let (ed, pq) = bytes.split_at(ED_PK_LEN);
        let ed = ed25519_dalek::VerifyingKey::from_bytes(ed.try_into().unwrap())
            .map_err(|_| Error::InvalidKey)?;
        let pq = EncodedVerifyingKey::<MlDsa65>::try_from(pq).map_err(|_| Error::InvalidKey)?;
        Ok(Self {
            ed,
            pq: ml_dsa::VerifyingKey::decode(&pq),
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(VERIFYING_KEY_LEN);
        out.extend_from_slice(self.ed.as_bytes());
        out.extend_from_slice(&self.pq.encode());
        out
    }

    /// Succeeds only if BOTH signatures verify.
    pub fn verify(&self, context: &[u8], msg: &[u8], signature: &[u8]) -> Result<()> {
        if signature.len() != SIGNATURE_LEN {
            return Err(Error::BadSignature);
        }
        let m = signed_message(context, msg)?;
        let (ed, pq) = signature.split_at(ED_SIG_LEN);
        let ed = ed25519_dalek::Signature::from_bytes(ed.try_into().unwrap());
        let ed_ok = self.ed.verify_strict(&m, &ed).is_ok();
        let pq_ok = EncodedSignature::<MlDsa65>::try_from(pq)
            .ok()
            .and_then(|enc| ml_dsa::Signature::<MlDsa65>::decode(&enc))
            .is_some_and(|sig| self.pq.verify_with_context(&m, SIG_DOMAIN, &sig));
        if ed_ok && pq_ok {
            Ok(())
        } else {
            Err(Error::BadSignature)
        }
    }
}

// ---------------------------------------------------------------- Device keys and recovery phrase

/// A chain member: X-Wing key (encryption) + hybrid signing key, all derived from one seed.
pub struct DeviceKeys {
    seed: Key32,
    pub kem: KemSecretKey,
    pub sig: SigningKey,
}

impl DeviceKeys {
    pub fn generate() -> Result<Self> {
        Ok(Self::from_seed(&*random_key()?))
    }

    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self {
            kem: KemSecretKey::from_seed(&derive_key(seed, "device/kem")),
            sig: SigningKey::from_seed(&derive_key(seed, "device/sig")),
            seed: Zeroizing::new(*seed),
        }
    }

    /// The "recovery device", fully determined by the 24-word recovery seed.
    pub fn recovery(recovery_seed: &[u8; 32]) -> Self {
        Self::from_seed(&derive_key(recovery_seed, "recovery/device"))
    }

    /// Seed to persist (encrypted, in the vault) so the device keeps its keys.
    pub fn seed(&self) -> &[u8; 32] {
        &self.seed
    }
}

/// 32-byte seed -> 24 BIP39 English words (last word carries the checksum).
pub fn seed_to_words(seed: &[u8; 32]) -> Zeroizing<String> {
    let m = bip39::Mnemonic::from_entropy(seed).expect("32 bytes is valid BIP39 entropy");
    Zeroizing::new(m.to_string())
}

/// 24 words -> 32-byte seed. Rejects unknown words, wrong word count and bad checksum.
pub fn words_to_seed(words: &str) -> Result<Key32> {
    let normalized = Zeroizing::new(
        words
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase(),
    );
    let m = bip39::Mnemonic::parse_in_normalized(bip39::Language::English, &normalized)
        .map_err(|_| Error::Invalid("recovery phrase"))?;
    let (mut entropy, len) = m.to_entropy_array();
    let mut out = Zeroizing::new([0u8; 32]);
    let ok = len == 32;
    if ok {
        out.copy_from_slice(&entropy[..32]);
    }
    entropy.zeroize();
    ok.then_some(out)
        .ok_or(Error::Invalid("recovery phrase must have 24 words"))
}
