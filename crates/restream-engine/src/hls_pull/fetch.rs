//! The HTTP layer of one pull: the client, the requests it sends, and the
//! credentials that ride them.
//!
//! Two guards keep credentials from leaving the source's origin. [`AuthScope`]
//! presents them only on requests that share the origin, and the client's
//! redirect policy refuses to follow a redirect out of it — reqwest's own
//! guard strips `Authorization`, `Cookie` and `Proxy-Authorization` on a
//! cross-host redirect but leaves a custom header such as `X-Api-Key` on the
//! request. [`host_refused`] is the third: it refuses a playlist's or a
//! redirect's hop into loopback, link-local (cloud metadata) or a private
//! range, unless the source itself is there.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Url, redirect};
use tracing::warn;
use url::Host;

use super::digest;
use crate::hls_ingest::{BodyError, ObjectBody};
pub(super) use crate::net_guard::PrivateTarget;
use crate::net_guard::{GuardedResolver, host_refused, ip_refused};
use crate::resolver::{DEFAULT_RESOLVE_TIMEOUT, Resolver};
use restream_domain::domain::pipeline_input::{HeaderPair, PullAuth};

/// Connect timeout for origin requests; a stalled request is bounded by
/// `REQUEST_TIMEOUT` and by task cancellation.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Redirect hops a pull follows, as reqwest's default policy allows. A custom
/// policy has to bound the chain itself.
const MAX_REDIRECTS: usize = 10;
const USER_AGENT: &str = concat!("Restream/", env!("CARGO_PKG_VERSION"));

/// A pull's origin credentials, validated once.
pub(super) enum RequestAuth {
    None,
    Bearer(String),
    /// A whole cookie string, sent as the one `Cookie` header.
    Cookies(HeaderValue),
    Basic {
        username: String,
        password: String,
    },
    Headers(HeaderMap),
}

impl RequestAuth {
    pub(super) fn new(auth: &PullAuth) -> Result<Self, String> {
        Ok(match auth {
            PullAuth::None => Self::None,
            PullAuth::Bearer { token } => {
                // An invalid token would only fail at send time; reject it once.
                HeaderValue::from_str(token).map_err(|_| "invalid bearer token".to_string())?;
                Self::Bearer(token.clone())
            }
            PullAuth::Cookies { cookies } => {
                // The API validates a cookie string as a header value, so this
                // cannot fail for a saved input; a value that still cannot be
                // built must not reach a request.
                Self::Cookies(
                    HeaderValue::from_str(cookies)
                        .map_err(|_| "invalid cookie string".to_string())?,
                )
            }
            PullAuth::Basic { username, password } => Self::Basic {
                username: username.clone(),
                password: password.clone(),
            },
            PullAuth::Headers { headers } => Self::Headers(pair_headers(headers)?),
        })
    }

    /// Whether this pull has a credential to protect at all.
    pub(super) fn is_configured(&self) -> bool {
        !matches!(self, Self::None)
    }

    pub(super) fn apply(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self {
            Self::None => builder,
            Self::Bearer(token) => builder.bearer_auth(token),
            // One header, as a player sends it. The jar's own cookies are
            // added beside it for their domain, as reqwest merges them.
            Self::Cookies(cookies) => builder.header(header::COOKIE, cookies.clone()),
            Self::Basic { username, password } => builder.basic_auth(username, Some(password)),
            Self::Headers(headers) => builder.headers(headers.clone()),
        }
    }
}

/// An origin as RFC 6454 defines it: scheme, host and port. A URL with no
/// host or no known port has no origin and matches nothing.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Origin {
    scheme: String,
    host: String,
    port: u16,
}

impl Origin {
    pub(super) fn of(url: &Url) -> Option<Self> {
        Some(Self {
            scheme: url.scheme().to_string(),
            host: url.host_str()?.to_ascii_lowercase(),
            port: url.port_or_known_default()?,
        })
    }
}

/// The credentials of one pull, and the one origin they belong to. The
/// playlist URIs are resolved against the playlist URL but kept when they are
/// absolute, so a segment, map or variant on another host — an SSAI ad
/// segment, a second CDN, a compromised edge — would otherwise receive the
/// token or the password with no redirect involved. Only requests to the
/// source's own origin get any credential; every other origin gets none.
/// An `https` source whose playlist lists `http://` URIs on the same host and
/// port is another origin too (the scheme differs), so it gets none either.
pub(super) struct AuthScope {
    origin: Option<Origin>,
    auth: RequestAuth,
    /// The origin's last Digest challenge, once it answered a `basic`
    /// credential with one, and how many requests used its nonce.
    digest: std::sync::Mutex<Option<(digest::Challenge, u32)>>,
}

impl AuthScope {
    pub(super) fn new(source: &Url, auth: RequestAuth) -> Self {
        Self {
            origin: Origin::of(source),
            auth,
            digest: std::sync::Mutex::new(None),
        }
    }

