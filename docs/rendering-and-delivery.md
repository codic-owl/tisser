# Runtime data, progressive rendering and delivery

[Home](../README.md) · [Backend](backend.md) · [Deployment](deployment.md) · [Agent reference](agents.md)

All features are opt-in. Static HTML remains the default. No Server Actions or
implicit remotely callable Rust functions are introduced.

## Request-time data next to the route

A compiled native app using `tisser_codegen::app::generate()` and `tisser::app!(builder)`
can place one `data.rs` in an HTML route directory:

```rust
// app/shop/[slug]/data.rs
use tisser::{data::Context, serde_json::{Value, json}};

pub async fn data(ctx: Context) -> anyhow::Result<Option<Value>> {
    let slug = ctx.params["slug"].as_str().unwrap_or_default();
    match ctx.endpoint.as_str() {
        "fragment.stock.html" => Ok(Some(json!({"stock": 12, "slug": slug}))),
        _ => Ok(Some(json!({"name": slug}))),
    }
}
```

A synchronous `pub fn data` with the same return type also works. Returning
`None` means not found. Registration overrides the legacy global runtime
provider for that physical route, not `params.rs` or static collections.
Explicit `Builder::with_runtime_route_data` and
`with_runtime_route_data_async` accept capturing closures.

`Context.pattern` is the physical route, `endpoint` is its template filename,
`params` holds parsed URL parameters, `cache` is an explicit shared data cache,
and `request` is an optional request head (method, URI, headers). The request
is available during uncached server rendering but **always absent for ISR**,
including cache-bypass requests and background regeneration. Requestless
renderer calls also receive None. Guards execute before providers. Do not
use the shared cache for personalized data. Use rendering directives to
choose the execution mode; a data.rs alone doesn't turn a static page into SSR.

## Named fragments and progressive shells

```text
app/shop/[slug]/
  page.html
  params.rs
  data.rs
  fragment.stock.html
  fragment.stock.loading.html
  fragment.stock.error.html
  fragment.reviews.html
  fragment.reviews.test.json
```

Every `fragment.NAME.html` has its own rendering directive and is served
without layouts at `/shop/tea/fragment.NAME.html`. The old
`fragment.html` convention remains available. Names are simple ASCII
letters, digits, underscores or hyphens. Fragments inherit route guards
and parameters exactly like pages; static fragments share static records.
Use `fragment.NAME.test.json` for server/ISR fixtures.

```html
{# use static #}
<h1>{{ data.name }}</h1>
{{ defer_fragment("stock") }}
{{ defer_fragment("reviews") }}
```

Tisser emits the prebuilt shell and loading UI, then a small same-origin
browser script fetches the deferred fragments and inserts their HTML
independently. It does not evaluate embedded scripts. If HTMX is already
loaded, it processes inserted markup. Use ordinary links or other no-JS
fallbacks where needed. A named fragment's body edits do not invalidate
the shell merely because it references the endpoint. Its loading/error
fallback edits do. The browser loads at most four deferred fragments concurrently, with an
8 MiB response limit and a 30-second deadline per request. Removed outlets
cancel their in-flight requests. Fragments are trusted application HTML, not
sanitized user markup. This is progressive partial rendering through separate
ordinary HTTP requests, not a single React-style streaming response. The
same URLs can be loaded explicitly with HTMX instead.

A `fragment.NAME.loading.html` or nearest ancestor `loading.html` supplies
loading markup. Corresponding `fragment.NAME.error.html` or nearest
`error.html` supplies a client fallback on failed requests. These placeholders
use shell data, not request-time data. Reserve layout space in their markup.
HTTP fragments may return independently rendered scoped error or not-found
templates. As with ordinary fragments, don't expose private information in
a public shell's fallback markup.

Native HTML requests also support nearest applicable `not-found.html` and
`error.html`, keeping 404/500 status, a generic `data.title` and `data.status`
rather than raw exceptions. Fallback rendering shares the configured runtime concurrency budget; when busy, the original HTTP status is returned with a minimal body. For fragments the specific
`fragment.NAME.not-found.html` / `fragment.NAME.error.html` is preferred.
Unmatched public paths never render guarded fallback templates. The existing
root static `not-found.html` export remains available on static hosting;
nested runtime fallbacks need the native server. Build errors still fail
atomically, rather than silently publishing error pages.

## Shared data cache

Cache explicit operations independently of HTML ISR. For example, within
an async data provider:

```rust
use tisser::data::Policy;

let price: u64 = ctx.cache.get_or_load_shared(
    "product-price",
    &ctx.params["slug"],
    Policy::ttl(60).tag("products"),
    || async { Ok(1200u64) }, // Replace with an app-owned public-data query.
).await?;
```

The typed result must implement serde Serialize and DeserializeOwned; keys
contain the operation, argument values, result type and policy. Different
operations should use different names. The loader runs once on a concurrent
miss, errors are not stored, and expiry is blocking on the next request.
The cache is bounded by entries, serialized bytes, entry size and concurrent
loaders. Use `data::Cache::new(data::Limits { ... })` and
`Builder::with_data_cache(cache)` to configure limits, or obtain the default
handle via `builder.data_cache()`. The cache is process-local and not a
distributed database. It is not automatically attached to database queries.

For mutations, `builder.invalidate_data_tag("products")` invalidates both
data and HTML ISR entries explicitly tagged `products`; use
`cache.invalidate_tag` for data-only invalidation. A loader already in flight
cannot repopulate an invalidated generation. Tags must be configured on the
affected ISR routes as well. Keep request-specific and secret data out of
`get_or_load_shared`, even behind a guard.

