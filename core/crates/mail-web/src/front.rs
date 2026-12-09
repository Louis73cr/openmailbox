//! What sits in front of the API: the static front with its base path injected, the trusted
//! proxies, `frame-ancestors`, and the reverse proxy of the front-only mode (`REMOTE_API`).

use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use tower_http::services::ServeDir;

/// An IP network: `172.30.32.2`, `10.0.0.0/8`, `fd00::/8`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cidr(IpAddr, u8);

impl std::str::FromStr for Cidr {
    type Err = String;

    fn from_str(text: &str) -> Result<Cidr, String> {
        let (ip, bits) = text.split_once('/').map_or((text, None), |(ip, bits)| (ip, Some(bits)));
        let ip: IpAddr = ip.parse().map_err(|_| format!("bad IP: {text}"))?;
        let max = if ip.is_ipv4() { 32 } else { 128 };
        let bits = match bits {
            Some(bits) => bits.parse::<u8>().ok().filter(|bits| *bits <= max).ok_or(format!("bad prefix: {text}"))?,
            None => max,
        };
        Ok(Cidr(ip, bits))
    }
}

impl Cidr {
    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
            v4 => v4,
        };
        let (difference, width) = match (self.0, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => (u128::from(u32::from(net) ^ u32::from(ip)), 32),
            (IpAddr::V6(net), IpAddr::V6(ip)) => (u128::from(net) ^ u128::from(ip), 128),
            _ => return false,
        };
        self.1 == 0 || difference >> (width - u32::from(self.1)) == 0
    }
}

/// `TRUSTED_PROXIES`: IPs or networks separated by commas or spaces.
pub fn parse_proxies(text: &str) -> Result<Vec<Cidr>, String> {
    text.split([',', ' ']).filter(|part| !part.is_empty()).map(str::parse).collect()
}

/// `""` or `/a/b`: path characters only, so it is safe inside HTML attributes and JS strings.
pub fn valid_base(base: &str) -> bool {
    base.is_empty()
        || (base.len() <= 256
            && base.starts_with('/')
            && base[1..].split('/').all(|segment| {
                !segment.is_empty()
                    && segment != "."
                    && segment != ".."
                    && segment.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
            }))
}