    fn in_origin(&self, url: &Url) -> bool {
        matches!((&self.origin, Origin::of(url)), (Some(origin), Some(target)) if *origin == target)
    }

    /// Learn from a `401`: whether the request is worth sending again, now
    /// answering the origin's Digest challenge. A username and password
    /// answer whichever scheme the origin asks for, as FFmpeg's HTTP client
    /// does. A first challenge is answered at once, and a `stale=true` one
    /// (the nonce expired, the credentials did not) once more. A Digest answer
    /// refused without `stale` leaves this request's `401` standing, but its
    /// new challenge is still kept: an origin that restarted forgets its
    /// nonces and may not say `stale`, and the next request answers afresh.
    ///
    /// The answer's `uri` is the request URL's. A same-origin redirect that
    /// reqwest follows on its own keeps that answer, which a strict origin
    /// refuses; HLS origins rarely redirect inside one origin.
    fn learn_challenge(&self, url: &Url, response: &reqwest::Response) -> Result<bool, FetchError> {
        let RequestAuth::Basic { username, .. } = &self.auth else {
            return Ok(false);
        };
        if !self.in_origin(url) {
            return Ok(false);
        }
        let values = response
            .headers()
            .get_all(header::WWW_AUTHENTICATE)
            .iter()
            .filter_map(|value| value.to_str().ok());
        let challenge = match digest::select(values) {
            Ok(challenge) => challenge,
            Err(digest::Refusal::NotDigest) => return Ok(false),
            Err(digest::Refusal::Unsupported(reason)) => return Err(FetchError::Auth(reason)),
        };
        // A Digest username is a quoted string, not base64: outside visible
        // ASCII it needs RFC 7616's `username*`, and a header could not carry
        // it. Say so once rather than fail every backoff at the builder.
        if username
            .bytes()
            .any(|byte| !(byte == b' ' || byte.is_ascii_graphic()))
        {
            return Err(FetchError::Auth(
                "a Digest username outside visible ASCII needs RFC 7616 username*, which is not supported"
                    .to_string(),
            ));
        }
        let mut state = restream_sync::lock::lock(&self.digest);
        let answer_now = state.is_none() || challenge.stale;
        *state = Some((challenge, 0));
        Ok(answer_now)
    }

    /// Whether this pull has a credential to protect, which is what makes a
    /// downgrade or a redirect out of the origin worth refusing.
    pub(super) fn is_configured(&self) -> bool {
        self.auth.is_configured()
    }

    pub(super) fn apply(
        &self,
        url: &Url,
        builder: reqwest::RequestBuilder,
    ) -> reqwest::RequestBuilder {
        if !self.in_origin(url) {
            return builder;
        }
        if let RequestAuth::Basic { username, password } = &self.auth
            && let Some((challenge, uses)) = restream_sync::lock::lock(&self.digest).as_mut()
        {
            *uses = uses.saturating_add(1);
            let uri = &url[url::Position::BeforePath..url::Position::AfterQuery];
            let cnonce = hex_nonce(rand::random::<[u8; 16]>());
            let value =
                digest::authorization(challenge, username, password, "GET", uri, *uses, &cnonce);
            return builder.header(header::AUTHORIZATION, value);
        }
        self.auth.apply(builder)
    }
}