## Explicit local rewrites

A native middleware can return `tisser::middleware::Decision` rather than
the older compatible `Option<Response>`:

```rust
use tisser::middleware::{Decision, Request};

pub async fn middleware(request: Request) -> Decision {
    if request.path() == "/catalog/" {
        Decision::rewrite("/shop/").expect("constant local route")
    } else {
        Decision::Continue
    }
}
```

This serves the destination without an initial browser redirect, by
redispatching once within the local router. Supply a canonical path; a
destination's own redirect is still respected. Use root-relative links, resource URLs and form actions when exposing a route through an alias, since browser-relative URLs resolve against the alias. Only GET/HEAD HTML routes
are supported, not API routes, outbound URLs, or framework internals.
A guarded source cannot be rewritten away from its policy; destination
guards run before content access. Rewritten responses are no-store and
do not reuse URL-dependent HTTP validators. Rewrites need native serving;
static hosts need their own routing configuration.

## Explicit form and HTMX helpers

There are no Server Actions. Define HTTP methods explicitly in
`app/api/**/route.rs`. For browser form mutation routes,
`api::protect_forms(method_router, "https://your-origin.example", 64 * 1024)?`
requires the exact configured Origin on unsafe methods and applies a
buffered-extractor body limit. Origins are not inferred from Host headers.
This is optional CSRF defense-in-depth, not authentication; do not enable
mutations on GET/HEAD/OPTIONS. Native request budgets can additionally limit
streamed request bodies. For explicit session-bound CSRF tokens, secure
cookies, default API no-store and optional rate limiting, see
[secure defaults and controls](security.md).

`api::ValidatedForm<T>` uses Axum's Form extractor plus the app-owned
`api::ValidateForm` trait; malformed or invalid fields never enter the
handler. Return safe validation messages without secrets. Use
`htmx::redirect("/shop/")?` or `htmx::trigger(response, "updated", json!(...))?`
for explicit HTMX response headers. Ordinary HTML forms can use normal
HTTP redirects. Enforce authorization in guards and handlers.

## Optimize local fonts

```toml
[fonts.entries.body]
source = "fonts/Body-Regular.ttf" # relative to public/
family = "Body"
weight = 400
unicode_ranges = ["U+0000-00FF", "U+0100-017F"] # optional; choose coverage deliberately

[fonts.entries.body.fallback]
local = "Arial"
reference = "fonts/Arial-reference.ttf" # a matching, licensed local reference
```

The conversion tools are optional local build dependencies: install
`woff2_compress` for TTF/OTF conversion and `hb-subset` for Unicode subsetting.
Already optimized WOFF2 can be used directly without these tools. No
remote font requests, automatic downloads or global optimizer dependency.
The converter caches results outside dist by source, subset and tool revision.
The generated stylesheet uses font-display: swap, an exact-version font URL,
and optional x-height-derived size-adjust and vertical metrics for the
reference fallback. Use `font-family: "Body", "Body Fallback", sans-serif`.
Subsetting is explicit; do not discard characters a site needs, and ensure
the reference matches the actual local fallback. Install/licence fonts
appropriately. The original public file remains public.

In the common layout head use `{{ font("body") }}` to emit the generated
stylesheet and exact matching font preload. For offscreen/rare faces
use `{{ font("body", false) }}` to avoid an unnecessary preload. Multiple
entries can represent different weights. The existing `font_preload` helper
still works for ordinary authored fonts.

## Colocated metadata and social cards

With `[metadata] enabled = true`, place `opengraph-image.png`,
`twitter-image.png`, `favicon.ico` or `icon.png` in an app route folder.
PNG, JPEG, GIF, WebP and ICO files are supported. Add
`opengraph-image.alt.txt` for alternate text. File metadata inherits through
physical route folders; explicit metadata.json, row metadata and Rust
metadata hooks can override it. Files are published using content-addressed
URLs and are never exported from guarded scopes. Existing metadata.json
continues to work. Runtime native startup requires the matching publication
for newly discovered metadata files.

For public static pages, optionally provide `opengraph-image.rs` next to
page.html. Its `pub fn image(params: &Value, data: &Value) ->
anyhow::Result<tisser::social::Image>` returns a PNG and alt text, for example
`Ok(tisser::social::Image::png(rendered_png, "Product preview"))`. Use your
preferred image renderer; this convention doesn't require JavaScript.
Explicit registration uses `Builder::with_social_image(pattern, revision,
provider)`. Generation uses only the published static record and is cached
by its data, params, engine and generator revision; bump the revision if
external generator inputs change. It never runs in fixture-only builds.
Use ordinary Rust API routes for custom request-time image generation.

## Observability

```toml
[observability]
request_logs = true # one JSON object per response, stderr
server_timing = true # Server-Timing duration, until headers
tracing = true # structured tracing events for an app-owned subscriber
```

Defaults are all false. Logs include method, an available route pattern
(or a static/unmatched label), response status, elapsed time, recognized
cache state and whether a rewrite occurred. They intentionally omit raw
paths, query strings, headers, bodies and identity data. Use an application
tracing subscriber/exporter to connect to OpenTelemetry; Tisser doesn't
require a telemetry service. Existing `builder.isr_stats()`,
`builder.data_cache().stats()` and image cache statistics expose cache
capacity and activity. Server-Timing is optional because exposing timing
headers is a deployment choice.
