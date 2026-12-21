# Tisser reference for coding agents

Standalone framework usage reference, shipped with new Tisser projects.
Read the project's own instructions and configuration first. These are Tisser
conventions, not permission to deploy, use live services, overwrite work or
change unrelated parts of a project.

## 1. Identify the project

| File or directory | Meaning |
| --- | --- |
| `tisser.toml` | Runtime/build settings. Legacy `next-rust.toml` is read only when the current file is absent. |
| `app/` | Trusted templates, route data, optional Rust API source. Not served as a raw directory. |
| `public/` | Public assets. Every file here is intended for visitors. |
| `Cargo.toml` with `[package.metadata.tisser] backend = true` | Native application, with registered Rust data providers and Axum routes. |
| `styles/`, `frontend/` or configured source directories | Optional CSS and JS/TS compiler inputs; use the configured entries. |
| `dist/`, `.next-rust/` | Generated publication, caches and manifest. Never edit the generated output instead of source. |

Tisser is HTML-first. Avoid adding a client-side framework, package manager,
native backend or database unless the application needs it. All Cargo features require Rust 1.100+; generated native projects pin 1.100.1.
Native JS/TS compilation needs the optional `javascript` feature.
Keep the lean development/test Cargo profiles unless full debug info or
incremental compilation is specifically needed. Release profiles use ThinLTO,
one codegen unit and symbol stripping; retain checked overflow and unwinding.
The crate is `tisser`, the CLI is `tiss`.
It is not published to a registry yet; use a local source checkout or an
installed CLI built from that checkout.

## 2. Commands and reproducible creation

Use `tiss --site /path/to/project <command>` from anywhere, or run inside
the project. Inspect `tiss init --help` for the installed version.

```bash
tiss init my-site --yes --backend=false --htmx --scripts none --git=false --skip-install
```

For a native app replace `--backend=false` with
`--backend --orm none --framework-path /absolute/path/to/tisser`.
Available ORM starters are `none`, `sqlx`, `seaorm`, `diesel`.
Initialization only works in a new/empty directory. Use `--yes` and
`--skip-install` to avoid prompts and implicit dependency installation.

Agents can save a deterministic creation recipe, separate from runtime
configuration. For example, `starter.toml`:

```toml
name = "my-site"
starter = "blog"
backend = false
htmx = true
scripts = "none"
orm = "none"
package_manager = "none"
git = false
agents = true
skip_install = true
```

Run `tiss init --yes --config starter.toml`. Explicit CLI flags override
recipe values. Never run init over an existing project.

| Command | Behavior |
| --- | --- |
| `tiss dev` | Local watch/build/serve; live reload and native backend restart. |
| `tiss build --test-render` | Fixture-only static/runtime validation, no publication or live provider/build-hook calls. |
| `tiss check` | Evaluate/check without publishing; **may call real build data and hooks**. |
| `tiss seo-audit [--strict]` | Check the existing `dist/` sitemap and HTML metadata offline. No build or application execution. Strict mode fails on warnings. |
| `tiss guards --json` | Read-only source-declared guarded endpoint patterns, physical guard chains, and unused guard files. No compilation, build, or application execution. |
| `tiss build` | Incremental build, warning checks, atomic publication. |
| `tiss build --full` | Full rebuild, including fetching collection records again. |
| `tiss build --memory-limit 2GiB` | Cap the automatic build memory budget. Bare numbers are MiB. |
| `tiss build --nocheck` | Skip warning-only link/asset checks; real build errors still fail. |
| `tiss serve --no-build` | Serve a successful existing publication. |
| `tiss nginx-headers` | Export an Nginx header include for the completed static publication; run after build. |

The default local bind is `127.0.0.1:3000`; use `--bind` with a free local port.
For native backend projects the installed CLI compiles and delegates to the
app, preserving its hooks. Use fake/local data and fixtures; the app's own
startup code can still have side effects before Tisser's fixture mode runs.
Do not use production credentials for validation.

## 3. Routing and templates

