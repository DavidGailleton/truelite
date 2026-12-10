//! Container registries (Docker Hub, GHCR, Quay, …), for the image update check of custom apps
//! (#60). Knows nothing about TrueNAS: [`crate::truenas::app_images`] finds the images and their
//! local digests, this module asks a registry which digest a tag points to now.
//!
//! The protocol is the OCI distribution API, as `docker pull` and TrueNAS's own daily check
//! (middlewared `plugins/apps_images/client.py`, TS-25.10.8) use it:
//! `HEAD https://<registry>/v2/<repo>/manifests/<tag>` with the manifest types accepted; a 401
//! names a token service (`WWW-Authenticate: Bearer realm=…,service=…,scope=…`) that hands out
//! anonymous pull tokens. The digest comes in `Docker-Content-Digest`, or as the SHA-256 of the
//! manifest when a registry leaves that header out. HEAD requests don't count against Docker
//! Hub's pull limit.
//!
//! Only HTTPS is spoken (redirects and token services included), anonymously: an image that
//! needs a login is reported as such. Every request has a timeout and a body size cap. A pull
//! token goes only to the image's registry and to the host that issued it (a registry may
//! redirect manifests there), never to a CDN or blob store a redirect points to.
//!
//! The image's own registry may be on the LAN (a self-hosted registry named in the compose
//! file). Any other host, reached through a redirect or named as a token service, must resolve
//! to public addresses only: a registry can't make truelite send requests into the NAS's network.
//! One check runs at a time in the whole server ([`Registry::try_check_slot`]).

use std::fmt;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Empty, Limited};
use hyper::body::Bytes;
use hyper::header;
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use serde::Deserialize;
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Longest a single request may take, connection included.
const TIMEOUT: Duration = Duration::from_secs(15);
/// Longest wait for one address of a host before the next is tried (a broken IPv6 route).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Largest response body read (a manifest list or a token is a few KiB).
const BODY_MAX: usize = 64 * 1024;
/// Redirects followed per request.
const REDIRECTS_MAX: usize = 3;
/// Docker Hub's registry host; `docker.io` is only its name in image references.
const DOCKER_HUB: &str = "registry-1.docker.io";
/// The manifest types asked for: multi-arch indexes first, so the digest is the one `docker
/// pull` records in the image's `RepoDigests`.
const ACCEPT_MANIFESTS: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.docker.distribution.manifest.v2+json, \
    application/vnd.oci.image.manifest.v1+json";

/// An image reference, normalised as Docker does: `nginx` is
/// `registry-1.docker.io/library/nginx:latest`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ImageRef {
    /// Host and optional port, e.g. `ghcr.io` or `registry-1.docker.io`.
    pub registry: String,
    /// Repository path, e.g. `library/nginx`.
    pub repo: String,
    /// The tag; `latest` when the reference names neither a tag nor a digest.
    pub tag: Option<String>,
    /// The `sha256:…` digest the reference is pinned to, if any.
    pub digest: Option<String>,
}

impl ImageRef {
    /// Parses a reference as written in a compose file or in Docker's `RepoTags`. `None` when
    /// it isn't a plain, valid reference (variables, spaces, bad characters).
    pub fn parse(reference: &str) -> Option<Self> {
        let (name, digest) = match reference.split_once('@') {
            Some((name, digest)) => (name, Some(digest)),
            None => (reference, None),
        };
        if digest.is_some_and(|d| !digest_ok(d)) {
            return None;
        }
        let name = name
            .strip_prefix("docker.io/")
            .or_else(|| name.strip_prefix("index.docker.io/"))
            .unwrap_or(name);
        let (registry, rest) = match name.split_once('/') {
            Some((first, rest)) if first.contains(['.', ':']) || first == "localhost" => {
                (first, rest)
            }
            _ => (DOCKER_HUB, name),
        };
        let (repo, tag) = match rest.rsplit_once(':') {
            Some((repo, tag)) if !tag.contains('/') => (repo, Some(tag)),
            _ => (rest, None),
        };
        let registry_ok = !registry.is_empty()
            && registry
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'));
        let repo_ok = !repo.is_empty()
            && !repo.starts_with('/')
            && !repo.ends_with('/')
            && !repo.contains("//")
            && repo.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'.' | b'_' | b'-' | b'/')
            });
        let tag_ok = tag.is_none_or(|t| {
            !t.is_empty()
                && t.len() <= 128
                && t.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        });
        if !(registry_ok && repo_ok && tag_ok) {
            return None;
        }
        let repo = if registry == DOCKER_HUB && !repo.contains('/') {
            format!("library/{repo}")
        } else {
            repo.to_owned()
        };
        let tag = match (tag, digest) {
            (Some(t), _) => Some(t.to_owned()),
            (None, Some(_)) => None,
            (None, None) => Some("latest".to_owned()),
        };
        Some(Self {
            registry: registry.to_owned(),
            repo,
            tag,
            digest: digest.map(str::to_owned),
        })
    }

    /// `registry/repo:tag`, the key under which the same tagged image is found locally; `None`
    /// for a reference pinned to a digest only.
    pub fn tagged(&self) -> Option<String> {
        let tag = self.tag.as_deref()?;
        Some(format!("{}/{}:{tag}", self.registry, self.repo))
    }
}