fn hex_nonce(bytes: [u8; 16]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Whether the source's host resolves into a refused range: a source there
/// says the operator meant an internal origin. A name that does not resolve
/// by [`DEFAULT_RESOLVE_TIMEOUT`] is not private; the fetch reports it.
pub(super) async fn source_resolves_private(resolver: &Resolver, url: &Url) -> bool {
    let Some(Host::Domain(name)) = url.host() else {
        return false;
    };
    let port = url.port_or_known_default().unwrap_or(0);
    let deadline = Instant::now() + DEFAULT_RESOLVE_TIMEOUT;
    match resolver.resolve(name, port, deadline).await {
        Ok(addresses) => addresses.iter().any(|address| ip_refused(address.ip())),
        Err(_) => false,
    }
}

/// How a URL is rendered in a pull log line: scheme, host, port and path, with
/// any query replaced by `?<redacted>` and any path segment that carries a `=`
/// replaced by `<redacted>`.
///
/// [`crate::secret_display::redact_url`] redacts only the query keys it knows
/// (`streamid`, `passphrase`, `key`, `stream_key`, `token`, `cid`), while a
/// signed origin carries its credential under its own key — Akamai `hdnts`,
/// CloudFront `Policy`/`Signature`/`Key-Pair-Id`, S3 `X-Amz-Signature` — which
/// it would print verbatim. The whole query is therefore dropped, at every
/// site that renders a URL: a segment or map URL from a signed playlist
/// carries a signature of its own, and so does a master that hands out signed
/// variant URLs. Userinfo is dropped with it, the same reason the source URL
/// may not carry any. Akamai's path form (`/hdntl=exp=…~acl=…~hmac=…/seg.ts`)
/// puts the credential in a path segment, so a segment that carries a `=`
/// prints as the marker too.
pub(super) fn log_url(raw: &str) -> String {
    let Ok(url) = Url::parse(raw) else {
        // Not a URL: keep the part before any query, which is where a
        // credential would sit.
        return match raw.split_once('?') {
            Some((head, _)) => format!("{head}?<redacted>"),
            None => raw.to_string(),
        };
    };
    let mut rendered = String::with_capacity(raw.len());
    rendered.push_str(url.scheme());
    rendered.push_str("://");
    rendered.push_str(url.host_str().unwrap_or_default());
    if let Some(port) = url.port() {
        rendered.push(':');
        rendered.push_str(&port.to_string());
    }
    for segment in url.path_segments().into_iter().flatten() {
        rendered.push('/');
        if segment.contains('=') {
            rendered.push_str("<redacted>");
        } else {
            rendered.push_str(segment);
        }
    }
    if url.query().is_some() {
        rendered.push_str("?<redacted>");
    }
    rendered
}

/// Why a redirect must not be followed, or `None` when the pull may follow
/// it.
///
/// A downgrade is refused for every pull: an `https` source must not be
/// silently weakened into fetching the clear.
///
/// A hop out of the source's origin is refused when the pull has credentials
/// to protect — they are presented per origin, and reqwest's own guard leaves
/// a custom header such as `X-Api-Key` on the request — or when the target
/// fails the address guard. With neither, it is followed, so a credential-less
/// origin that answers `302` to its nearest edge works. `allow_private` is the
/// source's own answer to that guard: a source that is itself in one of those
/// ranges may be redirected within them.
pub(super) fn redirect_refusal(
    previous: &Url,
    next: &Url,
    auth_configured: bool,
    allow_private: bool,
) -> Option<&'static str> {
    if previous.scheme() == "https" && next.scheme() == "http" {
        return Some("redirect would take the pull to http");
    }
    if Origin::of(previous) == Origin::of(next) {
        return None;
    }
    if auth_configured {
        return Some("redirect would carry credentials to another origin");
    }
    if !allow_private && host_refused(next) {
        return Some("redirect points at a private address");
    }
    None
}

/// Whether a failed playlist fetch means the per-variant URL is gone rather
/// than the origin being unhappy: a signed URL that expired answers 403, an
/// edge that dropped the variant answers 404, and a rotated session key
/// answers 401.
pub(super) fn variant_expired(error: &FetchError) -> bool {
    matches!(error, FetchError::Status(401 | 403 | 404))
}

pub(super) fn pair_headers(pairs: &[HeaderPair]) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    for pair in pairs {
        let name = HeaderName::from_bytes(pair.name.trim().as_bytes())
            .map_err(|_| format!("invalid request header name {:?}", pair.name))?;
        // The value is a credential: the error names the header, never it.
        let value = HeaderValue::from_str(&pair.value)
            .map_err(|_| format!("invalid value for request header {:?}", pair.name))?;
        headers.insert(name, value);
    }
    Ok(headers)
}