| Physical source | URL or role |
| --- | --- |
| `app/page.html` | `/` |
| `app/about/page.html` | `/about/` |
| `app/shop/[slug]/page.html` | `/shop/:slug/` |
| `app/shop/[slug]/params.rs` | Optional compiled static-record provider, auto registered in native apps |
| `app/shop/[slug]/data.rs` | Optional sync/async compiled runtime data provider |
| `app/shop/[slug]/fragment.NAME.html` | Named independently rendered fragment at `/shop/:slug/fragment.NAME.html` |
| `app/shop/[slug]/fragment.html` | `/shop/:slug/fragment.html`, without layouts |
| `app/docs/[...path]/page.html` | Terminal catch-all; `params.path` is an array |
| `app/docs/[[...path]]/page.html` | Optional catch-all; empty array for parent |
| `app/(main)/page.html` | Route group; parentheses do not enter the URL |
| `app/layout.html` | Wrap descendant pages; insert `{{ content }}` |
| `app/_components/nav.html` | Include with `{% include "_components/nav.html" %}`; no route |
| `app/not-found.html` | Custom 404 template |
| `app/api/items/[id]/route.rs` | Native Axum API at `/api/items/{id}` |
| `app/middleware.rs` | Optional native pre-dispatch request decision hook |
| `app/(members)/guard.rs` | Optional inherited access policy for discovered descendant endpoints |

Use the site's configured canonical trailing-slash convention (default
trailing slash). Runtime providers receive the **physical**, app-relative
route pattern, including any group names.

Templates use MiniJinja, not JSX or a React server-component API. Values
`data`, `params` and `route` are supplied. HTML interpolation is escaped.
Literal routes can use neighboring `data.json`. Static parameterized routes
need `params.json` (array of objects containing every route parameter)
or a registered static provider/collection.

Example `app/shop/[slug]/params.json`:

```json
[{"slug":"tea","name":"Tea set","description":"A ceramic tea set."}]
```

## 4. Pick rendering for each endpoint

Directives are MiniJinja comments on the **first line**, not JavaScript
strings. Static rendering is the default.

| First line | Use when |
| --- | --- |
| `{# use static #}` | Public data can be generated at build time. |
| `{# use incremental revalidate=60 #}` | Public request-time data can be cached for a TTL. Requires Tisser's server. |
| `{# use server #}` | Data must render on request. No static output, no-store response; requires Tisser's server. |

A layout can set the inherited mode, but a server-only layout cannot wrap a
static/incremental descendant. Inline includes inherit the containing
endpoint's execution. For a static product page with one live value, use a
separate server fragment and HTMX instead of turning the entire page into SSR.

```html
{# use static #}
<h1>{{ data.name }}</h1>
<div hx-get="/shop/{{ params.slug }}/fragment.html" hx-trigger="load"></div>
```

The sibling fragment starts with `{# use server #}`. Keep authorization in
application middleware/handlers, not in the rendering directive. Noindex,
SSR and a hidden route are not access controls. Never put per-user secrets
in static data or public ISR cache entries.

**Native application:** new scaffolds call `tisser_codegen::app::generate()` in
build.rs and `let (builder, router) = tisser::app!(builder);` before
`tisser::cli::backend(builder, router)`. Colocate dynamic static providers
as `params.rs` exporting `pub fn params() -> anyhow::Result<Vec<tisser::serde_json::Value>>`
or `pub async fn params()` with the same result type. They run at build time;
route priority is collection, colocated params, global provider, params.json.
For application-owned shared state, register build data through
`Builder::with_static_params` / `with_static_params_async`, returning
`Result<Option<Vec<serde_json::Value>>>`, and request-time data through
`with_runtime_data` / `with_runtime_data_async`, returning
`Result<Option<serde_json::Value>>` (None = not found).
Global providers receive pattern/params rather than the full HTTP request. Colocated data.rs receives the explicit context below.
The legacy API router macro `tisser::api_routes!()` still works for explicit
API-only discovery.
For a Rust API file export `pub fn route() -> tisser::axum::routing::MethodRouter`.

For large static datasets use `static_collection()` and
`Builder::with_static_collection`: a lightweight index returns
`StaticEntry<Id>` (stable ID, route params, revision); a batch loader returns
`StaticRecord<Id>` (ID, observed revision, data).
Register `.index()` or `.index_async()`, `.load()` or `.load_async()`,
and a schema/query `.revision("v1")`. The application owns revision
correctness (e.g. updated_at and joined dependencies). Do not fetch every
full row on each build when an index is sufficient.

ISR is a process-local bounded cache, not a persistent/shared database.
Invalidate by path or tag after relevant writes. A static incremental build
and ISR are independent mechanisms.

**Programmatic middleware:** `app/middleware.rs` exports
`pub async fn middleware(request: tisser::middleware::Request) -> Option<tisser::axum::response::Response>`.
Inspect method/path/query/headers, return an Axum redirect/custom response
or `None` to continue normal dispatch. Middleware responses are no-store.
No body handling. For local GET/HEAD HTML rewrites use the explicit Decision return type (see below). It runs only on native
requests; maintain redirects.toml/static-host rules for static exports.
Public cached/static outputs are not protected by middleware.