/// `sha256:` and 64 lowercase hex digits.
fn digest_ok(d: &str) -> bool {
    d.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Why a registry gave no digest, in plain words for the web app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckError {
    /// No answer: DNS, connection, TLS, timeout.
    Unreachable(String),
    /// The image is private, or the registry wants credentials truelite doesn't have.
    NeedsLogin,
    /// No such repository or tag.
    NotFound,
    /// Another HTTP status.
    Status(u16),
    /// An answer truelite can't use.
    BadAnswer(&'static str),
    /// A redirect or token service outside HTTPS.
    NotHttps,
}

impl fmt::Display for CheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable(why) => write!(f, "couldn't reach the registry ({why})"),
            Self::NeedsLogin => f.write_str("the registry asks for a login"),
            Self::NotFound => f.write_str("the registry doesn't know this image or tag"),
            Self::Status(code) => write!(f, "the registry answered with error {code}"),
            Self::BadAnswer(what) => write!(f, "the registry sent {what}"),
            Self::NotHttps => f.write_str("the registry pointed to an address without HTTPS"),
        }
    }
}

impl std::error::Error for CheckError {}

/// A request to a registry or its token service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub head: bool,
    /// An `https://` URL.
    pub url: String,
    pub accept: Option<&'static str>,
    pub bearer: Option<String>,
    /// The URL is on the image's own registry, which may be a private address. Any other host
    /// must resolve to public addresses only.
    pub private_ok: bool,
}

/// A response: its status, headers (names in lowercase) and body (empty for HEAD).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// The future of one [`Fetch::fetch`]. The error is a short reason ("timed out").
pub type FetchFuture<'a> = Pin<Box<dyn Future<Output = Result<Response, String>> + Send + 'a>>;

/// Sends one request. [`Https`] in the server; a fake in tests.
pub trait Fetch: Send + Sync {
    fn fetch(&self, req: Request) -> FetchFuture<'_>;
}

/// Asks registries for the current digest of a tag. Cheap to clone; clones share the check
/// slot.
#[derive(Clone)]
pub struct Registry {
    fetch: Arc<dyn Fetch>,
    /// One image check at a time in the whole server: bounds the load on the registries
    /// (Docker Hub limits anonymous clients) and on the NAS.
    checks: Arc<Semaphore>,
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registry").finish_non_exhaustive()
    }
}

impl Registry {
    pub fn new(fetch: Arc<dyn Fetch>) -> Self {
        Self {
            fetch,
            checks: Arc::new(Semaphore::new(1)),
        }
    }

