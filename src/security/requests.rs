//! Bounded origin-server request policy. No distributed rate limiting or WAF.
use anyhow::{Result, ensure};
use axum::{
    body::{Body, Bytes, HttpBody},
    extract::{ConnectInfo, DefaultBodyLimit, Request},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header, uri::Authority},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RequestConfig {
    pub enabled: bool,
    pub max_body_bytes: usize,
    pub max_header_bytes: usize,
    pub max_headers: usize,
    pub max_uri_bytes: usize,
    pub timeout_seconds: u64,
    pub max_concurrent: usize,
    /// Longest matching path prefix overrides the body limit and timeout.
    pub routes: BTreeMap<String, RequestOverride>,
}
impl Default for RequestConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_body_bytes: 2 * 1024 * 1024,
            max_header_bytes: 32 * 1024,
            max_headers: 100,
            max_uri_bytes: 8192,
            timeout_seconds: 30,
            max_concurrent: 256,
            routes: BTreeMap::new(),
        }
    }
}
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RequestOverride {
    pub max_body_bytes: Option<usize>,
    pub timeout_seconds: Option<u64>,
}
fn valid_prefix(prefix: &str) -> bool {
    prefix == "/"
        || prefix.starts_with('/')
            && !prefix.ends_with('/')
            && prefix[1..].split('/').all(crate::routing::valid_segment)
}
fn matched_prefix<'a, T>(routes: &'a BTreeMap<String, T>, path: &str) -> Option<(&'a str, &'a T)> {
    routes
        .iter()
        .filter(|(prefix, _)| {
            prefix.as_str() == "/"
                || path == prefix.as_str()
                || path
                    .strip_prefix(prefix.as_str())
                    .is_some_and(|tail| tail.starts_with('/'))
        })
        .max_by_key(|(prefix, _)| prefix.len())
        .map(|(prefix, rule)| (prefix.as_str(), rule))
}
impl RequestConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        let valid_body = |n| (1..=1024 * 1024 * 1024).contains(&n);
        let valid_time = |n| (1..=3600).contains(&n);
        ensure!(
            valid_body(self.max_body_bytes)
                && valid_time(self.timeout_seconds)
                && (1024..=1024 * 1024).contains(&self.max_header_bytes)
                && (1..=1024).contains(&self.max_headers)
                && (256..=65536).contains(&self.max_uri_bytes)
                && (1..=8192).contains(&self.max_concurrent),
            "invalid security request limits"
        );
        ensure!(
            self.routes.len() <= 128
                && self.routes.iter().all(|(prefix, rule)| valid_prefix(prefix)
                    && rule.max_body_bytes.is_none_or(valid_body)
                    && rule.timeout_seconds.is_none_or(valid_time)),
            "invalid security request route overrides"
        );
        Ok(())
    }
    fn limits(&self, path: &str) -> (usize, Duration) {
        let rule = matched_prefix(&self.routes, path).map(|(_, rule)| rule);
        (
            rule.and_then(|rule| rule.max_body_bytes)
                .unwrap_or(self.max_body_bytes),
            Duration::from_secs(
                rule.and_then(|rule| rule.timeout_seconds)
                    .unwrap_or(self.timeout_seconds),
            ),
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RateConfig {
    pub max_keys: usize,
    pub routes: BTreeMap<String, RateRule>,
}
impl Default for RateConfig {
    fn default() -> Self {
        Self {
            max_keys: 4096,
            routes: BTreeMap::new(),
        }
    }
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RateRule {
    pub requests: u32,
    pub window_seconds: u64,
}
impl RateConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            (1..=100_000).contains(&self.max_keys)
                && self.routes.len() <= 128
                && self.routes.iter().all(|(prefix, rule)| valid_prefix(prefix)
                    && (1..=1_000_000).contains(&rule.requests)
                    && (1..=3600).contains(&rule.window_seconds)),
            "invalid route rate limits"
        );
        Ok(())
    }
}