**Inherited guards:** a route folder/group's `guard.rs` exports
`pub async fn guard(request: tisser::guard::Request) -> tisser::guard::Decision`.
Return explicit `Decision::Allow` or `Decision::deny(response)`.
Parent guards run before child guards; denial prevents the provider/API
handler. Inspect declarations with `tiss guards` or `tiss guards --json`; this is not proof of runtime authorization, and does not inspect custom handlers or middleware. Guards protect discovered routes, not public assets or custom
Axum routes. Global middleware runs before guards; do not serve private
data from global middleware.

Guarded static HTML is built into the active generation's private sibling,
never dist. Guarded incremental rendering explicitly shares only identical
HTML among authorized callers; authorization precedes every cache hit.
Server-rendered requests render after the guard. Cookie/Authorization
requests may reuse guarded shared ISR; do not put personalized data there.
All guarded responses are no-store/noindex. Guarded framework-rendered HTML
is excluded from public prefetch and sitemap, with HTMX history disabled;
custom handlers own client history behavior. Public output overlapping a
guarded route and cross-guard template inclusion fail closed. Guarded
routes require native app registration and a matching publication; never
deploy private files to a static host. Fixture rendering never executes
real guards, and direct requestless rendering cannot invoke guarded routes.

## 5. Fixtures and validation

Use `test-render.json` beside a static dynamic template to replace a live
static provider. For server/ISR endpoints use `page.test.json` or
`fragment.test.json` or `fragment.NAME.test.json` beside the corresponding template; `test-render.json`
is the shared fallback. Static filesystem routes can use regular data files.

```json
[{"params":{"slug":"tea"},"data":{"name":"Tea set","availability":"Fixture stock"}}]
```

Use fake data only. Run the fixture render before testing live behavior.
A validation-only build must not change active `dist/`. Then run local
build/check as authorized and inspect actual HTML and browser behavior.
For backend Rust changes run `cargo fmt --all -- --check`,
`cargo clippy --all-targets -- -D warnings` and `cargo test`; use the
project's configured lint/typecheck scripts for JS/TS. Review warnings rather
than blanket-disabling checks. Preserve the last good publication on errors.

## 6. Assets and browser code

Use logical root-relative URLs, not generated content-hash names.
New starters enable CSS and image optimization. Respect existing formats,
resolution, authored loading priority and animation requirements.

- HTML: `{{ image('/images/hero.webp', 'Alt text', priority=true) }}`.
  Use high priority only for important above-fold images. `images.auto=true`
  enhances ordinary local img tags; `data-no-optimize` opts a tag out.
- Previews: add `placeholder=true` to the existing `[images]` section or
  a per-source `[images.overrides."images/hero.webp"]`. A blurred tiny WebP
  may be generated for opaque stills and safe GIFs. Animation bytes stay
  unchanged; unsafe transparency is excluded.
- CSS backgrounds (native compiler): `background-image: url("/hero.webp"), tiss-placeholder("/hero.webp");`
  with matching position/size and a fully covering opaque foreground.
  The compiler resolves the second layer to the generated preview or none.
- Critical exact original background preload:
  `{{ image_preload('/hero.webp') }}` in the head. Local font preload:
  `{{ font_preload('/fonts/body.woff2') }}`. Use selectively.
- Static hosts need `[images] mode="build-time"` for all responsive variants.
  Native servers can choose hybrid/on-demand generation.
- CSS: edit configured CSS sources and `[css.entries]`, link logical URLs.
  JS/TS: configured `[javascript.entries]` load via module scripts. Do not
  add a Node server just to compile browser assets.
- HTMX `mode="auto"` injects the local runtime only where needed. Keep
  normal links useful, use fragment endpoints for partial updates, and retain
  CSP-compatible external scripts/styles. Don't disable security to hide
  integration errors.

## 7. Public/private data, SEO and publication

- `.env` and `.env.local` are private backend settings. Read through
  `builder.backend_env()?` and `get_secret` / `require_secret`. Only explicitly declared PUBLIC_ values in
  `.env.public` or `[env]` reach `public_env` / `import.meta.env`.
  Never embed secrets in templates, frontend bundles, public assets or
  fixture records.