    /// The right to run an image check, held until it is dropped; `None` while another check
    /// runs.
    pub fn try_check_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.checks).try_acquire_owned().ok()
    }

    /// Over HTTPS, trusting the Mozilla root certificates compiled into the binary (the image
    /// has no system certificate store).
    ///
    /// # Errors
    ///
    /// A rustls error if the ring provider supports none of the default protocol versions.
    pub fn https() -> Result<Self, rustls::Error> {
        Ok(Self::new(Arc::new(Https::new()?)))
    }

    /// The digest the tag of `image` points to now. A reference pinned to a digest has nothing
    /// newer: callers don't ask for it.
    ///
    /// # Errors
    ///
    /// [`CheckError`] when the registry can't be reached or gives no usable digest.
    pub async fn digest(&self, image: &ImageRef) -> Result<String, CheckError> {
        let tag = image.tag.as_deref().unwrap_or("latest");
        let home = format!("https://{}", image.registry);
        let url = format!("{home}/v2/{}/manifests/{tag}", image.repo);
        let mut bearer: Option<Bearer> = None;
        let mut res = self
            .send(&home, true, &url, Some(ACCEPT_MANIFESTS), None)
            .await?;
        if res.status == 401 {
            let challenge = res
                .header("www-authenticate")
                .and_then(Challenge::parse)
                .ok_or(CheckError::NeedsLogin)?;
            bearer = Some(self.token(&home, &challenge, &image.repo).await?);
            res = self
                .send(&home, true, &url, Some(ACCEPT_MANIFESTS), bearer.as_ref())
                .await?;
        }
        status_ok(res.status)?;
        if let Some(digest) = res.header("docker-content-digest").filter(|d| digest_ok(d)) {
            return Ok(digest.to_owned());
        }
        // No digest header: the digest is the hash of the manifest exactly as served.
        let res = self
            .send(&home, false, &url, Some(ACCEPT_MANIFESTS), bearer.as_ref())
            .await?;
        status_ok(res.status)?;
        if res.body.is_empty() {
            return Err(CheckError::BadAnswer("an empty manifest"));
        }
        Ok(sha256(&res.body))
    }

    /// An anonymous pull token from the token service named by `challenge`; `home` is the
    /// image's registry origin.
    async fn token(
        &self,
        home: &str,
        challenge: &Challenge,
        repo: &str,
    ) -> Result<Bearer, CheckError> {
        let scope = challenge
            .scope
            .clone()
            .unwrap_or_else(|| format!("repository:{repo}:pull"));
        let mut url = challenge.realm.clone();
        url.push(if url.contains('?') { '&' } else { '?' });
        if let Some(service) = &challenge.service {
            url.push_str("service=");
            url.push_str(&encode(service));
            url.push('&');
        }
        url.push_str("scope=");
        url.push_str(&encode(&scope));
        let res = self
            .send(home, false, &url, Some("application/json"), None)
            .await?;
        status_ok(res.status)?;
        #[derive(Deserialize)]
        struct Token {
            token: Option<String>,
            access_token: Option<String>,
        }
        let t: Token = serde_json::from_slice(&res.body)
            .map_err(|_| CheckError::BadAnswer("a token truelite can't read"))?;
        let token = t
            .token
            .or(t.access_token)
            .filter(|t| !t.is_empty())
            .ok_or(CheckError::BadAnswer("no token"))?;
        Ok(Bearer {
            token,
            issuer: origin(&challenge.realm).to_owned(),
        })
    }

    /// Sends a request, following up to [`REDIRECTS_MAX`] HTTPS redirects. Each hop carries the
    /// token only when it goes to `home`, the image's registry origin, or to the host that
    /// issued the token: not to blob stores or CDNs. Only `home` may be a private address.
    async fn send(
        &self,
        home: &str,
        head: bool,
        url: &str,
        accept: Option<&'static str>,
        bearer: Option<&Bearer>,
    ) -> Result<Response, CheckError> {
        let mut url = url.to_owned();
        for _ in 0..=REDIRECTS_MAX {
            if !url.starts_with("https://") {
                return Err(CheckError::NotHttps);
            }
            let here = origin(&url);
            let req = Request {
                head,
                url: url.clone(),
                accept,
                bearer: bearer
                    .filter(|b| here == home || here == b.issuer)
                    .map(|b| b.token.clone()),
                private_ok: here == home,
            };
            let res = self
                .fetch
                .fetch(req)
                .await
                .map_err(CheckError::Unreachable)?;
            if !matches!(res.status, 301 | 302 | 303 | 307 | 308) {
                return Ok(res);
            }
            let location = res
                .header("location")
                .ok_or(CheckError::BadAnswer("a redirect without an address"))?;
            let next = if let Some(rest) = location.strip_prefix("//") {
                // Protocol-relative: another host, same scheme.
                format!("https://{rest}")
            } else if location.starts_with('/') {
                format!("{}{location}", origin(&url))
            } else if location.contains("://") {
                location.to_owned()
            } else {
                return Err(CheckError::BadAnswer("a redirect truelite can't follow"));
            };
            url = next;
        }
        Err(CheckError::BadAnswer("too many redirects"))
    }
}

/// An anonymous pull token and the origin of the token service that issued it.
struct Bearer {
    token: String,
    issuer: String,
}

fn status_ok(status: u16) -> Result<(), CheckError> {
    match status {
        200 => Ok(()),
        401 | 403 => Err(CheckError::NeedsLogin),
        404 => Err(CheckError::NotFound),
        other => Err(CheckError::Status(other)),
    }
}

/// `https://host[:port]` of an absolute URL.
fn origin(url: &str) -> &str {
    let after = url.find("://").map_or(0, |i| i + 3);
    match url[after..].find('/') {
        Some(i) => &url[..after + i],
        None => url,
    }
}

/// `sha256:<hex>` of `bytes`.
fn sha256(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256:");
    for b in digest.as_ref() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Percent-encodes a query value (RFC 3986 unreserved characters kept).
fn encode(value: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// A `WWW-Authenticate: Bearer …` challenge.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Challenge {
    realm: String,
    service: Option<String>,
    scope: Option<String>,
}

impl Challenge {
    /// `None` for anything but a Bearer challenge with an HTTPS realm (Basic means a login).
    fn parse(header: &str) -> Option<Self> {
        let (scheme, params) = header.trim().split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return None;
        }
        let (mut realm, mut service, mut scope) = (None, None, None);
        let mut rest = params.trim();
        while !rest.is_empty() {
            let (key, after) = rest.split_once('=')?;
            let (value, after) = match after.strip_prefix('"') {
                // Quoted values may hold commas (`repository:a:pull,push`).
                Some(quoted) => {
                    let end = quoted.find('"')?;
                    (&quoted[..end], &quoted[end + 1..])
                }
                None => after.split_once(',').unwrap_or((after, "")),
            };
            match key.trim().to_ascii_lowercase().as_str() {
                "realm" => realm = Some(value.to_owned()),
                "service" => service = Some(value.to_owned()),
                "scope" => scope = Some(value.to_owned()),
                _ => {}
            }
            rest = after.trim_start_matches([',', ' ']);
        }
        let realm = realm.filter(|r| r.starts_with("https://"))?;
        Some(Self {
            realm,
            service,
            scope,
        })
    }
}