/// Verified transport peer and, only from configured trusted proxy peers,
/// forwarded client identity. Native Tisser transport itself is plain HTTP.
#[derive(Clone, Copy, Debug, Default)]
pub struct ClientInfo {
    peer_ip: Option<IpAddr>,
    client_ip: Option<IpAddr>,
    secure: bool,
}
impl ClientInfo {
    pub fn peer_ip(self) -> Option<IpAddr> {
        self.peer_ip
    }
    pub fn client_ip(self) -> Option<IpAddr> {
        self.client_ip
    }
    pub fn is_secure(self) -> bool {
        self.secure
    }
}

fn authority(value: &str) -> Option<Authority> {
    if value.is_empty() || value.contains(['@', ',', '/', '\\', ' ', '\t', '*', '?', '#']) {
        return None;
    }
    let authority: Authority = value.parse().ok()?;
    (!authority.host().is_empty()
        && (authority.as_str() == authority.host() || authority.port_u16().is_some()))
    .then_some(authority)
}
pub(super) fn validate_network(config: &super::SecurityConfig) -> Result<()> {
    ensure!(
        config.allowed_hosts.len() <= 128
            && config
                .allowed_hosts
                .iter()
                .all(|host| authority(host).is_some()),
        "invalid allowed_hosts (exact host or host:port, no wildcards)"
    );
    ensure!(
        config.trusted_proxies.len() <= 128,
        "too many trusted proxies"
    );
    Ok(())
}
fn bad(status: StatusCode) -> Response {
    let mut response = status.into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
fn retry(status: StatusCode, seconds: u64) -> Response {
    let mut response = bad(status);
    if let Ok(value) = HeaderValue::from_str(&seconds.max(1).to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}
fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, StatusCode> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    value
        .to_str()
        .map(Some)
        .map_err(|_| StatusCode::BAD_REQUEST)
}
fn peer_ip(req: &Request) -> Option<IpAddr> {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0.ip().to_canonical())
}
fn trusted(ip: IpAddr, proxies: &[ipnet::IpNet]) -> bool {
    proxies.iter().any(|network| network.contains(&ip))
}
pub(crate) fn prepare_hosts(config: &super::SecurityConfig) -> Vec<Authority> {
    config
        .allowed_hosts
        .iter()
        .filter_map(|value| authority(value))
        .collect()
}
fn inspect(
    allowed_hosts: &[Authority],
    config: &super::SecurityConfig,
    request: &mut Request,
) -> Result<ClientInfo, StatusCode> {
    if !config.allowed_hosts.is_empty() {
        let host_header = single_header(request.headers(), "host")?.map(authority);
        if host_header.as_ref().is_some_and(Option::is_none) {
            return Err(StatusCode::BAD_REQUEST);
        }
        let header_host = host_header.flatten();
        let uri_host = request
            .uri()
            .authority()
            .map(|value| authority(value.as_str()).ok_or(StatusCode::BAD_REQUEST))
            .transpose()?;
        let uri_host = uri_host.as_ref();
        if let (Some(header), Some(uri)) = (&header_host, uri_host)
            && (!header.host().eq_ignore_ascii_case(uri.host())
                || header.port_u16() != uri.port_u16())
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        let host = uri_host
            .or(header_host.as_ref())
            .ok_or(StatusCode::BAD_REQUEST)?;
        if !allowed_hosts.iter().any(|allowed| {
            allowed.host().eq_ignore_ascii_case(host.host())
                && allowed
                    .port_u16()
                    .is_none_or(|port| host.port_u16() == Some(port))
        }) {
            return Err(StatusCode::MISDIRECTED_REQUEST);
        }
    }
    let peer = peer_ip(request);
    let mut client = ClientInfo {
        peer_ip: peer,
        client_ip: peer,
        secure: false,
    };
    if peer.is_some_and(|ip| trusted(ip, &config.trusted_proxies)) {
        if let Some(forwarded) = single_header(request.headers(), "x-forwarded-for")? {
            if forwarded.len() > 2048 {
                return Err(StatusCode::BAD_REQUEST);
            }
            let addresses: Vec<_> = forwarded
                .split(',')
                .take(33)
                .map(|part| part.trim().parse::<IpAddr>().map(|ip| ip.to_canonical()))
                .collect::<Result<_, _>>()
                .map_err(|_| StatusCode::BAD_REQUEST)?;
            if addresses.is_empty() || addresses.len() > 32 {
                return Err(StatusCode::BAD_REQUEST);
            }
            client.client_ip = addresses
                .iter()
                .rev()
                .find(|ip| !trusted(**ip, &config.trusted_proxies))
                .copied()
                .or_else(|| addresses.first().copied());
        }
        if let Some(proto) = single_header(request.headers(), "x-forwarded-proto")? {
            client.secure = match proto {
                "https" => true,
                "http" => false,
                _ => return Err(StatusCode::BAD_REQUEST),
            };
        }
    }
    // Provide verified context rather than allowing forwarding headers to
    // become accidental authority in handlers or middleware.
    if config.enabled
        || config.requests.enabled
        || !config.trusted_proxies.is_empty()
        || !config.allowed_hosts.is_empty()
        || !config.rate_limit.routes.is_empty()
    {
        for name in [
            "forwarded",
            "x-forwarded-for",
            "x-forwarded-host",
            "x-forwarded-port",
            "x-forwarded-proto",
            "x-real-ip",
            "cf-connecting-ip",
        ] {
            request.headers_mut().remove(name);
        }
    }
    Ok(client)
}
fn normalized_path(uri: &Uri) -> Result<std::borrow::Cow<'_, str>, StatusCode> {
    let decoded = percent_encoding::percent_decode_str(uri.path())
        .decode_utf8()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if decoded.contains(['\\', '\0'])
        || decoded.contains("//")
        || decoded.split('/').any(|part| part == "." || part == "..")
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(decoded)
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct RateKey {
    prefix: String,
    ip: IpAddr,
    requests: u32,
    seconds: u64,
}
struct Counter {
    ends: Instant,
    count: u32,
}
struct RateState {
    entries: HashMap<RateKey, Counter>,
    last_prune: Instant,
}
impl Default for RateState {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            last_prune: Instant::now(),
        }
    }
}
#[derive(Default)]
pub(crate) struct RuntimePolicy {
    active: Arc<AtomicUsize>,
    rates: Mutex<RateState>,
}
pub(crate) struct Permit(Arc<AtomicUsize>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}
struct HeldBody {
    body: Body,
    _permit: Permit,
}
impl HttpBody for HeldBody {
    type Data = Bytes;
    type Error = axum::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}
