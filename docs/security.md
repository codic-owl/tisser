# Secure defaults and optional controls

Tisser provides origin-server safeguards, not authentication, session storage,
an authorization system, a WAF or a distributed rate limiter. Keep application
access rules in guards and explicit API handlers. Start with the normal scaffold;
turn on deployment-specific policies when you know the relevant hosts and routes.

## Native request policy

New projects enable browser headers and native request budgets. Existing
projects can add the following. Configure trusted hosts for a known deployment;
leave the allowlist empty for local development or unknown host names.

```toml
[security]
enabled = true
# hsts = true # after HTTPS is established
allowed_hosts = ["shop.example"] # exact host, case insensitive; optional :port
# Only include the actual reverse proxies you operate, if any:
trusted_proxies = ["192.0.2.10/32"]
request_ids = true # also correlate successful responses

[security.requests]
enabled = true
max_body_bytes = 2097152
max_header_bytes = 32768
max_headers = 100
max_uri_bytes = 8192
timeout_seconds = 30
max_concurrent = 256

[security.requests.routes."/api/upload"]
max_body_bytes = 16777216
timeout_seconds = 120
```

The displayed budgets are the defaults when request limits are enabled. A
longest matching path prefix (whole segments) overrides body size and handler
timeout. The middleware bounds admitted request bodies, including streamed bodies,
and concurrent responses. Excess requests receive 503; oversized requests
receive 413 (body), 431 (headers) or 414 (URI); a dispatch deadline returns 504.
An override cannot relax the limits of an original URL after a middleware rewrite.
These are application-level budgets: the HTTP parser and edge still own connection,
header-read, transfer and TLS timeouts. A dispatch deadline does not stop already
running synchronous work or spawned application tasks. Set your own streaming and
background-work budgets. Async page providers have an independent
`[routing] provider_timeout_seconds = 30` deadline, including ISR work that
continues after an HTTP caller disconnects. Shared async data-cache loaders
default to 30 seconds; configure `Cache::new_with_timeout(limits, seconds)`.
Already running synchronous/blocking work still needs application-owned deadlines.

Without trusted proxies the client identity is the transport peer. For trusted
peers, Tisser reads a single X-Forwarded-For chain from right to left, discards
trusted hops, and uses the first untrusted IP (or the leftmost IP if all hops
are trusted). It accepts only a single http/https X-Forwarded-Proto value from
a trusted peer. Configure trusted proxies to append the actual client address
and overwrite the scheme; do not trust broad client networks. Missing forwarded
identity falls back to the direct peer. Forwarded identity headers are stripped
when security controls are enabled; use verified context:

```rust
use tisser::axum::extract::Extension;
use tisser::security::ClientInfo;

async fn client(Extension(info): Extension<ClientInfo>) -> String {
    format!("{:?}", info.client_ip())
}
```

Middleware and guards use `request.client_info()`. Custom servers must supply
Axum `ConnectInfo<SocketAddr>` (the native Tisser server does so automatically).
Native Tisser transport is HTTP; secure deployment normally terminates TLS
at the reverse proxy. An exact allowed hostname without port permits any port;
include the port if that distinction matters.

## Basic rate limiting (optional)

```toml
[security.rate_limit]
max_keys = 4096

[security.rate_limit.routes."/api/contact"]
requests = 5
window_seconds = 60

[security.rate_limit.routes."/api/search"]
requests = 60
window_seconds = 60
```

Each matching route prefix has a fixed window per verified client IP. Matching
is by whole path segments; the longest prefix wins. All methods share a quota.
No configured rules means no rate limiting. A request over quota receives
429 Too Many Requests with `Retry-After`. Counters expire, and a bounded table
fails closed for new keys when full. Missing verified client identity is
rejected for a limited route. Local middleware rewrites also respect the
destination limit.

This is useful for low-volume public forms, expensive searches and simple
single-process deployments. It is in-memory, resets on restart, has no external
dependency, and deliberately has no user-account/session abstraction. NAT
clients share quotas and multiple instances each have their own budget. Large
distributed traffic, bot protection and a globally consistent quota belong at
an edge or shared service. Pick limits suited to the endpoint; do not rate
limit every static asset by default.

## API cache and errors

In `server::with_site` or `server::with_static_files`, responses under `/api`
default to `Cache-Control: no-store`. To deliberately expose a public GET/HEAD
response that is independent of the caller:

```rust
async fn catalog() -> tisser::axum::response::Response {
    tisser::api::public_cache("public catalog", 60)
}
```

Cookie/Authorization-bearing requests, responses with Set-Cookie, non-200
responses, non-GET/HEAD methods, guards and rewrites cannot opt in through this
helper. Responses with Vary: Cookie, Authorization or * remain no-store.
Check your own application semantics: the helper cannot infer whether data is
public or depends on other credentials. Set-Cookie always forces no-store,
including outside the API namespace.

With `security.enabled`, native 5xx responses use a generic body by default,
preserving framework-authored route error templates. They carry a server-generated
X-Request-ID and no-store; use the ID to correlate safe diagnostics. The optional
`request_ids = true` additionally gives handlers a typed `Extension<RequestId>`
and adds IDs to normal responses. Set `detailed_errors = true` deliberately
only in a controlled development environment. App-owned logs, raw response
headers and 4xx validation bodies remain your responsibility.

