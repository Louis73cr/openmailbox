//! `/api/sync`: zero-knowledge storage for the device sync chain (docs/vault/README.md). Per user,
//! plain files in the user's data dir: `sync/blocks` (length-prefixed blocks, append-only) and
//! `sync/state` (an opaque blob). QR rendezvous entries live in memory for 10 minutes.
//! The server checks continuity and sizes, and verifies every appended block as a client would
//! without secrets (signatures by members, epochs, membership rules, pinned to the stored genesis):
//! one forged block would otherwise make every client's replay fail for good. It never reads
//! content: clients verify everything again (`mail_crypto::sync`).
//! The server's own device of a user (RPC `sync*`) reaches the same files through [`Local`], never
//! over the network: no request URL ever comes from a client.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::Json;
use mail_crypto::chain::{Block, Chain};
use mail_crypto::sync;
use mail_ffi::CoreError;
use mail_ffi::device_sync::SyncStore;

use crate::{Shared, fail, valid_name};

const MAX_BLOCK: usize = 1024 * 1024;
const MAX_CHAIN: usize = 64 * 1024 * 1024;
pub const MAX_STATE: usize = 16 * 1024 * 1024;
const MAX_BUNDLE: usize = 8 * 1024;
const RENDEZVOUS_TTL: Duration = Duration::from_secs(600);
const MAX_RENDEZVOUS_PER_USER: usize = 16;

/// Held for every append; maps each sync dir to its verified chain (public state only), so an
/// append verifies just the new blocks.
// ponytail: one lock for every user's appends (and the first replay after a restart runs under
// it), per-user locks if many users sync at once.
static APPEND: LazyLock<Mutex<HashMap<PathBuf, Chain>>> = LazyLock::new(Default::default);
static RENDEZVOUS: LazyLock<Mutex<HashMap<(String, String), (Instant, Vec<u8>)>>> = LazyLock::new(Default::default);

/// Same callers as the RPC; no mail vault needed: nothing here is readable by the server.
async fn sync_dir(app: &Shared, headers: &HeaderMap) -> Result<(String, PathBuf), Response> {
    app.check_access_token(headers)?;
    let (name, _) = app.caller(headers).await?;
    if !valid_name(&name) {
        return Err(fail(StatusCode::BAD_REQUEST, "bad user name"));
    }
    app.check_signup(&name)?;
    let dir = app.root.join(&name).join("sync");
    Ok((name, dir))
}

fn octets(bytes: Vec<u8>) -> Response {
    ([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response()
}

/// A refusal: status and message, for both the HTTP routes and [`Local`].
type Refused = (StatusCode, String);

fn refused(status: StatusCode, message: impl ToString) -> Refused {
    (status, message.to_string())
}

fn respond<T: serde::Serialize>(result: Result<T, Refused>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err((status, message)) => fail(status, message),
    }
}

fn read_or_empty(path: &Path) -> Result<Vec<u8>, Refused> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(refused(StatusCode::INTERNAL_SERVER_ERROR, e)),
    }
}

/// Blocks `since`.. as length-prefixed frames.
fn read_blocks(dir: &Path, since: u64) -> Result<Vec<u8>, Refused> {
    let stored = read_or_empty(&dir.join("blocks"))?;
    let frames = sync::frames(&stored).map_err(|_| refused(StatusCode::INTERNAL_SERVER_ERROR, "corrupt chain file"))?;
    let mut out = Vec::new();
    for frame in frames.into_iter().skip(usize::try_from(since).unwrap_or(usize::MAX)) {
        sync::put_frame(&mut out, frame);
    }
    Ok(out)
}

