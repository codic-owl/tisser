use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{ConnectInfo, Extension},
    http::{HeaderMap, Method, Request, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use std::{fs, net::SocketAddr, path::Path, time::Duration};
use tisser::{
    build::{BuildMode, Builder},
    env::SecretString,
    security::{ClientInfo, Cookie, Cookies, Csrf, RequestId, cookies::SameSite},
    server,
};
use tower::ServiceExt;

fn write(root: &Path, name: &str, value: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, value).unwrap();
}
fn setup(config: &str) -> (tempfile::TempDir, Builder) {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "tisser.toml", config);
    write(tmp.path(), "app/page.html", "Hello");
    let builder = Builder::new(tmp.path());
    builder.build(BuildMode::Incremental).unwrap();
    (tmp, builder)
}
fn request(method: Method, path: &str, peer: &str, body: Body) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .body(body)
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    request
}
async fn send(router: &Router, request: Request<Body>) -> Response {
    router.clone().oneshot(request).await.unwrap()
}
async fn read(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}
fn req(path: &str) -> Request<Body> {
    request(Method::GET, path, "198.51.100.1:2000", Body::empty())
}
#[test]
fn request_cookie_lookup_across_headers() {
    let mut headers = HeaderMap::new();
    assert!(
        Cookies::from_headers(&headers)
            .unwrap()
            .get("absent")
            .unwrap()
            .is_none()
    );
    headers.append(
        header::COOKIE,
        "session=abc=123; Theme=dark; empty=; legacy=100%; quoted=\"a=b\""
            .parse()
            .unwrap(),
    );
    headers.append(
        header::COOKIE,
        "theme=light; session=duplicate; other+name=a+b"
            .parse()
            .unwrap(),
    );
    let cookies = Cookies::from_headers(&headers).unwrap();
    assert!(cookies.get("session").is_err());
    assert!(cookies.get_raw("session").is_err());
    assert_eq!(cookies.get_raw("Theme").unwrap(), Some("dark"));
    assert_eq!(cookies.get_raw("theme").unwrap(), Some("light"));
    assert_eq!(cookies.get_raw("empty").unwrap(), Some(""));
    assert_eq!(cookies.get_raw("legacy").unwrap(), Some("100%"));
    assert!(cookies.get("legacy").is_err());
    assert_eq!(cookies.get_raw("quoted").unwrap(), Some("\"a=b\""));
    assert_eq!(cookies.get("other+name").unwrap().as_deref(), Some("a+b"));
    assert!(cookies.get_raw("missing").unwrap().is_none());
    headers.remove(header::COOKIE);
    headers.insert(
        header::COOKIE,
        "session=abc=123; session=abc=123".parse().unwrap(),
    );
    assert!(
        Cookies::from_headers(&headers)
            .unwrap()
            .get_raw("session")
            .is_err()
    );
    headers.insert(header::COOKIE, "session=abc=123".parse().unwrap());
    assert_eq!(
        Cookies::from_headers(&headers)
            .unwrap()
            .get_raw("session")
            .unwrap(),
        Some("abc=123")
    );
}