/// `FRAME_ANCESTORS` sources: hosts or origins (`https://cloud.example.org`, `*.example.org`).
fn valid_source(source: &str) -> bool {
    !source.is_empty() && source.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._:/*[]".contains(&b))
}

/// Home Assistant ingress, and the standard header of path-stripping proxies (Traefik).
const PREFIX_HEADERS: [&str; 2] = ["x-ingress-path", "x-forwarded-prefix"];

pub(crate) struct Front {
    web_dir: Option<PathBuf>,
    /// Bundles with their placeholder replaced, by (path, base).
    bundles: std::sync::Mutex<std::collections::HashMap<(String, String), Bytes>>,
    base_path: String,
    trusted: Vec<Cidr>,
    /// Only believed from trusted proxies: removed from any other request.
    guarded: Vec<HeaderName>,
    csp: HeaderValue,
    /// What the sign-in page offers, asked at each request (users and passkeys change); `None` in
    /// front-only mode, where the page asks the remote server itself.
    pub(crate) login: Option<Box<dyn Fn() -> LoginView + Send + Sync>>,
}

/// The sign-in methods `/login` shows (`LOGIN_*` settings applied).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct LoginView {
    pub password: bool,
    pub passkey: bool,
    /// The browser OIDC sign-in and its button label (`OIDC_NAME`).
    pub oidc: Option<String>,
    /// `OIDC_AUTO_REDIRECT`: straight to the provider when it is the only method.
    pub auto_redirect: bool,
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// login.html with only the methods of `view`: the OIDC button first and filled, the local
/// methods behind « Autre méthode » when OIDC is there too, nothing of what is off.
pub(crate) fn render_login(html: &str, view: Option<&LoginView>, error: Option<&str>) -> String {
    let hidden = |hide: bool| if hide { " hidden" } else { "" };
    let (rendered, sso_hidden, label, local, summary_hidden, password_hidden, passkey_hidden) = match view {
        None => ("", " hidden", "Se connecter avec le compte de l’organisation".to_owned(), " open", " hidden", "", ""),
        Some(view) => {
            let local = view.password || view.passkey;
            (
                " data-rendered=\"1\"",
                hidden(view.oidc.is_none()),
                format!("Se connecter avec {}", escape(view.oidc.as_deref().unwrap_or_default())),
                match (local, view.oidc.is_some()) {
                    (false, _) => " hidden",
                    (true, true) => "",
                    (true, false) => " open",
                },
                hidden(view.oidc.is_none()),
                hidden(!view.password),
                hidden(!view.passkey),
            )
        }
    };
    let error = match error {
        Some("oidc") => "La connexion par le fournisseur d’identité a échoué. Réessayez.",
        Some(_) => "La connexion a échoué.",
        None if view.is_some_and(|view| !view.password && !view.passkey && view.oidc.is_none()) => {
            "Aucune méthode de connexion n’est activée sur ce serveur."
        }
        None => "",
    };
    html.replace("{{RENDERED}}", rendered)
        .replace("{{SSO_HIDDEN}}", sso_hidden)
        .replace("{{SSO_LABEL}}", &label)
        .replace("{{ERROR}}", error)
        .replace("{{LOCAL}}", local)
        .replace("{{SUMMARY_HIDDEN}}", summary_hidden)
        .replace("{{PASSWORD_HIDDEN}}", password_hidden)
        .replace("{{PASSKEY_HIDDEN}}", passkey_hidden)
}

impl Front {
    pub(crate) fn new(
        web_dir: Option<PathBuf>,
        base_path: &str,
        trusted: Vec<Cidr>,
        user_header: &str,
        frame_ancestors: &str,
    ) -> Result<Front, String> {
        let base_path = base_path.trim_end_matches('/');
        if !valid_base(base_path) {
            return Err(format!("BASE_PATH: path characters only, like /mail (got {base_path:?})"));
        }
        let mut policy = String::from("frame-ancestors 'self'");
        for source in frame_ancestors.split([',', ' ']).filter(|s| !s.is_empty()) {
            if !valid_source(source) {
                return Err(format!("FRAME_ANCESTORS: bad source {source:?}"));
            }
            policy.push(' ');
            policy.push_str(source);
        }
        let mut guarded: Vec<HeaderName> = PREFIX_HEADERS.iter().map(|name| HeaderName::from_static(name)).collect();
        if !user_header.is_empty() {
            guarded.push(HeaderName::try_from(user_header.to_lowercase()).map_err(|_| "USER_HEADER: bad header name")?);
        }
        Ok(Front {
            web_dir,
            bundles: Default::default(),
            base_path: base_path.to_owned(),
            trusted,
            guarded,
            csp: HeaderValue::try_from(policy).map_err(|e| e.to_string())?,
            login: None,
        })
    }

    /// `BASE_PATH`, else the prefix a trusted proxy announced (headers of others are gone by now).
    fn base(&self, headers: &HeaderMap) -> String {
        if !self.base_path.is_empty() {
            return self.base_path.clone();
        }
        PREFIX_HEADERS
            .iter()
            .filter_map(|name| headers.get(*name)?.to_str().ok())
            .map(|value| value.trim_end_matches('/'))
            .find(|value| valid_base(value))
            .unwrap_or("")
            .to_owned()
    }
}

/// The client's address: the TCP peer, or behind a trusted proxy the right-most address of
/// `X-Forwarded-For` that is not itself a trusted proxy. For rate limits and logs.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClientIp(pub IpAddr);

fn client_ip(peer: Option<IpAddr>, headers: &HeaderMap, trusted: &[Cidr]) -> IpAddr {
    let is_trusted = |ip: IpAddr| trusted.iter().any(|net| net.contains(ip));
    let Some(peer) = peer else { return IpAddr::from([0, 0, 0, 0]) };
    if !is_trusted(peer) {
        return peer;
    }
    let forwarded: Vec<IpAddr> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|ip| ip.trim().parse().ok())
        .collect();
    forwarded.iter().rev().copied().find(|ip| !is_trusted(*ip)).or(forwarded.first().copied()).unwrap_or(peer)
}

/// The app's pages: scripts from this origin only (and the one inline script carrying `nonce`).
// connect-src: BIMI lookups (DNS over HTTPS, avatarCache.web.ts); blob: for files picked or pasted in the page (uploaded at send).
// ponytail: 'unsafe-eval' because the web reader builds its color function with `new Function`
// (HtmlBody.web.tsx); drop it once that is plain code. img-src/style-src are wide because mail
// bodies render in a srcdoc iframe, which inherits this policy (the iframe adds its own, stricter).
fn page_policy(nonce: &str, frame_ancestors: &str) -> String {
    format!(
        "default-src 'self'; script-src 'self' 'nonce-{nonce}' 'unsafe-eval'; style-src 'self' 'unsafe-inline'; \
         img-src 'self' data: blob: https: http:; font-src 'self' data:; connect-src 'self' blob: https://cloudflare-dns.com; frame-src 'self'; \
         object-src 'none'; base-uri 'none'; form-action 'self'; {frame_ancestors}"
    )
}

/// Every request: strips the guarded headers unless the TCP peer is a trusted proxy (no
/// `ConnectInfo` = untrusted) and records the [`ClientIp`]; every response gets `nosniff`, and
/// `frame-ancestors` (HTML: the page policy) unless it has a CSP.
async fn edge(State(front): State<Arc<Front>>, mut request: Request, next: Next) -> Response {
    let peer = request.extensions().get::<ConnectInfo<SocketAddr>>().map(|info| info.0.ip());
    let ip = client_ip(peer, request.headers(), &front.trusted);
    request.extensions_mut().insert(ClientIp(ip));
    if !peer.is_some_and(|ip| front.trusted.iter().any(|net| net.contains(ip))) {
        for name in &front.guarded {
            request.headers_mut().remove(name);
        }
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    let html = headers.get(header::CONTENT_TYPE).is_some_and(|kind| kind.as_bytes().starts_with(b"text/html"));
    if html && !headers.contains_key(header::CONTENT_SECURITY_POLICY) {
        // HTML that did not come through `page` (no inline script allowed).
        let policy = page_policy(&mail_crypto::random_token(), front.csp.to_str().unwrap_or_default());
        headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::try_from(policy).unwrap());
    }
    headers.entry(header::CONTENT_SECURITY_POLICY).or_insert_with(|| front.csp.clone());
    response
}

/// `experiments.baseUrl` of the web export (`OMW_WEB_BASE=/__omw_base__`): replaced by the base
/// path in the page and the bundles, so one build serves any prefix (Home Assistant ingress).
const PLACEHOLDER: &str = "/__omw_base__";

/// `window.__OMW_BASE__` for the app, and the page's URLs moved under the base: the placeholder,
/// or for builds without it the root-absolute `src="/…"`/`href="/…"`. Every bare `<script>` of
/// the page (ours, and login.html's) gets `nonce`.
pub(crate) fn inject(html: &str, base: &str, nonce: &str) -> String {
    inject_base(html, base).replace("<script>", &format!("<script nonce=\"{nonce}\">"))
}

fn inject_base(html: &str, base: &str) -> String {
    assert!(valid_base(base));
    let html = if html.contains(PLACEHOLDER) {
        html.replace(PLACEHOLDER, base)
    } else if base.is_empty() {
        html.to_owned()
    } else {
        html.replace("=\"/", &format!("=\"{base}/"))
    };
    html.replacen("<head>", &format!("<head><script>window.__OMW_BASE__=\"{base}\"</script>"), 1)
}

/// A page with its base injected, under the page policy with a fresh nonce.
fn page(front: &Front, html: &str, headers: &HeaderMap) -> Response {
    let nonce = mail_crypto::random_token();
    let policy = page_policy(&nonce, front.csp.to_str().unwrap_or_default());
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8".to_owned()),
            (header::CACHE_CONTROL, "no-cache".to_owned()),
            (header::CONTENT_SECURITY_POLICY, policy),
        ],
        inject(html, &front.base(headers), &nonce),
    )
        .into_response()
}

async fn index(State(front): State<Arc<Front>>, headers: HeaderMap) -> Response {
    let Some(dir) = &front.web_dir else { return StatusCode::NOT_FOUND.into_response() };
    match tokio::fs::read_to_string(dir.join("index.html")).await {
        Ok(html) => page(&front, &html, &headers),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// `/_expo/static/**.js|css` with the placeholder replaced (cached: a bundle is megabytes).
async fn bundle(State(front): State<Arc<Front>>, axum::extract::Path(path): axum::extract::Path<String>, headers: HeaderMap) -> Response {
    let kind = match path.rsplit('.').next() {
        Some("js") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let safe = path.split('/').all(|s| !s.is_empty() && s != "." && s != ".." && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b)));
    let Some(dir) = front.web_dir.as_ref().filter(|_| safe) else { return StatusCode::NOT_FOUND.into_response() };
    let key = (path, front.base(&headers));
    let cached = front.bundles.lock().unwrap().get(&key).cloned();
    let bytes = match cached {
        Some(bytes) => bytes,
        None => {
            let Ok(text) = tokio::fs::read_to_string(dir.join("_expo/static").join(&key.0)).await else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let bytes = Bytes::from(text.replace(PLACEHOLDER, &key.1));
            let mut bundles = front.bundles.lock().unwrap();
            // ponytail: dropped wholesale past 64 entries (bases only come from config or trusted proxies).
            if bundles.len() >= 64 {
                bundles.clear();
            }
            bundles.insert(key, bytes.clone());
            bytes
        }
    };
    ([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "no-cache")], bytes).into_response()
}

/// Minimal sign-in page for the web build, shown when the API answers 401.
async fn login_page(
    State(front): State<Arc<Front>>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let view = front.login.as_ref().map(|view| view());
    let error = query.get("error").map(String::as_str);
    // Never after a failed attempt: the provider would send the browser straight back (a loop).
    if let Some(view) = &view
        && view.auto_redirect
        && view.oidc.is_some()
        && !view.password
        && !view.passkey
        && error.is_none()
    {
        let location = match query.get("next").filter(|next| crate::mcp::is_next(next)) {
            Some(next) => format!("api/oidc/login?next={}", url::form_urlencoded::byte_serialize(next.as_bytes()).collect::<String>()),
            None => "api/oidc/login".to_owned(),
        };
        return (StatusCode::SEE_OTHER, [(header::LOCATION, location), (header::CACHE_CONTROL, "no-store".to_owned())]).into_response();
    }
    page(&front, &render_login(include_str!("login.html"), view.as_ref(), error), &headers)
}

/// The API plus the pages (none without a web directory: back-only mode), behind `edge`.
pub(crate) fn wrap(api: Router, front: Front) -> Router {
    let front = Arc::new(front);
    let index = get(index).with_state(front.clone());
    let mut pages = Router::new()
        .route("/", index.clone())
        .route("/index.html", index.clone())
        .route("/login", get(login_page).with_state(front.clone()))
        .route("/_expo/static/{*path}", get(bundle).with_state(front.clone()));
    if let Some(dir) = &front.web_dir {
        pages = pages.fallback_service(ServeDir::new(dir).append_index_html_on_directories(false).fallback(index));
    }
    api.merge(pages).layer(axum::middleware::from_fn_with_state(front, edge))
}

/// Front-only mode: `/api/*` and discovery go to the remote server, same origin for the browser.
pub(crate) struct Remote {
    base: String,
    agent: ureq::Agent,
}

impl Remote {
    pub(crate) fn new(url: &str) -> Result<Remote, String> {
        if !crate::auth::secure_url(url) {
            return Err("REMOTE_API must be https (http only to localhost)".into());
        }
        // One agent for every user: it must hold no cookie jar (ureq's `cookies` feature, which
        // feature unification could turn on from any crate), or one user's session would ride on
        // another's requests. Cookies only pass through as headers;
        // `tests::proxy_keeps_no_cookies` fails if that changes.
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(std::time::Duration::from_secs(10)))
            .build()
            .into();
        Ok(Remote { base: url.trim_end_matches('/').to_owned(), agent })
    }
}

const REQUEST_HEADERS: [HeaderName; 5] =
    [header::COOKIE, header::AUTHORIZATION, header::CONTENT_TYPE, header::ACCEPT, HeaderName::from_static("last-event-id")];
const RESPONSE_HEADERS: [HeaderName; 9] = [
    header::CONTENT_TYPE,
    header::SET_COOKIE,
    header::CONTENT_DISPOSITION,
    header::CACHE_CONTROL,
    header::LOCATION,
    header::X_CONTENT_TYPE_OPTIONS,
    header::CONTENT_SECURITY_POLICY,
    header::ACCESS_CONTROL_ALLOW_ORIGIN,
    header::RETRY_AFTER,
];

/// Streams the answer (SSE included) chunk by chunk from a blocking thread.
// ponytail: one blocking thread per open request (an SSE tab holds one), fine for a household;
// an async client (hyper + rustls) if hundreds of tabs share one front.
/// Paths relayed as they are: no dot segments, empty segments or encoded separators, which the
/// remote server or a proxy between could resolve differently.
fn plain_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    path.starts_with('/')
        && !path.contains("//")
        && !path.contains('\\')
        && !["%2e", "%2f", "%5c", "%00"].iter().any(|encoded| lower.contains(encoded))
        && path.split('/').all(|segment| segment != "." && segment != "..")
}

async fn proxy(State(remote): State<Arc<Remote>>, request: Request) -> Response {
    if !plain_path(request.uri().path()) {
        return (StatusCode::BAD_REQUEST, "bad path").into_response();
    }
    let (parts, body) = request.into_parts();
    let Ok(body) = axum::body::to_bytes(body, 50 * 1024 * 1024).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let uri = format!("{}{}", remote.base, parts.uri.path_and_query().map_or("/", |p| p.as_str()));
    let mut outgoing = axum::http::Request::builder().method(parts.method).uri(uri);
    for name in REQUEST_HEADERS {
        for value in parts.headers.get_all(&name) {
            outgoing = outgoing.header(&name, value);
        }
    }
    let (chunks, receiver) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
    let (head_sender, head) = tokio::sync::oneshot::channel();
    let agent = remote.agent.clone();
    tokio::task::spawn_blocking(move || {
        let answer = if body.is_empty() {
            outgoing.body(()).map(|request| agent.run(request))
        } else {
            outgoing.body(&body[..]).map(|request| agent.run(request))
        };
        let Ok(Ok(answer)) = answer else {
            let _ = head_sender.send(None);
            return;
        };
        let (parts, body) = answer.into_parts();
        if head_sender.send(Some(parts)).is_err() {
            return;
        }
        let mut reader = body.into_reader();
        let mut buffer = vec![0; 16 * 1024];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if chunks.blocking_send(Ok(Bytes::copy_from_slice(&buffer[..n]))).is_err() {
                        break; // the browser left
                    }
                }
                Err(error) => {
                    let _ = chunks.blocking_send(Err(error));
                    break;
                }
            }
        }
    });
    let Ok(Some(head)) = head.await else {
        return (StatusCode::BAD_GATEWAY, "remote server unreachable").into_response();
    };
    let mut response = Response::new(Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(receiver)));
    *response.status_mut() = head.status;
    for name in RESPONSE_HEADERS {
        for value in head.headers.get_all(&name) {
            response.headers_mut().append(name.clone(), value.clone());
        }
    }
    response
}

pub(crate) fn remote_router(remote: Remote) -> Router {
    Router::new()
        .route("/api/{*rest}", axum::routing::any(proxy))
        .route("/.well-known/openmailbox", get(proxy))
        .with_state(Arc::new(remote))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn networks() {
        let proxies = parse_proxies("172.30.32.2, 10.0.0.0/8 fd00::/8").unwrap();
        let trusted = |ip: &str| proxies.iter().any(|net| net.contains(ip.parse().unwrap()));
        assert!(trusted("172.30.32.2") && trusted("::ffff:172.30.32.2") && trusted("10.9.8.7") && trusted("fd12::1"));
        assert!(!trusted("172.30.32.1") && !trusted("11.0.0.1") && !trusted("fe80::1"));
        assert!(parse_proxies("0.0.0.0/0").unwrap()[0].contains("8.8.8.8".parse().unwrap()));
        assert!(parse_proxies("10.0.0.0/33").is_err() && parse_proxies("nope").is_err());
    }

    /// The backend sets a session cookie on the first request; the next request, sent without
    /// cookies (another user), must reach the backend without it.
    #[tokio::test(flavor = "multi_thread")]
    async fn proxy_keeps_no_cookies() {
        use std::io::{Read, Write};
        let backend = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", backend.local_addr().unwrap());
        let seen = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = backend.accept().unwrap();
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
                    head.push(byte[0]);
                }
                requests.push(String::from_utf8_lossy(&head).to_lowercase());
                let answer = "HTTP/1.1 200 OK\r\nSet-Cookie: omw_session=alice; Path=/\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                stream.write_all(answer.as_bytes()).unwrap();
            }
            requests
        });
        let front = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let front_url = format!("http://{}/api/sync/state", front.local_addr().unwrap());
        tokio::spawn(crate::serve(front, remote_router(Remote::new(&url).unwrap())));
        for _ in 0..2 {
            let front_url = front_url.clone();
            // A fresh client each time: two browsers, one front.
            let cookie = tokio::task::spawn_blocking(move || {
                let response = ureq::get(&front_url).call().unwrap();
                response.headers()[header::SET_COOKIE].to_str().unwrap().to_owned()
            });
            assert_eq!(cookie.await.unwrap(), "omw_session=alice; Path=/");
        }
        let requests = seen.join().unwrap();
        assert!(requests.iter().all(|r| !r.contains("cookie")), "{requests:?}");
    }

    #[test]
    fn login_page_shows_only_the_methods_on() {
        let html = include_str!("login.html");
        let shown = |page: &str, id: &str| {
            let tag = page.split(&format!("id=\"{id}\"")).nth(1).unwrap().split('>').next().unwrap().to_owned();
            !tag.contains("hidden")
        };
        let oidc = Some("Croci <Connect>".to_owned());
        // OIDC only: the button, nothing local.
        let page = render_login(html, Some(&LoginView { oidc: oidc.clone(), ..LoginView::default() }), None);
        assert!(page.contains(">Se connecter avec Croci &lt;Connect&gt;</a>") && shown(&page, "sso") && !shown(&page, "local"), "{page}");
        // OIDC and password users: OIDC first, the rest folded under « Autre méthode ».
        let both = LoginView { password: true, oidc: oidc.clone(), ..LoginView::default() };
        let page = render_login(html, Some(&both), None);
        assert!(shown(&page, "sso") && shown(&page, "local") && !page.contains("id=\"local\" open") && !shown(&page, "passkey"));
        assert!(page.find("id=\"sso\"").unwrap() < page.find("id=\"local\"").unwrap());
        // Password and passkey, no OIDC: open form, no fold, no button.
        let page = render_login(html, Some(&LoginView { password: true, passkey: true, ..LoginView::default() }), None);
        assert!(!shown(&page, "sso") && page.contains("id=\"local\" open") && shown(&page, "passkey") && page.contains("<summary hidden>"));
        // Errors are shown; front-only mode leaves it to the page's script.
        assert!(render_login(html, Some(&both), Some("oidc")).contains("a échoué"));
        let front = render_login(html, None, None);
        assert!(!front.contains("{{") && !front.contains("data-rendered") && !shown(&front, "sso") && front.contains("id=\"local\" open"));
    }

    #[test]
    fn client_address_and_relayed_paths() {
        let trusted = parse_proxies("10.0.0.0/8").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "1.2.3.4, 203.0.113.5, 10.0.0.9".parse().unwrap());
        // From the proxy: the last address it did not add itself. From anyone else: the peer.
        assert_eq!(client_ip(Some("10.0.0.2".parse().unwrap()), &headers, &trusted), "203.0.113.5".parse::<IpAddr>().unwrap());
        assert_eq!(client_ip(Some("198.51.100.1".parse().unwrap()), &headers, &trusted), "198.51.100.1".parse::<IpAddr>().unwrap());
        assert_eq!(client_ip(Some("10.0.0.2".parse().unwrap()), &HeaderMap::new(), &trusted), "10.0.0.2".parse::<IpAddr>().unwrap());
        assert!(plain_path("/api/rpc/listAccounts") && plain_path("/api/sync/blocks"));
        for bad in ["/api/../x", "/api/%2e%2e/x", "/api//x", "/api/a%2Fb", "/api/./x", "/api/a\\b", "/api/%2E"] {
            assert!(!plain_path(bad), "{bad}");
        }
    }

    #[test]
    fn base_path_cannot_inject_markup() {
        assert!(valid_base("") && valid_base("/api/hassio_ingress/AbC-12_x"));
        for bad in ["/", "mail", "/a//b", "/../x", "/a\"><script>", "/a'b", "/a b", "/a\\b", "/a<", "/é"] {
            assert!(!valid_base(bad), "{bad}");
        }
        let html = inject("<head></head><script src=\"/_expo/a.js\"></script>", "/x/y", "n1");
        assert_eq!(html, "<head><script nonce=\"n1\">window.__OMW_BASE__=\"/x/y\"</script></head><script src=\"/x/y/_expo/a.js\"></script>");
        let built = inject("<head><link href=\"/__omw_base__/favicon.ico\">", "/ha/t", "n1");
        assert_eq!(built, "<head><script nonce=\"n1\">window.__OMW_BASE__=\"/ha/t\"</script><link href=\"/ha/t/favicon.ico\">");
        assert_eq!(inject("<head><a href=\"/__omw_base__/x\">", "", "n1"), "<head><script nonce=\"n1\">window.__OMW_BASE__=\"\"</script><a href=\"/x\">");
        assert!(Front::new(None, "/a\"b", vec![], "", "").is_err());
        assert!(Front::new(None, "", vec![], "", "https://c.example 'unsafe-inline';").is_err());
    }
}