pub(crate) fn hold_response(mut response: Response, permit: Option<Permit>) -> Response {
    if let Some(permit) = permit
        && !response.body().is_end_stream()
    {
        let body = std::mem::take(response.body_mut());
        *response.body_mut() = Body::new(HeldBody {
            body,
            _permit: permit,
        });
    }
    response
}
pub(crate) struct Admission {
    pub timeout: Option<Duration>,
    pub permit: Option<Permit>,
    pub client: ClientInfo,
    rate_prefix: Option<String>,
    body_limit: Option<usize>,
}
impl RuntimePolicy {
    fn admit(&self, limit: usize) -> Option<Permit> {
        self.active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < limit).then_some(active + 1)
            })
            .ok()?;
        Some(Permit(self.active.clone()))
    }
    fn rate(
        &self,
        config: &RateConfig,
        path: &str,
        client: ClientInfo,
        already: Option<&str>,
    ) -> Result<Option<String>, Response> {
        let Some((prefix, rule)) = matched_prefix(&config.routes, path) else {
            return Ok(None);
        };
        if already == Some(prefix) {
            return Ok(Some(prefix.to_owned()));
        }
        let ip = client
            .client_ip()
            .ok_or_else(|| bad(StatusCode::BAD_REQUEST))?;
        let key = RateKey {
            prefix: prefix.to_owned(),
            ip,
            requests: rule.requests,
            seconds: rule.window_seconds,
        };
        let now = Instant::now();
        let mut state = self.rates.lock().expect("rate limit lock");
        if now.duration_since(state.last_prune) >= Duration::from_secs(1) {
            state.entries.retain(|_, counter| counter.ends > now);
            state.last_prune = now;
        }
        if let Some(counter) = state.entries.get_mut(&key) {
            if counter.ends <= now {
                *counter = Counter {
                    ends: now + Duration::from_secs(rule.window_seconds),
                    count: 0,
                };
            }
            if counter.count >= rule.requests {
                let remaining = counter.ends.saturating_duration_since(now);
                return Err(retry(
                    StatusCode::TOO_MANY_REQUESTS,
                    remaining.as_secs().saturating_add(1),
                ));
            }
            counter.count += 1;
        } else {
            if state.entries.len() >= config.max_keys {
                return Err(retry(StatusCode::TOO_MANY_REQUESTS, 1));
            }
            state.entries.insert(
                key,
                Counter {
                    ends: now + Duration::from_secs(rule.window_seconds),
                    count: 1,
                },
            );
        }
        Ok(Some(prefix.to_owned()))
    }
    pub(crate) fn prepare(
        &self,
        config: &super::SecurityConfig,
        allowed_hosts: &[Authority],
        request: &mut Request,
    ) -> Result<Admission, Response> {
        if config.requests.enabled {
            let limits = &config.requests;
            if request
                .uri()
                .path_and_query()
                .is_some_and(|v| v.as_str().len() > limits.max_uri_bytes)
            {
                return Err(bad(StatusCode::URI_TOO_LONG));
            }
            let count = request.headers().iter().count();
            let size = request.headers().iter().fold(0usize, |sum, (name, value)| {
                sum.saturating_add(name.as_str().len() + value.as_bytes().len() + 4)
            });
            if count > limits.max_headers || size > limits.max_header_bytes {
                return Err(bad(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE));
            }
        }
        let client = inspect(allowed_hosts, config, request).map_err(bad)?;
        request.extensions_mut().insert(client);
        let mut admission = Admission {
            timeout: None,
            permit: None,
            client,
            rate_prefix: None,
            body_limit: None,
        };
        if !config.requests.enabled && config.rate_limit.routes.is_empty() {
            return Ok(admission);
        }
        let path = normalized_path(request.uri()).map_err(bad)?;
        let route_limits = config
            .requests
            .enabled
            .then(|| config.requests.limits(&path));
        admission.rate_prefix = self.rate(&config.rate_limit, &path, client, None)?;
        if let Some((body, timeout)) = route_limits {
            let limits = &config.requests;
            limit_body(request, body)?;
            admission.timeout = Some(timeout);
            admission.body_limit = Some(body);
            admission.permit = Some(
                self.admit(limits.max_concurrent)
                    .ok_or_else(|| retry(StatusCode::SERVICE_UNAVAILABLE, 1))?,
            );
        }
        Ok(admission)
    }
    pub(crate) fn rewrite(
        &self,
        config: &super::SecurityConfig,
        request: &mut Request,
        target: &Uri,
        admission: &Admission,
    ) -> Result<Option<Duration>, Response> {
        if !config.requests.enabled && config.rate_limit.routes.is_empty() {
            return Ok(None);
        }
        let path = normalized_path(target).map_err(bad)?;
        self.rate(
            &config.rate_limit,
            &path,
            admission.client,
            admission.rate_prefix.as_deref(),
        )?;
        if config.requests.enabled {
            let (body, timeout) = config.requests.limits(&path);
            limit_body(request, body.min(admission.body_limit.unwrap_or(body)))?;
            Ok(Some(timeout))
        } else {
            Ok(None)
        }
    }
}
fn limit_body(request: &mut Request, bytes: usize) -> Result<(), Response> {
    let length = single_header(request.headers(), "content-length")
        .map_err(bad)?
        .map(|value| {
            value
                .parse::<usize>()
                .map_err(|_| bad(StatusCode::BAD_REQUEST))
        })
        .transpose()?;
    if length.is_some_and(|length| length > bytes)
        || request.body().size_hint().lower() > bytes as u64
    {
        return Err(bad(StatusCode::PAYLOAD_TOO_LARGE));
    }
    DefaultBodyLimit::max(bytes).apply(request);
    if !request.body().is_end_stream() {
        let body = std::mem::take(request.body_mut());
        *request.body_mut() = Body::new(http_body_util::Limited::new(body, bytes));
    }
    Ok(())
}