#[test]
fn cookie_round_trip_and_scoped_deletion() {
    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Preferences {
        theme: String,
        dismissed: bool,
    }
    let preferences = Preferences {
        theme: "café; +%\"".into(),
        dismissed: true,
    };
    assert_eq!(
        Cookie::json("theme", "dark").unwrap().header().unwrap(),
        "theme=%22dark%22; Path=/; Secure; SameSite=Lax; HttpOnly"
    );
    let mut response = HeaderMap::new();
    Cookie::json("preferences", &preferences)
        .unwrap()
        .path("/library")
        .unwrap()
        .max_age(31_536_000)
        .append(&mut response)
        .unwrap();
    let value = "café% ,\\; \"";
    Cookie::new("value", value)
        .unwrap()
        .append(&mut response)
        .unwrap();
    let mut request = HeaderMap::new();
    for header in response.get_all(header::SET_COOKIE) {
        let first_pair = header.to_str().unwrap().split(';').next().unwrap();
        request.append(header::COOKIE, first_pair.parse().unwrap());
    }
    assert_eq!(response.get_all(header::SET_COOKIE).iter().count(), 2);
    let cookies = Cookies::from_headers(&request).unwrap();
    assert_eq!(
        cookies.get_json::<Preferences>("preferences").unwrap(),
        Some(preferences)
    );
    assert_eq!(cookies.get("value").unwrap().as_deref(), Some(value));
    assert!(cookies.get_json::<bool>("preferences").is_err());
    assert_eq!(cookies.get_json::<bool>("missing").unwrap(), None);
    let header = response
        .get_all(header::SET_COOKIE)
        .iter()
        .next()
        .unwrap()
        .to_str()
        .unwrap();
    assert!(header.ends_with("; Path=/library; Secure; SameSite=Lax; HttpOnly; Max-Age=31536000"));
    let expired = Cookie::delete("preferences")
        .unwrap()
        .path("/library")
        .unwrap()
        .header()
        .unwrap();
    assert_eq!(
        expired,
        "preferences=; Path=/library; Secure; SameSite=Lax; HttpOnly; Max-Age=0"
    );
    assert_eq!(
        Cookie::delete("__Host-session").unwrap().header().unwrap(),
        "__Host-session=; Path=/; Secure; SameSite=Lax; HttpOnly; Max-Age=0"
    );
}

#[test]
fn cookie_rejects_invalid_input_and_prefix_overrides() {
    let mut headers = HeaderMap::new();
    for invalid in [
        "missing-equals",
        "=empty-name",
        "bad name=x",
        "a=bad value",
        "a=\"unclosed",
        "a=bad,comma",
        "a=bad\\slash",
        "a=\"bad;value\"",
    ] {
        headers.insert(header::COOKIE, invalid.parse().unwrap());
        assert!(Cookies::from_headers(&headers).is_err(), "{invalid}");
    }
    headers.insert(
        header::COOKIE,
        axum::http::HeaderValue::from_bytes(b"a=\xff").unwrap(),
    );
    assert!(Cookies::from_headers(&headers).is_err());
    for invalid in ["%", "%2", "%XZ", "%FF", "%00", "%0D%0A", "%C2%85"] {
        headers.insert(header::COOKIE, format!("a={invalid}").parse().unwrap());
        let cookies = Cookies::from_headers(&headers).unwrap();
        assert!(cookies.get("a").is_err(), "{invalid}");
        assert_eq!(cookies.get_raw("a").unwrap(), Some(invalid));
    }
    for invalid in [
        "",
        "relative",
        "/x; Domain=example.com",
        "/x\r\n",
        "/x y",
        "/café",
    ] {
        assert!(
            Cookie::new("a", "x").unwrap().path(invalid).is_err(),
            "{invalid}"
        );
    }
    let longest_path = format!("/{}", "x".repeat(1023));
    assert!(
        Cookie::new("a", "x")
            .unwrap()
            .path(&longest_path)
            .unwrap()
            .header()
            .is_ok()
    );
    assert!(
        Cookie::new("a", "x")
            .unwrap()
            .path(format!("{longest_path}x"))
            .is_err()
    );
    assert!(
        Cookie::new("a", "x".repeat(3072))
            .unwrap()
            .path(longest_path)
            .unwrap()
            .header()
            .is_err()
    );
    for name in ["__Host-session", "__hOsT-session", "__Host-Http-session"] {
        assert!(
            Cookie::new(name, "x")
                .unwrap()
                .path("/library")
                .unwrap()
                .header()
                .is_err()
        );
    }
    for name in ["__Http-session", "__hTtP-session", "__hOsT-hTtP-session"] {
        assert!(
            Cookie::new(name, "x")
                .unwrap()
                .js_readable()
                .header()
                .is_err()
        );
    }
}