/// [`Fetch`] over HTTPS/1.1, one connection per request.
pub struct Https {
    tls: tokio_rustls::TlsConnector,
}

impl Https {
    /// # Errors
    ///
    /// A rustls error if the ring provider supports none of the default protocol versions.
    pub fn new() -> Result<Self, rustls::Error> {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            tls: tokio_rustls::TlsConnector::from(Arc::new(config)),
        })
    }

    async fn exchange(&self, req: Request) -> Result<Response, String> {
        let target = Target::parse(&req.url).ok_or("not a URL truelite can use")?;
        let host = target.host.as_str();
        let addrs = resolve(host, target.port, req.private_ok).await?;
        let tcp = connect(host, &addrs).await?;
        let name = ServerName::try_from(host.to_owned()).map_err(|e| format!("{host}: {e}"))?;
        let tls = self
            .tls
            .connect(name, tcp)
            .await
            .map_err(|e| format!("{host}: {e}"))?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .map_err(|e| format!("{host}: {e}"))?;
        // Drives the connection; stops when this request is done or abandoned.
        let conn = AbortOnDrop(tokio::spawn(async move {
            let _ = conn.await;
        }));
        let mut builder = hyper::Request::builder()
            .method(if req.head { "HEAD" } else { "GET" })
            .uri(target.path.as_str())
            .header(header::HOST, target.host_header())
            .header(
                header::USER_AGENT,
                concat!("truelite/", env!("CARGO_PKG_VERSION")),
            );
        if let Some(accept) = req.accept {
            builder = builder.header(header::ACCEPT, accept);
        }
        if let Some(token) = &req.bearer {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let request = builder
            .body(Empty::<Bytes>::new())
            .map_err(|e| e.to_string())?;
        let res = sender
            .send_request(request)
            .await
            .map_err(|e| format!("{host}: {e}"))?;
        let status = res.status().as_u16();
        let headers = res
            .headers()
            .iter()
            .filter_map(|(n, v)| Some((n.as_str().to_owned(), v.to_str().ok()?.to_owned())))
            .collect();
        let body = Limited::new(res.into_body(), BODY_MAX)
            .collect()
            .await
            .map_err(|e| format!("{host}: {e}"))?
            .to_bytes()
            .to_vec();
        drop(conn);
        Ok(Response {
            status,
            headers,
            body,
        })
    }
}

impl Fetch for Https {
    fn fetch(&self, req: Request) -> FetchFuture<'_> {
        Box::pin(async move {
            tokio::time::timeout(TIMEOUT, self.exchange(req))
                .await
                .unwrap_or_else(|_| Err("timed out".to_owned()))
        })
    }
}

/// Every address of `host`, in the resolver's order. When `private_ok` is false, every address
/// must be public: the ones connected to are the ones checked (no second lookup a DNS answer
/// could change).
async fn resolve(host: &str, port: u16, private_ok: bool) -> Result<Vec<SocketAddr>, String> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("{host}: {e}"))?
        .collect();
    if !private_ok && addrs.iter().any(|a| !is_public(a.ip())) {
        return Err(format!("{host} is on a private network, not followed"));
    }
    if addrs.is_empty() {
        return Err(format!("{host}: no address"));
    }
    Ok(addrs)
}

/// Connects to the first of `addrs` that answers, each tried for [`CONNECT_TIMEOUT`]: a host
/// whose IPv6 address is unreachable is still reached over IPv4. The error is the last one.
async fn connect(host: &str, addrs: &[SocketAddr]) -> Result<TcpStream, String> {
    let mut last = format!("{host}: no address");
    for addr in addrs {
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(tcp)) => return Ok(tcp),
            Ok(Err(e)) => last = format!("{host}: {e}"),
            Err(_) => last = format!("{host}: connection timed out"),
        }
    }
    Err(last)
}