- Default scaffold security headers disallow inline executable scripts/styles.
  Prefer external scripts; approve small literal inline scripts only with
  `data-tisser-csp="hash"`, never dynamic data. Native request budgets are
  enabled; rate limits are opt-in per route prefix and verified client IP.
  APIs default to no-store; use `api::public_cache` only for truly public reads.
  Use `security::Cookie` and app-bound `security::Csrf` tokens for browser
  mutations; do not introduce implicit authentication or session logic.
  Authentication, authorization and database schema are application responsibilities. Keep private runtime material out of public caches.
  A guard is access policy, not a session system; authorize sensitive
  operations with your own application logic.
- Set `[site] base_url` and enable `[metadata]` for managed SEO tags.
  Metadata inherits through physical directories; per-record metadata may
  override. Enable `[sitemap]` separately; inclusion is opt-in unless
  `sitemap.toml` says otherwise. Noindex pages stay excluded.
- Static deployment exports only the contents of `dist/`, following its
  managed directory link. Native deployments need the application's matching
  runtime inputs, current generation, and Cargo.lock for deferred images.
  Never upload the whole repository or private cache as a static site.
- Build locally, check the affected routes, report the observed results and
  preserve user edits. Deploy/publish only when the user explicitly requests it.

For full feature configuration, use the framework checkout's README and the
human guides in `docs/`. For exact version-specific command flags use
`tiss <command> --help`. Keep this generated reference aligned with the
installed framework when upgrading a project.

## 8. Advanced conventions

- **Runtime data:** `app/.../data.rs` exports `pub fn data(ctx: tisser::data::Context) -> anyhow::Result<Option<tisser::serde_json::Value>>` (or async). Context fields: pattern, endpoint (template filename), params, cache, request (optional header/method/URI context). Request is absent for all ISR, even bypass; guards run before SSR. No live provider in fixture validation. A provider does not change the rendering directive.
- **Named fragments:** `fragment.NAME.html`, direct URL under the concrete route. Each gets its own directive and `fragment.NAME.test.json`. Use `{{ defer_fragment("NAME") }}` in a page for an independently loaded fragment. Loading/error placeholders are `fragment.NAME.loading.html` / `fragment.NAME.error.html` or nearest ancestor `loading.html` / `error.html`. The native same-origin client helper fetches each independently, no scripts evaluated. Nested not-found/error templates use generic data.status and data.title, not exceptions.
- **Data cache:** explicit `ctx.cache.get_or_load_shared("operation", &args, tisser::data::Policy::ttl(60).tag("products"), || async { ... }).await?`. Only identical shared non-secret data. Typed serialized results, bounded process-local single-flight/TTL. `builder.invalidate_data_tag("products")` invalidates data and equally tagged ISR; use `builder.data_cache().stats()` for capacity. No implicit per-request identity capture.
- **Rewrites:** middleware may return `tisser::middleware::Decision::{Continue,Respond,Rewrite}`. Use `Decision::rewrite("/canonical/path/")?` (returns Result) for exact local HTML GET/HEAD routes; never external requests, APIs, framework assets or guarded sources. Destinations run their guards. Rewritten responses no-store; legacy Option<Response> unchanged.
- **Explicit HTTP mutations:** no Server Actions. Use route.rs, optional `tisser::api::protect_forms(route, trusted_origin, max_body_bytes)?`, `ValidatedForm<T>` with `ValidateForm`; keep application authorization. HTMX helpers `tisser::htmx::redirect(path)` and `trigger(response,event,payload)`.
- **Font optimization:** optional `[fonts.entries.ID]` source relative to public/, family, weight, italic, unicode_ranges. Local TTF/OTF requires installed woff2_compress (hb-subset for subset); WOFF2 needs no tool. Optional fallback.local/reference TTF/OTF metrics. `{{ font("ID") }}` in layout head, `{{ font("ID", false) }}` skips preload. No remote downloads.
- **Social previews:** with metadata enabled, colocate opengraph-image.png, twitter-image.png, favicon.ico, icon.png, optional opengraph-image.alt.txt. Explicit metadata overrides. Public static pages can export sync `opengraph-image.rs::image(&Value, &Value) -> anyhow::Result<tisser::social::Image>`; return `Image::png(bytes, alt)`. Guarded card publication is refused.
- **Observability:** optional `[observability]` request_logs, server_timing, tracing booleans; structured response metrics without raw URI, query, headers, body. App provides a tracing subscriber/exporter for OpenTelemetry.

Draft Mode is a future feature, not a supported convention. Do not invent its APIs.
