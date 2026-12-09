//! Encrypted sync between devices (docs/vault/README.md, phases 2 and 3): one `SyncDevice` per data
//! directory, talking to the `/api/sync` routes of an Open Mailbox server (mail-web), which only
//! stores opaque blocks; mail-web's own per-user device uses that store in-process ([`SyncStore`]). All crypto is `mail_crypto::sync`; this file moves bytes and persists them.
//!
//! V1 records (object / field; values UTF-8, JSON when structured):
//! `account/<email>`: `config` (AccountConfig JSON), `password`, `smtpPassword`;
//! `identity/<email>`: `name`; `signature/<email>`: `text`; `settings`: one field per setting.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mail_crypto::chain::{Block, Update};
use mail_crypto::sync::{self, Device};
use mail_crypto::{Key32, derive_key};
use zeroize::Zeroizing;

use crate::{CoreError, CoreResult};

/// Where the chain lives: the server URL (e.g. `https://mail.example.org`) and a bearer token
/// (session or OIDC access token), as for the mail-web RPC.
#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize), serde(rename_all = "camelCase"))]
pub struct SyncServer {
    pub url: String,
    pub token: Option<String>,
}

/// One field of the synced state. `value: None` deletes it (in `push`).
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize), serde(rename_all = "camelCase"))]
pub struct SyncRecord {
    pub object: String,
    pub field: String,
    pub value: Option<String>,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize), serde(rename_all = "camelCase"))]
pub struct SyncDeviceInfo {
    /// 64 hex chars: BLAKE3 of the device's public keys.
    pub fingerprint: String,
    pub is_self: bool,
    /// The device of the 24 words.
    pub is_recovery: bool,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize), serde(rename_all = "camelCase"))]
pub struct ChainStatus {
    pub member: bool,
    /// Short code of the chain (e.g. `3fa9c-01b7e`): equal on both screens when adding by QR.
    pub chain_code: Option<String>,
    pub fingerprint: String,
    pub length: u64,
    pub epoch: u64,
    /// Unix seconds of the last pull that verified the whole chain ("last verified sync"); 0 = never.
    pub last_verified: u64,
}

static DEVICES: LazyLock<Mutex<HashMap<PathBuf, Arc<SyncDevice>>>> = LazyLock::new(Default::default);

#[derive(uniffi::Object)]
pub struct SyncDevice {
    dir: PathBuf,
    key: Key32,
    /// Held for a whole operation (network included): steps of one device never interleave.
    device: Mutex<Device>,
    agent: ureq::Agent,
}

fn crypto(error: mail_crypto::Error) -> CoreError {
    CoreError::InvalidInput {
        message: error.to_string(),
    }
}

fn io(error: impl ToString) -> CoreError {
    CoreError::Storage {
        message: error.to_string(),
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Network off the caller's thread (the JS thread on mobile, a tokio worker in mail-web).
async fn off_thread<T: Send + 'static>(work: impl FnOnce() -> CoreResult<T> + Send + 'static) -> CoreResult<T> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || sender.send(work()));
    receiver.await.map_err(|_| io("sync thread stopped"))?
}

const STATE_FILE: &str = "sync-state.enc";
const BLOCKS_FILE: &str = "sync-blocks";
const MAX_RESPONSE: u64 = 128 * 1024 * 1024;

/// Where the chain is stored: what `/api/sync` serves. Over HTTP for the apps ([`SyncServer`]);
/// mail-web gives its users' devices its own store, so they never make outgoing requests.
pub trait SyncStore: Send + Sync {
    /// Blocks `since`.. as frames (`sync::encode_blocks`).
    fn blocks(&self, since: u64) -> CoreResult<Vec<u8>>;
    /// Appends frames; `false` when the chain moved (someone appended first: pull and rebuild).
    fn append(&self, frames: &[u8]) -> CoreResult<bool>;
    fn put_rendezvous(&self, id: &str, bundle: &[u8]) -> CoreResult<()>;
    /// `None` when unknown or expired.
    fn rendezvous(&self, id: &str) -> CoreResult<Option<Vec<u8>>>;
}

struct Http {
    agent: ureq::Agent,
    server: SyncServer,
}

impl Http {
    fn url(&self, path: &str) -> String {
        format!("{}/api/sync/{path}", self.server.url.trim_end_matches('/'))
    }

    fn finish(response: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> CoreResult<(u16, Vec<u8>)> {
        let mut response = response.map_err(|e| CoreError::Network { message: e.to_string() })?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE)
            .read_to_vec()
            .map_err(|e| CoreError::Network { message: e.to_string() })?;
        match status {
            200..=299 | 404 | 409 => Ok((status, body)),
            401 | 403 => Err(CoreError::Auth),
            _ => Err(CoreError::Server {
                message: format!("{status}: {}", String::from_utf8_lossy(&body)),
            }),
        }
    }