/// The pull's HTTP client, resolving names on `resolver`. `auth_configured`
/// and `allow_private` are what the redirect policy refuses on; see
/// [`redirect_refusal`].
pub(super) fn build_client(
    resolver: Arc<Resolver>,
    auth_configured: bool,
    allow_private: bool,
) -> Client {
    let tls = crate::egress::tls::resolve_client_config(None).unwrap_or_else(|error| {
        warn!(%error, "HLS pull TLS configuration unusable; using the default roots");
        crate::egress::tls::rustls_client_config()
    });
    restream_http::client_builder_with_tls((*tls).clone())
        .user_agent(USER_AGENT)
        // Mechanism 2 (signed cookies): a `Set-Cookie` on a playlist is
        // presented with that playlist's segments, as a browser or FFmpeg
        // `-cookies` does. Cookies are scoped by domain by the jar.
        .cookie_store(true)
        // A redirect is followed inside the hop count, and otherwise only as
        // `redirect_refusal` allows: a downgrade is refused outright, and a
        // hop out of the origin only for a credential-less pull pointed at a
        // host the address guard accepts. Anything else is stopped, and the
        // 3xx is what the caller then sees. Credentials are applied per origin
        // on top of this (see `AuthScope`), so this is the second guard rather
        // than the only one. A custom policy owns its own hop bound.
        .redirect(redirect::Policy::custom(move |attempt| {
            let refused = attempt.previous().len() > MAX_REDIRECTS
                || attempt.previous().last().is_some_and(|previous| {
                    redirect_refusal(previous, attempt.url(), auth_configured, allow_private)
                        .is_some()
                });
            if refused {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }))
        // The resolver guard holds only when the client connects directly: a
        // proxy (reqwest reads `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` by
        // default) resolves the target name itself, out of the guard's
        // sight, and an internal proxy's own name would be refused anyway.
        .no_proxy()
        .dns_resolver(Arc::new(GuardedResolver::on(resolver, allow_private)))
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .unwrap_or_else(|error| {
            warn!(%error, "HLS pull client build failed; using a default client");
            restream_http::client()
        })
}

pub(super) async fn send(
    client: &Client,
    url: &Url,
    scope: &AuthScope,
) -> Result<reqwest::Response, FetchError> {
    let mut response = request(client, url, scope).await?;
    // A Digest origin answers the first request with a challenge, and may
    // expire its nonce later (`stale=true`): at most two answers per request.
    for _ in 0..2 {
        if response.status() != reqwest::StatusCode::UNAUTHORIZED
            || !scope.learn_challenge(url, &response)?
        {
            break;
        }
        response = request(client, url, scope).await?;
    }
    let status = response.status();
    if !status.is_success() {
        return Err(FetchError::Status(status.as_u16()));
    }
    Ok(response)
}

async fn request(
    client: &Client,
    url: &Url,
    scope: &AuthScope,
) -> Result<reqwest::Response, FetchError> {
    scope
        .apply(url, client.get(url.clone()))
        .send()
        .await
        .map_err(|error| match private_target(&error) {
            Some(refused) => FetchError::PrivateTarget(refused.to_string()),
            None => FetchError::Request(error.without_url().to_string()),
        })
}

/// Read a bounded playlist body.
pub(super) async fn fetch_small(
    client: &Client,
    url: &Url,
    scope: &AuthScope,
    max_bytes: usize,
) -> Result<Vec<u8>, FetchError> {
    let response = send(client, url, scope).await?;
    let declared = response.content_length();
    if declared.is_some_and(|length| length > u64::try_from(max_bytes).unwrap_or(u64::MAX)) {
        return Err(FetchError::TooLarge);
    }
    let capacity = declared
        .and_then(|length| usize::try_from(length).ok())
        .unwrap_or(0)
        .min(max_bytes);
    let mut body = Vec::with_capacity(capacity);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| FetchError::Body(error.without_url().to_string()))?;
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(FetchError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Stream a bounded segment body into an ingest body, as an upload handler
/// frames its request body.
pub(super) async fn pump_body(
    response: reqwest::Response,
    limit: usize,
    body: &mut ObjectBody,
) -> Result<(), FetchError> {
    if let Some(length) = response.content_length()
        && length > u64::try_from(limit).unwrap_or(u64::MAX)
    {
        return Err(FetchError::TooLarge);
    }
    let mut total = 0usize;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| FetchError::Body(error.without_url().to_string()))?;
        total = total.saturating_add(chunk.len());
        if total > limit {
            return Err(FetchError::TooLarge);
        }
        body.push(&chunk).await.map_err(FetchError::BodyWrite)?;
    }
    Ok(())
}

#[derive(Debug)]
pub(super) enum FetchError {
    Request(String),
    /// The resolver refused the host: no request was issued.
    PrivateTarget(String),
    /// The origin asked for an authentication the pull cannot answer.
    Auth(String),
    Status(u16),
    TooLarge,
    Body(String),
    BodyWrite(BodyError),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Request(error) => write!(formatter, "origin request failed: {error}"),
            Self::Auth(reason) => write!(formatter, "origin authentication refused: {reason}"),
            Self::PrivateTarget(refused) => {
                write!(formatter, "HLS pull refuses a target that {refused}")
            }
            // A 3xx the pull did not follow: the client's redirect policy
            // refuses anything outside the source's origin, and an
            // `https`→`http` downgrade when there are credentials.
            Self::Status(status @ 300..=399) => write!(
                formatter,
                "origin answered HTTP {status}, a redirect the pull does not follow"
            ),
            Self::Status(status) => write!(formatter, "origin answered HTTP {status}"),
            Self::TooLarge => write!(formatter, "origin object is over its size bound"),
            Self::Body(error) => write!(formatter, "origin body read failed: {error}"),
            Self::BodyWrite(BodyError::TooLarge) => {
                write!(formatter, "origin object is over the ingest bound")
            }
            Self::BodyWrite(BodyError::BufferFull) => {
                write!(formatter, "HLS ingest buffer is full")
            }
        }
    }
}

/// The resolver's refusal, if that is what failed the request.
fn private_target(error: &reqwest::Error) -> Option<&PrivateTarget> {
    let mut source = std::error::Error::source(error);
    while let Some(current) = source {
        if let Some(refused) = current.downcast_ref::<PrivateTarget>() {
            return Some(refused);
        }
        source = current.source();
    }
    None
}