## Cookies and CSRF

Construct cookies without assembling headers manually:

```rust
use tisser::security::{Cookie, Cookies};
Cookie::new("__Host-session", session_id)?.append(response.headers_mut())?;

let cookies = Cookies::from_headers(&request_headers)?;
let session_id = cookies.get("__Host-session")?;
let theme = cookies.get("theme")?;
```

Cookies are Secure, HttpOnly, SameSite=Lax, host-only and Path=/ by default.
`Cookies::from_headers` reads every Cookie request header. Names are
case-sensitive, missing cookies return `None`, and duplicate names produce an
error on lookup. Malformed headers produce a parsing error. Use `get` to decode
percent-encoded UTF-8 values issued by `Cookie::new`, or `get_raw` to retrieve
an opaque token or a value using a different encoding convention. Treat all
request cookie values as untrusted input.
Lax allows ordinary cross-site top-level safe navigation without allowing
cross-site POST form credentials in the usual case. Do not mutate on GET.
Select SameSite::Strict for stricter flows, or deliberately select SameSite::None
when a cross-site use case requires it (Secure remains mandatory). Use
`js_readable()` only for non-secret cookies that browser JavaScript must read.
`max_age` specifies the lifetime in seconds. Secure cookies require HTTPS apart
from browser localhost exceptions.

Store typed preferences using JSON and scope them to a URL path of at most
1,024 bytes. Browsers may ignore longer paths and choose their default path.
The same path must be supplied when deleting a scoped cookie.

```rust
Cookie::json("dismissed", &true)?
    .path("/library")?
    .max_age(31_536_000)
    .append(response.headers_mut())?;

let dismissed = cookies.get_json::<bool>("dismissed")?.unwrap_or(false);

Cookie::delete("dismissed")?
    .path("/library")?
    .append(response.headers_mut())?;
```

`Cookie::delete` sets `Max-Age=0`. Cookies with a `__Host-` prefix require
`Path=/`, and `__Http-` and `__Host-Http-` prefixes require HttpOnly.
JSON values use ordinary client-controlled cookies. Applications are responsible
for authorization, session validation and any signing or encryption.

Use `api::protect_forms` for exact, configured Origin checks and body bounds
on browser mutations. For application-bound CSRF tokens, supply a high-entropy
server secret of at least 32 bytes and a stable, unpredictable session binding:

```rust
let env = builder.backend_env()?;
let csrf = tisser::security::Csrf::new(&env.require_secret("CSRF_SECRET")?)?;
let token = csrf.issue(&session_id)?;
// On mutation, after resolving the application's session:
if !csrf.verify(&session_id, &submitted_token) {
    // Return 403 Forbidden before any mutation.
}
```

Issue tokens only in authorized, uncached request-time responses. Include the
token in a hidden form field or the X-CSRF-Token request header (for the latter,
use `csrf.verify_header(&session_id, &headers)`). Tokens expire after two hours
by default; `lifetime(seconds)` can change this. Rotate the binding on session
changes. CSRF does not authenticate or authorize the caller. Do not put tokens
in static or shared ISR HTML, URLs, logs or public JavaScript configuration.

## Private environment types

Only explicitly declared PUBLIC_ values can reach `public_env` in templates or
`import.meta.env` in compiled browser code. Undeclared/private accesses fail
the build, and private environment files cannot be served from the public tree.

```rust
let url = builder.backend_env()?.require_secret("DATABASE_URL")?;
let connection_string = url.expose_secret(); // deliberate server-only use
```

`SecretString` has redacted Debug and no Display, Serialize, Deref or implicit
template conversion. This prevents accidentally serializing a typed secret
into page data. Use `get_secret` / `require_secret` for new code; existing
raw `get` / `require` remain for compatibility. Once your Rust code deliberately
extracts the string, Tisser cannot infer its sensitivity: do not forward it
to templates, JSON, public files, errors or logs.

## CSP hashes for small literal inline scripts

Prefer external same-origin scripts. If a small inline script is necessary,
approve its exact literal application-authored content:

```html
<script data-tisser-csp="hash">
  document.documentElement.classList.add("js");
</script>
```

With security headers enabled, Tisser hashes only marked literal scripts from
app templates at build time, adds SHA-256 sources to the script CSP directives,
and validates marked rendered content against those approvals. An interpolated
script body, external src or nonce on a marked script is rejected. No rendered
user/database value is hashed automatically. Changing approved source requires
a new publication. CSP checks the exact script content, not a script's quality:
review the code as usual.

Native serving attaches the matching CSP. For static export, enable
`security.export_headers = true` and apply the emitted `dist/_headers` policy
on your host. The static Docker Nginx scaffold uses `tiss nginx-headers` after the build
to generate the matching header include outside the web root. If configuring
your own Nginx server, include the exported directives. Values containing
dollar-variable syntax cannot be exported to Nginx. Don't enable unsafe-inline just to make a script work.

See [deployment](deployment.md), [backend](backend.md), and the
[agent reference](agents.md) for the remaining framework contracts.