/// Whether `ip` is an internet address: not private, loopback, link-local, shared (CGNAT,
/// Tailscale), benchmarking, documentation, IETF-reserved, multicast or unspecified. IPv6
/// addresses that carry an IPv4 one (mapped, 6to4, NAT64) are judged by that address; the
/// other translation and tunnel ranges (IPv4-compatible, local NAT64, Teredo) are refused.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                || (a == 100 && (64..128).contains(&b))
                // IETF protocol assignments, 6to4 relay anycast, benchmarking.
                || (a == 192 && b == 0 && c == 0)
                || (a == 192 && b == 88 && c == 99)
                || (a == 198 && (b & 0xfe) == 18)
                || a >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            let o = v6.octets();
            let embedded = |i: usize| IpAddr::V4(Ipv4Addr::new(o[i], o[i + 1], o[i + 2], o[i + 3]));
            // 6to4: 2002:AABB:CCDD::/48 routes to AA.BB.CC.DD.
            if seg[0] == 0x2002 {
                return is_public(embedded(2));
            }
            // Well-known NAT64 prefix 64:ff9b::/96: the last 32 bits are the IPv4 address.
            if seg[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return is_public(embedded(12));
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                // IPv4-compatible ::/96 (deprecated), :: and ::1 included.
                || seg[..6] == [0; 6]
                // Local-use NAT64 64:ff9b:1::/48 and any other 64:ff9b form.
                || (seg[0] == 0x64 && seg[1] == 0xff9b)
                // Deprecated site-local fec0::/10.
                || (seg[0] & 0xffc0) == 0xfec0
                // Teredo 2001::/32 and documentation 2001:db8::/32.
                || (seg[0] == 0x2001 && (seg[1] == 0 || seg[1] == 0xdb8))
                // Discard-only 100::/64.
                || seg[..4] == [0x100, 0, 0, 0])
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The parts of an `https://` URL a request needs.
#[derive(Debug, PartialEq, Eq)]
struct Target {
    host: String,
    port: u16,
    /// Path and query, starting with `/`.
    path: String,
}