    fn get(&self, path: &str) -> CoreResult<(u16, Vec<u8>)> {
        let mut request = self.agent.get(self.url(path));
        if let Some(token) = &self.server.token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        Self::finish(request.call())
    }

    fn send(&self, path: &str, post: bool, body: &[u8]) -> CoreResult<(u16, Vec<u8>)> {
        let url = self.url(path);
        let mut request = if post { self.agent.post(url) } else { self.agent.put(url) };
        if let Some(token) = &self.server.token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        Self::finish(request.send(body))
    }
}

impl SyncStore for Http {
    fn blocks(&self, since: u64) -> CoreResult<Vec<u8>> {
        Ok(self.get(&format!("blocks?since={since}"))?.1)
    }

    fn append(&self, frames: &[u8]) -> CoreResult<bool> {
        Ok(self.send("blocks", true, frames)?.0 != 409)
    }

    fn put_rendezvous(&self, id: &str, bundle: &[u8]) -> CoreResult<()> {
        self.send(&format!("rendezvous/{id}"), false, bundle).map(drop)
    }

    fn rendezvous(&self, id: &str) -> CoreResult<Option<Vec<u8>>> {
        let (status, body) = self.get(&format!("rendezvous/{id}"))?;
        Ok((status != 404).then_some(body))
    }
}

fn fetch(store: &dyn SyncStore, since: u64) -> CoreResult<Vec<Block>> {
    sync::decode_blocks(&store.blocks(since)?).map_err(crypto)
}

fn post(store: &dyn SyncStore, blocks: &[Block]) -> CoreResult<bool> {
    store.append(&sync::encode_blocks(blocks))
}