#[test]
fn typed_secrets_cookies_and_session_bound_csrf() {
    let secret = SecretString::new("a sample test secret, at least 32 bytes");
    assert_eq!(format!("{secret:?}"), "SecretString([REDACTED])");
    assert!(secret.expose_secret().starts_with("a sample"));
    let cookie = Cookie::new("__Host-session", "value=with;spaces")
        .unwrap()
        .header()
        .unwrap();
    let cookie = cookie.to_str().unwrap();
    for attr in ["Secure", "HttpOnly", "SameSite=Lax", "Path=/"] {
        assert!(cookie.contains(attr), "{cookie}");
    }
    assert!(!cookie.contains("Domain="));
    assert!(cookie.contains("value=with%3Bspaces"));
    let encoded = Cookie::new("value", "café% ,\\").unwrap().header().unwrap();
    assert!(encoded.to_str().unwrap().contains("caf%C3%A9%25%20%2C%5C"));
    assert!(Cookie::new("bad name", "x").is_err());
    assert!(Cookie::new("safe", "bad\r\nvalue").is_err());
    let strict = Cookie::new("preference", "v")
        .unwrap()
        .same_site(SameSite::Strict)
        .js_readable()
        .max_age(0)
        .header()
        .unwrap();
    let strict = strict.to_str().unwrap();
    assert!(
        strict.contains("SameSite=Strict")
            && strict.contains("Max-Age=0")
            && !strict.contains("HttpOnly")
    );
    assert!(
        Cookie::new("__Host-Http-session", "x")
            .unwrap()
            .js_readable()
            .header()
            .is_err()
    );
    let cross = Cookie::new("cross", "v")
        .unwrap()
        .same_site(SameSite::None)
        .header()
        .unwrap();
    assert!(cross.to_str().unwrap().contains("SameSite=None"));
    let csrf = Csrf::new(&secret).unwrap();
    let token = csrf.issue("session-1").unwrap();
    assert_ne!(token, csrf.issue("session-1").unwrap());
    assert!(csrf.verify("session-1", &token));
    assert!(!csrf.verify("session-2", &token));
    assert!(!csrf.verify("", &token));
    assert!(!csrf.verify("session-1", "malformed"));
    let mut headers = HeaderMap::new();
    assert!(!csrf.verify_header("session-1", &headers));
    headers.insert("x-csrf-token", token.parse().unwrap());
    assert!(csrf.verify_header("session-1", &headers));
    headers.append("x-csrf-token", token.parse().unwrap());
    assert!(!csrf.verify_header("session-1", &headers));
    assert!(Csrf::new(&SecretString::new("short")).is_err());
}