/// Appends frames; CONFLICT unless the first one continues the stored chain, BAD_REQUEST if a
/// block fails verification. Returns the length.
fn append_blocks(dir: &Path, body: &[u8]) -> Result<u64, Refused> {
    let new = sync::frames(body).map_err(|_| refused(StatusCode::BAD_REQUEST, "malformed frames"))?;
    if new.is_empty() || new.iter().any(|f| f.len() > MAX_BLOCK) {
        return Err(refused(StatusCode::PAYLOAD_TOO_LARGE, "block too large"));
    }
    let mut verified = APPEND.lock().unwrap();
    let path = dir.join("blocks");
    let mut stored = read_or_empty(&path)?;
    if stored.len() + body.len() > MAX_CHAIN {
        return Err(refused(StatusCode::PAYLOAD_TOO_LARGE, "chain too large"));
    }
    let corrupt = || refused(StatusCode::INTERNAL_SERVER_ERROR, "corrupt chain file");
    let old = sync::frames(&stored).map_err(|_| corrupt())?;
    let (mut seq, mut head) = match old.last().map(|f| Block::from_bytes(f)) {
        None => (0, [0; 32]),
        Some(Ok(last)) => (old.len() as u64, last.hash()),
        Some(Err(_)) => return Err(corrupt()),
    };
    let new = new
        .iter()
        .map(|f| Block::from_bytes(f))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| refused(StatusCode::BAD_REQUEST, "malformed block"))?;
    let (stored_len, stored_head) = (seq, head);
    for block in &new {
        if block.seq != seq || block.prev_hash != head {
            return Err(refused(StatusCode::CONFLICT, "chain moved: pull and retry"));
        }
        seq += 1;
        head = block.hash();
    }
    // Taken out: dropped on error (it may be half-applied), put back once the file is written.
    let mut chain = match verified.remove(dir) {
        Some(c) if (c.len(), c.head()) == (stored_len, stored_head) => c,
        _ => {
            let old = old.iter().map(|f| Block::from_bytes(f)).collect::<Result<Vec<_>, _>>().map_err(|_| corrupt())?;
            // The first genesis stored is the anchor; with none yet, the one being posted.
            let anchor = old.first().unwrap_or(&new[0]).author;
            Chain::replay(&anchor, &old, None, None)
                .map_err(|e| refused(StatusCode::INTERNAL_SERVER_ERROR, format!("stored chain fails verification: {e}")))?
        }
    };
    for block in &new {
        chain
            .verify_next(block)
            .map_err(|e| refused(StatusCode::BAD_REQUEST, format!("block {} refused: {e}", block.seq)))?;
    }
    stored.extend_from_slice(body);
    std::fs::create_dir_all(dir)
        .and_then(|()| crate::secrets::write_private(&path, &stored))
        .map_err(|e| refused(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    verified.insert(dir.to_owned(), chain);
    Ok(seq)
}

fn store_rendezvous(user: &str, id: &str, bundle: &[u8]) -> Result<(), Refused> {
    if !sync::valid_rendezvous(id) || bundle.is_empty() || bundle.len() > MAX_BUNDLE {
        return Err(refused(StatusCode::BAD_REQUEST, "bad rendezvous"));
    }
    let mut entries = RENDEZVOUS.lock().unwrap();
    entries.retain(|_, (at, _)| at.elapsed() < RENDEZVOUS_TTL);
    if entries.keys().filter(|(u, _)| u == user).count() >= MAX_RENDEZVOUS_PER_USER {
        return Err(refused(StatusCode::TOO_MANY_REQUESTS, "too many pending devices"));
    }
    entries.insert((user.to_owned(), id.to_owned()), (Instant::now(), bundle.to_vec()));
    Ok(())
}

fn load_rendezvous(user: &str, id: &str) -> Option<Vec<u8>> {
    let entries = RENDEZVOUS.lock().unwrap();
    let (at, bundle) = entries.get(&(user.to_owned(), id.to_owned()))?;
    (at.elapsed() < RENDEZVOUS_TTL).then(|| bundle.clone())
}

/// One user's store, in-process: what their server-side device syncs through.
pub(crate) struct Local {
    pub user: String,
    /// `<data>/<user>/sync`, as for the routes.
    pub dir: PathBuf,
}

fn core_error((status, message): Refused) -> CoreError {
    CoreError::Server { message: format!("{status}: {message}") }
}

impl SyncStore for Local {
    fn blocks(&self, since: u64) -> Result<Vec<u8>, CoreError> {
        read_blocks(&self.dir, since).map_err(core_error)
    }

    fn append(&self, frames: &[u8]) -> Result<bool, CoreError> {
        match append_blocks(&self.dir, frames) {
            Ok(_) => Ok(true),
            Err((StatusCode::CONFLICT, _)) => Ok(false),
            Err(refusal) => Err(core_error(refusal)),
        }
    }

    fn put_rendezvous(&self, id: &str, bundle: &[u8]) -> Result<(), CoreError> {
        store_rendezvous(&self.user, id, bundle).map_err(core_error)
    }

    fn rendezvous(&self, id: &str) -> Result<Option<Vec<u8>>, CoreError> {
        Ok(load_rendezvous(&self.user, id))
    }
}

/// `GET /api/sync/blocks?since=N`: blocks N.. as length-prefixed frames.
pub async fn get_blocks(State(app): State<Shared>, headers: HeaderMap, Query(q): Query<HashMap<String, u64>>) -> Response {
    match sync_dir(&app, &headers).await {
        Ok((_, dir)) => match read_blocks(&dir, q.get("since").copied().unwrap_or(0)) {
            Ok(frames) => octets(frames),
            Err((status, message)) => fail(status, message),
        },
        Err(response) => response,
    }
}

/// `POST /api/sync/blocks`: appends frames. 409 unless the first one continues the stored chain.
pub async fn post_blocks(State(app): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    match sync_dir(&app, &headers).await {
        Ok((_, dir)) => respond(append_blocks(&dir, &body)),
        Err(response) => response,
    }
}

/// `GET /api/sync/state`: the opaque state blob, 404 if none.
pub async fn get_state(State(app): State<Shared>, headers: HeaderMap) -> Response {
    match sync_dir(&app, &headers).await {
        Ok((_, dir)) => match std::fs::read(dir.join("state")) {
            Ok(bytes) => octets(bytes),
            Err(_) => fail(StatusCode::NOT_FOUND, "no state"),
        },
        Err(response) => response,
    }
}

/// `PUT /api/sync/state`: replaces the opaque state blob.
pub async fn put_state(State(app): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    let (_, dir) = match sync_dir(&app, &headers).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    if body.len() > MAX_STATE {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, "state too large");
    }
    match std::fs::create_dir_all(&dir).and_then(|()| crate::secrets::write_private(&dir.join("state"), &body)) {
        Ok(()) => Json(()).into_response(),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `PUT /api/sync/rendezvous/{id}`: a new device's public keys, kept 10 minutes.
pub async fn put_rendezvous(
    State(app): State<Shared>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    body: Bytes,
) -> Response {
    match sync_dir(&app, &headers).await {
        Ok((user, _)) => respond(store_rendezvous(&user, &id, &body)),
        Err(response) => response,
    }
}

/// `GET /api/sync/rendezvous/{id}`: what the new device posted, 404 once expired.
pub async fn get_rendezvous(State(app): State<Shared>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    match sync_dir(&app, &headers).await {
        Ok((user, _)) => match load_rendezvous(&user, &id) {
            Some(bundle) => octets(bundle),
            None => fail(StatusCode::NOT_FOUND, "no such rendezvous"),
        },
        Err(response) => response,
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderMap;
    use mail_ffi::CoreError;
    use mail_ffi::device_sync::{SyncDevice, SyncRecord, SyncServer};

    /// A real server on a loopback port, single user.
    async fn server() -> (SyncServer, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("mail-web-sync-{}", uuid::Uuid::new_v4().simple()));
        let router = crate::router(crate::Options {
            data_dir: root.clone(),
            single_user: Some("louis".into()),
            ..crate::Options::default()
        })
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(crate::serve(listener, router));
        (SyncServer { url, token: None }, root)
    }

    fn record(object: &str, field: &str, value: &str) -> SyncRecord {
        SyncRecord { object: object.into(), field: field.into(), value: Some(value.into()) }
    }

    #[tokio::test]
    async fn two_devices_sync_through_the_server() {
        let (server, root) = server().await;
        let a = SyncDevice::open_with(&root.join("dev-a"), &[1; 32]).unwrap();
        let b = SyncDevice::open_with(&root.join("dev-b"), &[2; 32]).unwrap();
        assert!(matches!(SyncDevice::open_with(&root.join("dev-a"), &[9; 32]), Err(CoreError::Auth)));

        let words = a.clone().create_chain(server.clone()).await.unwrap();
        assert_eq!(words.split(' ').count(), 24);
        assert!(a.clone().create_chain(server.clone()).await.is_err(), "one chain per user");
        a.clone().push(server.clone(), vec![record("account/x@y.fr", "password", "pw1")]).await.unwrap();

        // QR: B publishes its keys, A scans and adds it, B pulls and reads.
        let qr = b.clone().offer_qr(server.clone()).await.unwrap();
        let added = a.clone().add_device_from_qr(server.clone(), qr).await.unwrap();
        assert_eq!(added, b.status().fingerprint);
        let status = b.clone().pull(server.clone()).await.unwrap();
        assert!(status.member && status.last_verified > 0);
        assert_eq!(status.chain_code, a.status().chain_code);
        assert_eq!(b.records(), vec![record("account/x@y.fr", "password", "pw1")]);
        assert_eq!(a.devices().len(), 3);

        // Both write without pulling first: the second append conflicts, pulls and retries.
        b.clone().push(server.clone(), vec![record("settings", "theme", "dark")]).await.unwrap();
        a.clone().push(server.clone(), vec![record("account/x@y.fr", "password", "pw2")]).await.unwrap();
        b.clone().pull(server.clone()).await.unwrap();
        assert_eq!(b.records().len(), 2);

        // Revoke B: it stays readable up to its removal, then sees nothing new.
        a.clone().revoke(server.clone(), added).await.unwrap();
        a.clone().push(server.clone(), vec![record("account/x@y.fr", "password", "pw3")]).await.unwrap();
        assert!(!b.clone().pull(server.clone()).await.unwrap().member);
        assert!(b.records().contains(&record("account/x@y.fr", "password", "pw2")));
        assert!(b.clone().push(server.clone(), vec![record("a", "b", "c")]).await.is_err());

        // Restore from the 24 words on a fresh device C.
        let c = SyncDevice::open_with(&root.join("dev-c"), &[3; 32]).unwrap();
        assert!(c.clone().restore(server.clone(), words).await.unwrap().member);
        assert!(c.records().contains(&record("account/x@y.fr", "password", "pw3")));

        // State persists across a reopen (new process: same files, same key).
        let (state, blocks) = (std::fs::read(root.join("dev-c/sync-state.enc")).unwrap(), std::fs::read(root.join("dev-c/sync-blocks")).unwrap());
        let reloaded = mail_crypto::sync::Device::load(&mail_crypto::derive_key(&[3; 32], "ffi/sync-device"), &state, &blocks).unwrap();
        assert!(reloaded.is_member());
        let _ = std::fs::remove_dir_all(root);
    }

    async fn rpc(user: &crate::UserCore, method: &str, args: serde_json::Value) -> (u16, serde_json::Value) {
        let args = serde_json::from_value(args).unwrap();
        let (Ok(response) | Err(response)) = crate::dispatch(user, method, args).await;
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null))
    }

    /// The server's own device of a user (RPC) syncs in-process: a URL sent by a client is never
    /// fetched, and devices syncing over HTTP share its chain.
    #[tokio::test(flavor = "multi_thread")]
    async fn rpc_device_never_makes_outgoing_requests() {
        use serde_json::json;
        let (server, root) = server().await;
        let canary = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        canary.set_nonblocking(true).unwrap();
        let bait = json!({ "url": format!("http://{}", canary.local_addr().unwrap()), "token": "t" });
        let app = crate::app(crate::Options { data_dir: root.clone(), single_user: Some("louis".into()), ..crate::Options::default() });
        let user = app.user(&HeaderMap::new()).await.unwrap();

        let (status, words) = rpc(&user, "syncCreate", json!([bait])).await;
        assert_eq!(status, 200, "{words}");
        assert_eq!(words.as_str().unwrap().split(' ').count(), 24);
        // Old signature (server first): refused, not followed.
        assert_eq!(rpc(&user, "syncPush", json!([bait, []])).await.0, 400);
        let records = json!([{ "object": "settings", "field": "theme", "value": "dark" }]);
        assert_eq!(rpc(&user, "syncPush", json!([records])).await.0, 200);

        // A phone over HTTP joins by QR: the server's device reads the rendezvous in-process.
        let phone = SyncDevice::open_with(&root.join("phone"), &[4; 32]).unwrap();
        let qr = phone.clone().offer_qr(server.clone()).await.unwrap();
        let (status, added) = rpc(&user, "syncAddDevice", json!([qr])).await;
        assert_eq!(status, 200, "{added}");
        assert!(phone.clone().pull(server.clone()).await.unwrap().member);
        assert_eq!(phone.records(), vec![record("settings", "theme", "dark")]);

        // Revocation from the server's device: the phone reads nothing new, a restore reads all.
        assert_eq!(rpc(&user, "syncRevoke", json!([added])).await.0, 200);
        assert_eq!(rpc(&user, "syncPush", json!([[{ "object": "settings", "field": "theme", "value": "light" }]])).await.0, 200);
        assert!(!phone.clone().pull(server.clone()).await.unwrap().member);
        assert_eq!(phone.records(), vec![record("settings", "theme", "dark")]);
        let fresh = SyncDevice::open_with(&root.join("fresh"), &[5; 32]).unwrap();
        assert!(fresh.clone().restore(server.clone(), words.as_str().unwrap().into()).await.unwrap().member);
        assert_eq!(fresh.records(), vec![record("settings", "theme", "light")]);
        let (status, pulled) = rpc(&user, "syncPull", json!([bait])).await;
        assert_eq!((status, pulled["length"].as_u64()), (200, Some(7)));
        assert_eq!(rpc(&user, "syncRecords", json!([])).await.1, json!([{ "object": "settings", "field": "theme", "value": "light" }]));

        assert_eq!(canary.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock, "outgoing request made");
        let _ = std::fs::remove_dir_all(root);
    }

    // Multi-thread: the test itself makes blocking HTTP calls to the in-process server.
    #[tokio::test(flavor = "multi_thread")]
    async fn server_checks_continuity_client_rejects_tampering() {
        let (server, root) = server().await;
        let a = SyncDevice::open_with(&root.join("dev-a"), &[1; 32]).unwrap();
        a.clone().create_chain(server.clone()).await.unwrap();
        a.clone().push(server.clone(), vec![record("o", "f", "1")]).await.unwrap();
        let http = ureq::Agent::config_builder().http_status_as_error(false).build().new_agent();
        let url = |p: &str| format!("{}/api/sync/{p}", server.url);
        let get = |p: &str| http.get(url(p)).call().unwrap().body_mut().read_to_vec().unwrap();
        let post = |body: &[u8]| http.post(url("blocks")).send(body).unwrap().status().as_u16();

        let stored = mail_crypto::sync::decode_blocks(&get("blocks?since=0")).unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(mail_crypto::sync::decode_blocks(&get("blocks?since=1")).unwrap(), stored[1..]);
        // Replayed or reordered blocks: wrong seq / previous hash.
        assert_eq!(post(&mail_crypto::sync::encode_blocks(&stored[1..])), 409);
        assert_eq!(post(&mail_crypto::sync::encode_blocks(&stored[..1])), 409);
        assert_eq!(post(b"\x00\x00\x00\x05abc"), 400);

        // A block that continues the chain but is not validly signed by a member is refused, so
        // it cannot brick every client's replay; the chain stays usable.
        let mut forged = stored[1].clone();
        forged.seq = 2;
        forged.prev_hash = stored[1].hash();
        assert_eq!(post(&mail_crypto::sync::encode_blocks(&[forged])), 400);
        // Signed by a device that is not a member: refused too.
        let outsider = mail_crypto::DeviceKeys::generate().unwrap();
        let mut intruder = stored[1].clone();
        (intruder.seq, intruder.prev_hash, intruder.signature) = (2, stored[1].hash(), Vec::new());
        intruder.author = mail_crypto::chain::DeviceBundle::of(&outsider).fingerprint();
        intruder.signature = outsider.sig.sign(b"chain/block", &intruder.to_bytes()).unwrap();
        assert_eq!(post(&mail_crypto::sync::encode_blocks(&[intruder])), 400);
        // The genuine client still syncs.
        a.clone().pull(server.clone()).await.unwrap();
        a.clone().push(server.clone(), vec![record("o", "f", "2")]).await.unwrap();
        assert_eq!(a.status().length, 3);

        // Opaque state blob and rendezvous.
        assert_eq!(http.get(url("state")).call().unwrap().status().as_u16(), 404);
        assert_eq!(http.put(url("state")).send(&b"blob"[..]).unwrap().status().as_u16(), 200);
        assert_eq!(get("state"), b"blob");
        assert_eq!(http.get(url("rendezvous/00112233445566778899aabbccddeeff")).call().unwrap().status().as_u16(), 404);
        assert_eq!(http.put(url("rendezvous/..%2Fx")).send(&b"k"[..]).unwrap().status().as_u16(), 400);
        let _ = std::fs::remove_dir_all(root);
    }
}