impl SyncDevice {
    /// Rust callers (mail-web) with the key already in a zeroizing buffer.
    pub fn open_with(dir: &Path, vault_key: &[u8; 32]) -> CoreResult<Arc<Self>> {
        let key = derive_key(vault_key, "ffi/sync-device");
        let mut devices = DEVICES.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(device) = devices.get(dir) {
            if device.key == key {
                return Ok(device.clone());
            }
            // A wiped vault (directory deleted, new key) starts a new device; otherwise the key is wrong.
            if dir.join(STATE_FILE).exists() {
                return Err(CoreError::Auth);
            }
        }
        std::fs::create_dir_all(dir).map_err(io)?;
        let device = match std::fs::read(dir.join(STATE_FILE)) {
            Ok(state) => {
                let blocks = std::fs::read(dir.join(BLOCKS_FILE)).unwrap_or_default();
                Device::load(&key, &state, &blocks).map_err(|e| match e {
                    mail_crypto::Error::Decrypt => CoreError::Auth,
                    other => crypto(other),
                })?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Device::new().map_err(crypto)?,
            Err(e) => return Err(io(e)),
        };
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .build()
            .into();
        let this = Arc::new(Self {
            dir: dir.to_owned(),
            key,
            device: Mutex::new(device),
            agent,
        });
        this.save(&this.device.lock().unwrap())?;
        devices.insert(dir.to_owned(), this.clone());
        Ok(this)
    }

    fn save(&self, device: &Device) -> CoreResult<()> {
        let (state, blocks) = device.save(&self.key).map_err(crypto)?;
        // Blocks first: a crash in between leaves a longer cache, which `load` refuses rather
        // than silently accepting a rollback. ponytail: the device then needs a resync from 0.
        write_file(&self.dir.join(BLOCKS_FILE), &blocks)?;
        write_file(&self.dir.join(STATE_FILE), &state)
    }

    fn http(&self, server: SyncServer) -> Arc<dyn SyncStore> {
        Arc::new(Http {
            agent: self.agent.clone(),
            server,
        })
    }

    fn pull_locked(&self, store: &dyn SyncStore, device: &mut Device) -> CoreResult<()> {
        let new = fetch(store, device.len())?;
        device.accept(new, now()).map_err(crypto)?;
        self.save(device)
    }

    /// Pull, build blocks on the fresh head, post; retried when another device appended first.
    fn append(&self, store: &dyn SyncStore, make: impl Fn(&Device) -> mail_crypto::Result<Vec<Block>>) -> CoreResult<ChainStatus> {
        let mut device = self.device.lock().unwrap();
        for _ in 0..5 {
            self.pull_locked(store, &mut device)?;
            let blocks = make(&device).map_err(crypto)?;
            if post(store, &blocks)? {
                device.accept(blocks, now()).map_err(crypto)?;
                self.save(&device)?;
                return Ok(status(&device));
            }
        }
        Err(CoreError::Server {
            message: "the chain keeps changing, try again".into(),
        })
    }
}

fn status(device: &Device) -> ChainStatus {
    let chain = device.chain();
    ChainStatus {
        member: device.is_member(),
        chain_code: chain.map(|c| sync::chain_code(c.anchor())),
        fingerprint: sync::hex(&device.fingerprint()),
        length: device.len(),
        epoch: chain.map_or(0, |c| c.epoch()),
        last_verified: device.verified_at(),
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> CoreResult<()> {
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, bytes).map_err(io)?;
    std::fs::rename(temporary, path).map_err(io)
}

#[uniffi::export]
impl SyncDevice {
    /// Opens this device's sync state in `data_directory`, sealed under `key` (32 bytes, the local
    /// vault key); generates the device keys on first use.
    #[uniffi::constructor]
    pub fn open(data_directory: String, key: Vec<u8>) -> CoreResult<Arc<SyncDevice>> {
        let key = Zeroizing::new(key);
        let key: &[u8; 32] = key.as_slice().try_into().map_err(|_| CoreError::InvalidInput {
            message: "the vault key must be 32 bytes".into(),
        })?;
        Self::open_with(Path::new(&data_directory), key)
    }

    /// Membership, chain code, length and last verified sync time, from local state.
    pub fn status(&self) -> ChainStatus {
        status(&self.device.lock().unwrap())
    }

    /// Chain members with their fingerprints (the "Devices" screen).
    pub fn devices(&self) -> Vec<SyncDeviceInfo> {
        let device = self.device.lock().unwrap();
        let me = device.fingerprint();
        device.chain().map_or_else(Vec::new, |c| {
            c.members()
                .map(|id| SyncDeviceInfo {
                    fingerprint: sync::hex(id),
                    is_self: *id == me,
                    is_recovery: id == c.anchor(),
                })
                .collect()
        })
    }

    /// Current synced state (last writer wins per field), as of the last pull.
    pub fn records(&self) -> Vec<SyncRecord> {
        let device = self.device.lock().unwrap();
        device.chain().map_or_else(Vec::new, |c| {
            c.records()
                .filter_map(|(object, field, value)| {
                    Some(SyncRecord {
                        object: object.into(),
                        field: field.into(),
                        value: Some(String::from_utf8(value.to_vec()).ok()?),
                    })
                })
                .collect()
        })
    }

    /// Starts a new chain on the server with this device; returns the 24-word recovery phrase,
    /// to show once (it is not kept). Fails if the user already has a chain.
    pub async fn create_chain(self: Arc<Self>, server: SyncServer) -> CoreResult<String> {
        let store = self.http(server);
        self.create_chain_in(store).await
    }

    /// Joins the user's chain with the 24-word phrase (this device is added by the recovery device).
    pub async fn restore(self: Arc<Self>, server: SyncServer, words: String) -> CoreResult<ChainStatus> {
        let store = self.http(server);
        self.restore_in(store, words).await
    }

    /// New device: publishes its public keys for 10 minutes and returns the text to show as a QR.
    /// Then `pull` until `member` (and compare `chain_code` with the scanning device).
    pub async fn offer_qr(self: Arc<Self>, server: SyncServer) -> CoreResult<String> {
        let store = self.http(server);
        self.offer_qr_in(store).await
    }

    /// Member device: adds the device whose QR was scanned (its keys checked against the QR
    /// fingerprint). Returns the added fingerprint.
    pub async fn add_device_from_qr(self: Arc<Self>, server: SyncServer, qr: String) -> CoreResult<String> {
        let store = self.http(server);
        self.add_device_from_qr_in(store, qr).await
    }

    /// Fetches and verifies new blocks; updates the last verified sync time.
    pub async fn pull(self: Arc<Self>, server: SyncServer) -> CoreResult<ChainStatus> {
        let store = self.http(server);
        self.pull_in(store).await
    }

    /// Pulls, then writes these field changes in one encrypted block (no-op when empty).
    pub async fn push(self: Arc<Self>, server: SyncServer, records: Vec<SyncRecord>) -> CoreResult<ChainStatus> {
        let store = self.http(server);
        self.push_in(store, records).await
    }

    /// Removes a device (fingerprint, 64 hex chars), rotates the epoch key and re-writes the
    /// current state under it: the removed device reads nothing new.
    pub async fn revoke(self: Arc<Self>, server: SyncServer, fingerprint: String) -> CoreResult<ChainStatus> {
        let store = self.http(server);
        self.revoke_in(store, fingerprint).await
    }
}

/// The same steps on any [`SyncStore`] (Rust callers: mail-web's in-process store).
impl SyncDevice {
    pub async fn create_chain_in(self: Arc<Self>, store: Arc<dyn SyncStore>) -> CoreResult<String> {
        off_thread(move || {
            let mut device = self.device.lock().unwrap();
            let (words, genesis) = device.create().map_err(crypto)?;
            if !post(&*store, std::slice::from_ref(&genesis))? {
                return Err(CoreError::InvalidInput {
                    message: "a sync chain already exists: restore it with the 24 words or add this device by QR".into(),
                });
            }
            device.accept(vec![genesis], now()).map_err(crypto)?;
            self.save(&device)?;
            Ok(String::clone(&words))
        })
        .await
    }

    /// Joins the user's chain with the 24-word phrase (this device is added by the recovery device).
    pub async fn restore_in(self: Arc<Self>, store: Arc<dyn SyncStore>, words: String) -> CoreResult<ChainStatus> {
        off_thread(move || {
            let words = Zeroizing::new(words);
            let mut device = self.device.lock().unwrap();
            for _ in 0..5 {
                let blocks = fetch(&*store, 0)?;
                let block = device.restore(&words, &blocks).map_err(crypto)?;
                if post(&*store, std::slice::from_ref(&block))? {
                    let mut all = blocks;
                    all.push(block);
                    device.accept(all, now()).map_err(crypto)?;
                    self.save(&device)?;
                    return Ok(status(&device));
                }
            }
            Err(CoreError::Server {
                message: "the chain keeps changing, try again".into(),
            })
        })
        .await
    }

    /// New device: publishes its public keys for 10 minutes and returns the text to show as a QR.
    /// Then `pull` until `member` (and compare `chain_code` with the scanning device).
    pub async fn offer_qr_in(self: Arc<Self>, store: Arc<dyn SyncStore>) -> CoreResult<String> {
        off_thread(move || {
            let device = self.device.lock().unwrap();
            let rendezvous = sync::new_rendezvous().map_err(crypto)?;
            store.put_rendezvous(&rendezvous, &device.bundle())?;
            Ok(sync::qr_text(&rendezvous, &device.fingerprint()))
        })
        .await
    }

    /// Member device: adds the device whose QR was scanned (its keys checked against the QR
    /// fingerprint). Returns the added fingerprint.
    pub async fn add_device_from_qr_in(self: Arc<Self>, store: Arc<dyn SyncStore>, qr: String) -> CoreResult<String> {
        off_thread(move || {
            let (rendezvous, fingerprint) = sync::parse_qr(&qr).map_err(crypto)?;
            let bundle = store.rendezvous(&rendezvous)?.ok_or(CoreError::NotFound)?;
            self.append(&*store, |d| Ok(vec![d.add_device(&fingerprint, &bundle)?]))?;
            Ok(sync::hex(&fingerprint))
        })
        .await
    }

    /// Fetches and verifies new blocks; updates the last verified sync time.
    pub async fn pull_in(self: Arc<Self>, store: Arc<dyn SyncStore>) -> CoreResult<ChainStatus> {
        off_thread(move || {
            let mut device = self.device.lock().unwrap();
            self.pull_locked(&*store, &mut device)?;
            Ok(status(&device))
        })
        .await
    }

    /// Pulls, then writes these field changes in one encrypted block (no-op when empty).
    pub async fn push_in(self: Arc<Self>, store: Arc<dyn SyncStore>, records: Vec<SyncRecord>) -> CoreResult<ChainStatus> {
        off_thread(move || {
            if records.is_empty() {
                let mut device = self.device.lock().unwrap();
                self.pull_locked(&*store, &mut device)?;
                return Ok(status(&device));
            }
            self.append(&*store, |d| {
                let updates: Vec<Update> = records
                    .iter()
                    .map(|r| Update {
                        object: &r.object,
                        field: &r.field,
                        value: r.value.as_deref().map(str::as_bytes),
                    })
                    .collect();
                Ok(vec![d.write(&updates)?])
            })
        })
        .await
    }

    /// Removes a device (fingerprint, 64 hex chars) and rotates the epoch key: it reads nothing new.
    pub async fn revoke_in(self: Arc<Self>, store: Arc<dyn SyncStore>, fingerprint: String) -> CoreResult<ChainStatus> {
        off_thread(move || {
            let id = sync::parse_id(&fingerprint).map_err(crypto)?;
            self.append(&*store, |d| d.revoke(&id))
        })
        .await
    }
}

#[cfg(test)]
mod reopen_tests {
    use super::*;

    #[test]
    fn a_wiped_directory_reopens_with_a_new_key_but_a_wrong_key_is_refused() {
        let dir = std::env::temp_dir().join(format!("device-sync-reopen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        SyncDevice::open_with(&dir, &[1; 32]).unwrap();
        assert!(matches!(SyncDevice::open_with(&dir, &[2; 32]), Err(CoreError::Auth)));
        std::fs::remove_dir_all(&dir).unwrap();
        SyncDevice::open_with(&dir, &[2; 32]).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }
}