// A small ordinary streamed request with no pre-declared length.
struct Chunked(Option<Bytes>);
impl http_body::Body for Chunked {
    type Data = Bytes;
    type Error = std::convert::Infallible;
    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        std::task::Poll::Ready(self.0.take().map(|bytes| Ok(http_body::Frame::data(bytes))))
    }
}
#[tokio::test]
async fn native_request_limits_hold_during_response_and_allow_route_overrides() {
    let (_tmp, builder) = setup(
        r#"
[security]
enabled=true
[security.requests]
enabled=true
max_body_bytes=8
max_header_bytes=1024
max_headers=8
max_uri_bytes=256
timeout_seconds=1
max_concurrent=1
[security.requests.routes."/api/upload"]
max_body_bytes=64
timeout_seconds=2
"#,
    );
    let router = server::with_site(
        Router::new()
            .route("/api/form", post(|body: Bytes| async move { body }))
            .route("/api/upload", post(|body: Bytes| async move { body }))
            .route(
                "/api/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    "slow"
                }),
            ),
        builder,
    );
    let oversized = request(
        Method::POST,
        "/api/form",
        "198.51.100.1:2000",
        Body::from("0123456789"),
    );
    assert_eq!(
        send(&router, oversized).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let streamed = request(
        Method::POST,
        "/api/form",
        "198.51.100.1:2000",
        Body::new(Chunked(Some(Bytes::from_static(b"0123456789")))),
    );
    assert_eq!(
        send(&router, streamed).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let upload = request(
        Method::POST,
        "/api/upload",
        "198.51.100.1:2000",
        Body::from("0123456789"),
    );
    assert_eq!(read(send(&router, upload).await).await, "0123456789");
    let mut headers = req("/");
    headers
        .headers_mut()
        .insert("x-example", "a".repeat(1024).parse().unwrap());
    assert_eq!(
        send(&router, headers).await.status(),
        StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE
    );
    assert_eq!(
        send(&router, req(&format!("/?q={}", "x".repeat(260))))
            .await
            .status(),
        StatusCode::URI_TOO_LONG
    );
    let held = send(&router, req("/")).await;
    assert_eq!(held.status(), StatusCode::OK);
    assert_eq!(
        send(&router, req("/")).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(held);
    assert_eq!(send(&router, req("/")).await.status(), StatusCode::OK);
    let timeout = send(&router, req("/api/slow")).await;
    assert_eq!(timeout.status(), StatusCode::GATEWAY_TIMEOUT);
    drop(timeout);
    assert_eq!(send(&router, req("/")).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn trusted_client_context_and_bounded_per_route_rate_limit() {
    let (_tmp, builder) = setup(
        r#"
[security]
enabled=true
allowed_hosts=["example.test"]
trusted_proxies=["192.0.2.0/24"]
[security.rate_limit]
max_keys=2
[security.rate_limit.routes."/api/limited"]
requests=2
window_seconds=1
"#,
    );
    let router = server::with_site(
        Router::new()
            .route(
                "/api/limited",
                get(
                    |Extension(client): Extension<ClientInfo>, headers: HeaderMap| async move {
                        assert!(!headers.contains_key("x-forwarded-for"));
                        format!("{} {}", client.client_ip().unwrap(), client.is_secure())
                    },
                ),
            )
            .route("/api/limited-other", get(|| async { "other" })),
        builder,
    );
    let via_proxy = |ip: &str| {
        let mut request = request(
            Method::GET,
            "/api/limited",
            "192.0.2.10:9000",
            Body::empty(),
        );
        request
            .headers_mut()
            .insert(header::HOST, "example.test".parse().unwrap());
        request.headers_mut().insert(
            "x-forwarded-for",
            format!("{ip}, 192.0.2.5").parse().unwrap(),
        );
        request
            .headers_mut()
            .insert("x-forwarded-proto", "https".parse().unwrap());
        request
    };
    assert_eq!(
        read(send(&router, via_proxy("198.51.100.1")).await).await,
        "198.51.100.1 true"
    );
    assert_eq!(
        send(&router, via_proxy("198.51.100.1")).await.status(),
        StatusCode::OK
    );
    let limited = send(&router, via_proxy("198.51.100.1")).await;
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(limited.headers().contains_key(header::RETRY_AFTER));
    let mut direct = request(
        Method::GET,
        "/api/limited",
        "198.51.100.2:2000",
        Body::empty(),
    );
    direct
        .headers_mut()
        .insert(header::HOST, "example.test:80".parse().unwrap());
    direct
        .headers_mut()
        .insert("x-forwarded-for", "198.51.100.3".parse().unwrap());
    direct
        .headers_mut()
        .insert("x-forwarded-proto", "https".parse().unwrap());
    assert_eq!(
        read(send(&router, direct).await).await,
        "198.51.100.2 false"
    );
    assert_eq!(
        send(&router, via_proxy("198.51.100.3")).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let mut other = req("/api/limited-other");
    other
        .headers_mut()
        .insert(header::HOST, "example.test".parse().unwrap());
    assert_eq!(read(send(&router, other).await).await, "other");
    let mut invalid = req("/");
    invalid
        .headers_mut()
        .insert(header::HOST, "other.test".parse().unwrap());
    assert_eq!(
        send(&router, invalid).await.status(),
        StatusCode::MISDIRECTED_REQUEST
    );
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(
        send(&router, via_proxy("198.51.100.3")).await.status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn api_cache_requires_explicit_public_opt_in_and_errors_are_redacted() {
    let (_tmp, builder) = setup("[security]\nenabled=true\nrequest_ids=true\n");
    let router = server::with_site(
        Router::new()
            .route(
                "/api/raw",
                get(|| async { ([(header::CACHE_CONTROL, "public, max-age=120")], "raw") }),
            )
            .route(
                "/api/public",
                get(|| async { tisser::api::public_cache("public", 120) }),
            )
            .route(
                "/api/fail",
                get(|Extension(id): Extension<RequestId>| async move {
                    assert!(!id.as_str().is_empty());
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "private application detail",
                    )
                }),
            )
            .route(
                "/cookie",
                get(|| async {
                    let mut response = "cookie".into_response();
                    Cookie::new("session", "test")
                        .unwrap()
                        .append(response.headers_mut())
                        .unwrap();
                    response
                }),
            ),
        builder,
    );
    assert_eq!(
        send(&router, req("/api/raw")).await.headers()[header::CACHE_CONTROL],
        "no-store"
    );
    assert_eq!(
        send(&router, req("/api/public")).await.headers()[header::CACHE_CONTROL],
        "public, max-age=120"
    );
    for identity in [header::COOKIE, header::AUTHORIZATION] {
        let mut request = req("/api/public");
        request
            .headers_mut()
            .insert(identity, "test".parse().unwrap());
        assert_eq!(
            send(&router, request).await.headers()[header::CACHE_CONTROL],
            "no-store"
        );
    }
    assert_eq!(
        send(&router, req("/cookie")).await.headers()[header::CACHE_CONTROL],
        "no-store"
    );
    let mut failed = req("/api/fail");
    failed
        .headers_mut()
        .insert("x-request-id", "caller-controlled-id".parse().unwrap());
    let error = send(&router, failed).await;
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error.headers()[header::CACHE_CONTROL], "no-store");
    assert_ne!(error.headers()["x-request-id"], "caller-controlled-id");
    assert_eq!(read(error).await, "Internal Server Error");
}

#[tokio::test]
async fn csp_hashes_are_literal_and_published_with_the_matching_site() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use sha2::{Digest, Sha256};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let code = "document.body.dataset.approved = 'yes';";
    let hash = format!(
        "'sha256-{}'",
        STANDARD.encode(Sha256::digest(code.as_bytes()))
    );
    write(
        root,
        "tisser.toml",
        "[security]\nenabled=true\nexport_headers=true\n",
    );
    write(
        root,
        "app/page.html",
        &format!(
            "<body><script data-tisser-csp=\"hash\">{code}</script><script>unmarked()</script></body>"
        ),
    );
    let builder = Builder::new(root);
    builder.build(BuildMode::Incremental).unwrap();
    let headers = fs::read_to_string(root.join("dist/_headers")).unwrap();
    assert!(headers.contains(&hash), "{headers}");
    let reload = Builder::new(root);
    reload.load_runtime().unwrap();
    let router = server::with_site(Router::new(), reload);
    let response = send(&router, req("/")).await;
    assert!(
        response.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains(&hash)
    );
    let original = fs::read_to_string(root.join("dist/index.html")).unwrap();
    write(
        root,
        "app/page.html",
        "<script data-tisser-csp='hash'>{{ data.script }}</script>",
    );
    assert!(builder.build(BuildMode::Incremental).is_err());
    assert_eq!(
        fs::read_to_string(root.join("dist/index.html")).unwrap(),
        original
    );
    assert!(Builder::new(root).load_runtime().is_err());
}

#[tokio::test]
async fn rewrites_and_guards_keep_security_policy() {
    use tisser::{guard, middleware};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(
        root,
        "tisser.toml",
        "[security]\nenabled=true\n[security.rate_limit.routes.\"/target\"]\nrequests=1\nwindow_seconds=60\n",
    );
    write(root, "app/page.html", "root");
    write(root, "app/target/page.html", "target");
    write(root, "app/api/member/guard.rs", "// registered by fixture");
    write(root, "app/api/member/route.rs", "// fixture");
    let builder = Builder::new(root)
        .with_route_guard("api/member", |_| async { guard::Decision::Allow })
        .with_request_middleware(|request| async move {
            if request.path() == "/alias/" {
                middleware::Decision::rewrite("/target/").unwrap()
            } else {
                middleware::Decision::Continue
            }
        });
    builder.build(BuildMode::Incremental).unwrap();
    let router = Router::new().route(
        "/api/member",
        builder.guard_api(
            "api/member",
            get(|| async { tisser::api::public_cache("member", 60) }),
        ),
    );
    let router = server::with_site(router, builder);
    let guarded = send(&router, req("/api/member")).await;
    assert_eq!(guarded.status(), StatusCode::OK);
    assert_eq!(guarded.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(send(&router, req("/alias/")).await.status(), StatusCode::OK);
    assert_eq!(
        send(&router, req("/target/")).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
}