impl Target {
    fn parse(url: &str) -> Option<Self> {
        let rest = url.strip_prefix("https://")?;
        let (authority, path) = match rest.find(['/', '?']) {
            Some(i) if rest[i..].starts_with('/') => (&rest[..i], rest[i..].to_owned()),
            Some(i) => (&rest[..i], format!("/{}", &rest[i..])),
            None => (rest, "/".to_owned()),
        };
        // No user info, no IPv6 literals: registries are named hosts.
        if authority.contains(['@', '[']) {
            return None;
        }
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => (host, port.parse().ok()?),
            None => (authority, 443),
        };
        if host.is_empty() {
            return None;
        }
        Some(Self {
            host: host.to_ascii_lowercase(),
            port,
            path,
        })
    }

    fn host_header(&self) -> String {
        if self.port == 443 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! A registry in memory: answers by URL, records what was asked.
    use std::sync::Mutex;

    use super::*;

    type Handler = Box<dyn Fn(&Request) -> Result<Response, String> + Send + Sync>;

    pub struct FakeFetch {
        handler: Handler,
        pub seen: Mutex<Vec<Request>>,
    }

    impl FakeFetch {
        pub fn new(
            handler: impl Fn(&Request) -> Result<Response, String> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                handler: Box::new(handler),
                seen: Mutex::new(Vec::new()),
            })
        }

        pub fn seen(&self) -> Vec<Request> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl Fetch for FakeFetch {
        fn fetch(&self, req: Request) -> FetchFuture<'_> {
            let res = (self.handler)(&req);
            self.seen.lock().unwrap().push(req);
            Box::pin(async move { res })
        }
    }

    pub fn status(status: u16, headers: &[(&str, &str)]) -> Response {
        Response {
            status,
            headers: headers
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect(),
            body: Vec::new(),
        }
    }

    /// A registry that is never reached (tests that don't check images).
    pub fn offline() -> Registry {
        Registry::new(FakeFetch::new(|_| Err("offline".to_owned())))
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeFetch, status};
    use super::*;

    const D1: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

    fn r(registry: &str, repo: &str, tag: Option<&str>, digest: Option<&str>) -> ImageRef {
        ImageRef {
            registry: registry.to_owned(),
            repo: repo.to_owned(),
            tag: tag.map(str::to_owned),
            digest: digest.map(str::to_owned),
        }
    }

    #[test]
    fn references_are_normalised_like_docker() {
        let hub = DOCKER_HUB;
        let cases = [
            ("nginx", r(hub, "library/nginx", Some("latest"), None)),
            ("nginx:1.27", r(hub, "library/nginx", Some("1.27"), None)),
            (
                "docker.io/nginx",
                r(hub, "library/nginx", Some("latest"), None),
            ),
            (
                "docker.io/linuxserver/sonarr:4",
                r(hub, "linuxserver/sonarr", Some("4"), None),
            ),
            ("index.docker.io/a/b", r(hub, "a/b", Some("latest"), None)),
            ("ghcr.io/a/b:t", r("ghcr.io", "a/b", Some("t"), None)),
            ("ghcr.io/a/b/c", r("ghcr.io", "a/b/c", Some("latest"), None)),
            (
                "localhost:5000/x",
                r("localhost:5000", "x", Some("latest"), None),
            ),
            (
                "registry.example.com:8443/team/app:v1.2",
                r("registry.example.com:8443", "team/app", Some("v1.2"), None),
            ),
            (
                &format!("ghcr.io/a/b@{D1}"),
                r("ghcr.io", "a/b", None, Some(D1)),
            ),
            (
                &format!("nginx:1@{D1}"),
                r(hub, "library/nginx", Some("1"), Some(D1)),
            ),
        ];
        for (input, want) in cases {
            assert_eq!(ImageRef::parse(input).as_ref(), Some(&want), "{input}");
        }
        assert_eq!(
            ImageRef::parse("nginx").unwrap().tagged().as_deref(),
            Some("registry-1.docker.io/library/nginx:latest")
        );
        assert_eq!(
            ImageRef::parse(&format!("a/b@{D1}")).unwrap().tagged(),
            None
        );
    }

    #[test]
    fn odd_references_are_refused() {
        for bad in [
            "",
            "${IMAGE}",
            "ghcr.io/a/b:${TAG}",
            "Nginx",
            "nginx latest",
            "ghcr.io/",
            "ghcr.io/a//b",
            "a/b:",
            "a@sha256:abc",
            "a@md5:0123",
            "a/b:t/x",
            "a?b",
        ] {
            assert_eq!(ImageRef::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn bearer_challenges_are_parsed() {
        let c = Challenge::parse(
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/nginx:pull,push""#,
        )
        .unwrap();
        assert_eq!(c.realm, "https://auth.docker.io/token");
        assert_eq!(c.service.as_deref(), Some("registry.docker.io"));
        assert_eq!(
            c.scope.as_deref(),
            Some("repository:library/nginx:pull,push")
        );
        let bare = Challenge::parse("bearer realm=https://ghcr.io/token, service=ghcr.io").unwrap();
        assert_eq!(bare.realm, "https://ghcr.io/token");
        assert_eq!(bare.service.as_deref(), Some("ghcr.io"));
        assert_eq!(bare.scope, None);
        for refused in [
            r#"Basic realm="Registry""#,
            r#"Bearer realm="http://auth.example.com/token""#,
            r#"Bearer service="x""#,
            "Bearer",
        ] {
            assert_eq!(Challenge::parse(refused), None, "{refused}");
        }
    }

    #[test]
    fn urls_split_into_host_port_and_path() {
        assert_eq!(
            Target::parse("https://Ghcr.io/v2/a/manifests/t"),
            Some(Target {
                host: "ghcr.io".into(),
                port: 443,
                path: "/v2/a/manifests/t".into()
            })
        );
        let t = Target::parse("https://r.example:8443?x=1").unwrap();
        assert_eq!((t.port, t.path.as_str()), (8443, "/?x=1"));
        assert_eq!(t.host_header(), "r.example:8443");
        for bad in [
            "http://a/b",
            "https://",
            "https://u:p@a/b",
            "https://[::1]/",
            "https://a:x/",
        ] {
            assert_eq!(Target::parse(bad), None, "{bad}");
        }
        assert_eq!(origin("https://a.b:1/c/d"), "https://a.b:1");
        assert_eq!(origin("https://a.b"), "https://a.b");
    }

    #[test]
    fn query_values_are_percent_encoded() {
        assert_eq!(encode("repository:a/b:pull"), "repository%3Aa%2Fb%3Apull");
        assert_eq!(encode("a-b.c_d~"), "a-b.c_d~");
    }

    fn nginx() -> ImageRef {
        ImageRef::parse("nginx").unwrap()
    }

    /// Token `T` from Docker Hub's token service.
    fn hub_token() -> Bearer {
        Bearer {
            token: "T".into(),
            issuer: "https://auth.docker.io".into(),
        }
    }

    #[tokio::test]
    async fn an_anonymous_token_is_fetched_after_a_401() {
        let fetch = FakeFetch::new(|req| match (req.url.as_str(), req.bearer.as_deref()) {
            ("https://registry-1.docker.io/v2/library/nginx/manifests/latest", None) => Ok(status(
                401,
                &[(
                    "WWW-Authenticate",
                    r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/nginx:pull""#,
                )],
            )),
            (url, None) if url.starts_with("https://auth.docker.io/token?") => Ok(Response {
                status: 200,
                body: br#"{"token":"T1"}"#.to_vec(),
                ..Response::default()
            }),
            (_, Some("T1")) => Ok(status(200, &[("docker-content-digest", D1)])),
            other => panic!("unexpected {other:?}"),
        });
        let registry = Registry::new(fetch.clone());
        assert_eq!(registry.digest(&nginx()).await.unwrap(), D1);
        let seen = fetch.seen();
        assert_eq!(seen.len(), 3);
        assert!(seen[0].head && seen[2].head && !seen[1].head);
        assert_eq!(
            seen[1].url,
            "https://auth.docker.io/token?service=registry.docker.io&scope=repository%3Alibrary%2Fnginx%3Apull"
        );
        assert_eq!(seen[2].accept, Some(ACCEPT_MANIFESTS));
    }

    #[tokio::test]
    async fn a_missing_digest_header_falls_back_to_hashing_the_manifest() {
        let manifest = br#"{"schemaVersion":2}"#.to_vec();
        let body = manifest.clone();
        let fetch = FakeFetch::new(move |req| {
            Ok(if req.head {
                status(200, &[])
            } else {
                Response {
                    status: 200,
                    body: body.clone(),
                    ..Response::default()
                }
            })
        });
        let digest = Registry::new(fetch).digest(&nginx()).await.unwrap();
        assert_eq!(digest, sha256(&manifest));
        assert!(digest_ok(&digest), "{digest}");
    }

    #[tokio::test]
    async fn failures_have_plain_reasons() {
        async fn digest_with(res: Result<Response, String>) -> CheckError {
            let fetch = FakeFetch::new(move |_| res.clone());
            Registry::new(fetch).digest(&nginx()).await.unwrap_err()
        }
        assert_eq!(
            digest_with(Ok(status(
                401,
                &[("www-authenticate", r#"Basic realm="x""#)]
            )))
            .await,
            CheckError::NeedsLogin
        );
        assert_eq!(
            digest_with(Ok(status(404, &[]))).await,
            CheckError::NotFound
        );
        assert_eq!(
            digest_with(Ok(status(500, &[]))).await,
            CheckError::Status(500)
        );
        assert_eq!(
            digest_with(Err("timed out".into())).await,
            CheckError::Unreachable("timed out".into())
        );
        assert_eq!(
            digest_with(Ok(status(302, &[("location", "http://evil.example/x")]))).await,
            CheckError::NotHttps
        );
        assert_eq!(
            digest_with(Ok(status(302, &[("location", "/again")]))).await,
            CheckError::BadAnswer("too many redirects")
        );
        // A token the registry then refuses: a private image.
        let fetch = FakeFetch::new(|req| {
            Ok(if req.url.starts_with("https://auth.example/") {
                Response {
                    status: 200,
                    body: br#"{"access_token":"A"}"#.to_vec(),
                    ..Response::default()
                }
            } else {
                status(
                    401,
                    &[(
                        "www-authenticate",
                        r#"Bearer realm="https://auth.example/t""#,
                    )],
                )
            })
        });
        let err = Registry::new(fetch.clone())
            .digest(&nginx())
            .await
            .unwrap_err();
        assert_eq!(err, CheckError::NeedsLogin);
        assert_eq!(fetch.seen()[2].bearer.as_deref(), Some("A"));
        assert!(
            fetch.seen()[1]
                .url
                .ends_with("?scope=repository%3Alibrary%2Fnginx%3Apull")
        );
        assert_eq!(
            CheckError::NeedsLogin.to_string(),
            "the registry asks for a login"
        );
    }

    #[tokio::test]
    async fn redirects_keep_the_token_only_on_the_same_origin() {
        let fetch = FakeFetch::new(|req| {
            Ok(match req.url.as_str() {
                "https://registry-1.docker.io/v2/library/nginx/manifests/latest" => {
                    status(307, &[("location", "/v2/moved")])
                }
                "https://registry-1.docker.io/v2/moved" => {
                    status(307, &[("location", "https://cdn.example/m")])
                }
                _ => status(200, &[("docker-content-digest", D1)]),
            })
        });
        let registry = Registry::new(fetch.clone());
        let res = registry
            .send(
                "https://registry-1.docker.io",
                true,
                "https://registry-1.docker.io/v2/library/nginx/manifests/latest",
                None,
                Some(&hub_token()),
            )
            .await
            .unwrap();
        assert_eq!(res.status, 200);
        let seen = fetch.seen();
        let bearers: Vec<_> = seen.iter().map(|r| r.bearer.clone()).collect();
        assert_eq!(bearers, [Some("T".into()), Some("T".into()), None]);
        // Only the image's own registry may be a private address.
        let private: Vec<_> = seen.iter().map(|r| r.private_ok).collect();
        assert_eq!(private, [true, true, false]);
    }

    /// A registry that sends manifests to the host of its token service (ghcr.io behind
    /// another name): the token goes there too, so the image doesn't look private.
    #[tokio::test]
    async fn the_token_follows_a_redirect_to_the_host_that_issued_it() {
        let fetch = FakeFetch::new(|req| {
            Ok(match (req.url.as_str(), req.bearer.as_deref()) {
                ("https://cr.example/v2/a/b/manifests/latest", None) => status(
                    401,
                    &[(
                        "www-authenticate",
                        r#"Bearer realm="https://ghcr.io/token",service="ghcr.io""#,
                    )],
                ),
                (url, None) if url.starts_with("https://ghcr.io/token?") => Response {
                    status: 200,
                    body: br#"{"token":"G"}"#.to_vec(),
                    ..Response::default()
                },
                ("https://cr.example/v2/a/b/manifests/latest", Some("G")) => status(
                    307,
                    &[("location", "https://ghcr.io/v2/a/b/manifests/latest")],
                ),
                ("https://ghcr.io/v2/a/b/manifests/latest", Some("G")) => {
                    status(200, &[("docker-content-digest", D1)])
                }
                _ => status(401, &[]),
            })
        });
        let image = ImageRef::parse("cr.example/a/b").unwrap();
        let digest = Registry::new(fetch.clone()).digest(&image).await;
        assert_eq!(digest.as_deref(), Ok(D1));
        let last = fetch.seen().pop().unwrap();
        assert_eq!(last.url, "https://ghcr.io/v2/a/b/manifests/latest");
        assert_eq!(last.bearer.as_deref(), Some("G"));
        assert!(!last.private_ok);
    }

    #[tokio::test]
    async fn protocol_relative_redirects_go_to_the_other_host() {
        let fetch = FakeFetch::new(|req| {
            Ok(match req.url.as_str() {
                "https://registry-1.docker.io/v2/library/nginx/manifests/latest" => {
                    status(307, &[("location", "//cdn.example/m")])
                }
                _ => status(200, &[("docker-content-digest", D1)]),
            })
        });
        let registry = Registry::new(fetch.clone());
        let url = "https://registry-1.docker.io/v2/library/nginx/manifests/latest";
        let home = "https://registry-1.docker.io";
        let res = registry
            .send(home, true, url, None, Some(&hub_token()))
            .await
            .unwrap();
        assert_eq!(res.status, 200);
        let seen = fetch.seen();
        assert_eq!(seen[1].url, "https://cdn.example/m");
        assert_eq!(seen[1].bearer, None);
        assert!(!seen[1].private_ok);
        // A relative address without a leading slash is refused.
        let fetch = FakeFetch::new(|_| Ok(status(302, &[("location", "x/y")])));
        let err = Registry::new(fetch)
            .send(home, true, url, None, None)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            CheckError::BadAnswer("a redirect truelite can't follow")
        );
    }

    #[test]
    fn only_internet_addresses_are_public() {
        for public in [
            "1.1.1.1",
            "140.82.112.3",
            "2606:4700::1111",
            "::ffff:8.8.8.8",
            "2002:808:808::1",
            "64:ff9b::808:808",
            "2001:4860::8888",
        ] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
        for private in [
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.10",
            "127.0.0.1",
            "169.254.169.254",
            "100.100.1.2",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "192.0.2.1",
            "240.0.0.1",
            "::1",
            "::",
            "fd7a:115c:a1e0::1",
            "fe80::1",
            "ff02::1",
            "::ffff:192.168.1.1",
            "198.18.0.1",
            "198.19.255.1",
            "192.0.0.8",
            "192.88.99.1",
            "2002:c0a8:101::1",
            "2002:a00:1::1",
            "64:ff9b::a00:1",
            "64:ff9b:1::1",
            "::10.0.0.1",
            "::8.8.8.8",
            "fec0::1",
            "2001:db8::1",
            "2001::1",
            "100::1",
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
    }

    #[tokio::test]
    async fn private_hosts_are_refused_unless_they_are_the_registry() {
        let err = resolve("localhost", 443, false).await.unwrap_err();
        assert!(err.contains("private network"), "{err}");
        assert!(resolve("localhost", 443, true).await.is_ok());
    }

    #[test]
    fn one_check_at_a_time_across_clones() {
        let registry = fake::offline();
        let slot = registry.try_check_slot().unwrap();
        assert!(registry.clone().try_check_slot().is_none());
        drop(slot);
        assert!(registry.try_check_slot().is_some());
    }

    /// Real registries over the network: `cargo test registry_smoke -- --ignored`.
    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn registry_smoke() {
        let registry = Registry::https().unwrap();
        for image in [
            "nginx:latest",
            "ghcr.io/davidgailleton/truelite:latest",
            "lscr.io/linuxserver/sonarr:latest",
            "quay.io/prometheus/node-exporter:latest",
        ] {
            let parsed = ImageRef::parse(image).unwrap();
            let digest = registry.digest(&parsed).await;
            eprintln!("{image}: {digest:?}");
            assert!(digest_ok(&digest.unwrap()), "{image}");
        }
        let missing = ImageRef::parse("ghcr.io/davidgailleton/no-such-image:x").unwrap();
        let err = registry.digest(&missing).await.unwrap_err();
        eprintln!("missing: {err}");
        assert!(
            matches!(err, CheckError::NotFound | CheckError::NeedsLogin),
            "{err:?}"
        );
    }

    #[test]
    fn the_https_client_builds() {
        assert!(Https::new().is_ok());
    }
}
