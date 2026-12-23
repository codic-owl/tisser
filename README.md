# Tisser

An experimental **HTML-first, HTMX-native, React-compatible** web framework. Rust owns page generation, routing, the build cache, and HTTP serving. Static HTML is the default; client-side JavaScript is optional.

## Documentation

Start with a practical guide, then use the feature reference below when
you need more detail.

| Guide | What you will learn |
| --- | --- |
| [Getting started](docs/getting-started.md) | Install Tisser, create a site, build pages from templates and data, add HTMX, CSS and images. |
| [JavaScript frontend and Rust API](docs/javascript-frontend.md) | Use any JavaScript frontend with Tisser's API-only starter and publish JSON at build time. |
| [Add a Rust backend](docs/backend.md) | API routes, data providers, static pages mixed with live fragments, ISR and render fixtures. |
| [Runtime data and advanced delivery](docs/rendering-and-delivery.md) | Colocated runtime providers, named fragments, progressive shells, data cache, middleware rewrites, fonts, social cards and observability. |
| [Secure defaults and controls](docs/security.md) | Native request budgets, optional rate limits, CSRF, cookies, public API caching, typed secrets and CSP hashes. |
| [Build and deploy](docs/deployment.md) | Static hosting, native servers, Docker, metadata, caching and security considerations. |
| [Agent reference](docs/agents.md) | Deterministic commands, exact file and rendering conventions, fixtures, assets, safe validation and configuration. |

### Feature reference

- **Create and build:** [project creation](#project-creation-for-humans-and-agents) · [checks and test rendering](#build-checks-and-fixture-rendering) · [configuration](#optional-configuration)
- **Templates and rendering:** [app routing](#app-folder-routing) · [rendering modes](#rendering-modes) · [inherited route guards](#inherited-route-guards) · [SSR and ISR](#incremental-static-regeneration-isr)
- **Rust and data:** [file-based API routes](#file-based-rust-api-routes) · [colocated params](#colocated-rust-params) · [data providers](#path-parameters-and-rust-data-providers) · [async providers](#async-data-providers) · [incremental database collections](#incremental-static-collections)
- **Images and assets:** [image optimization](#image-optimization) · [delivery modes](#image-delivery-modes) · [blurred previews](#blurred-previews-and-image-formats) · [CSS background previews](#css-background-previews) · [font preloading](#preload-local-fonts)
- **Browser features:** [CSS](#optional-native-css-compiler) · [JavaScript/TypeScript](#optional-native-javascript-and-typescript) · [HTMX](#htmx-static-and-dynamic) · [prefetch](#link-prefetch) · [persistent-shell navigation](#optional-persistent-shell-navigation)
- **Publishing and operation:** [metadata and sitemap](#metadata-and-sitemap) · [redirects and 404s](#redirects-and-custom-not-found-pages) · [programmatic middleware](#programmatic-request-middleware) · [incremental caching](#incremental-caching) · [atomic publication](#atomic-publication-and-recovery) · [compression](#precompressed-static-output)
- **Security:** [environment variables](#environment-variables-private-by-default) · [security controls](docs/security.md) · [browser security defaults](#optional-browser-security-defaults)
- **Contributors:** [development checks](#development-checks)

## Quick start

Requires Rust 1.100 or newer. Tisser and generated native projects pin Rust 1.100.1 in `rust-toolchain.toml`, including when the optional native JavaScript/TypeScript compiler is enabled. No Node.js installation is needed for the native compilers. Optional project-local tooling such as Tailwind, TypeScript type-checking and package installation requires npm or Bun.

You can install the CLI from a source checkout.

```bash
cargo install --path . --locked
# From a separate projects directory:
tiss init my-site        # interactive when attached to a terminal
# or: tiss new my-site --yes --htmx --skip-install
cd my-site
tiss dev
# Stop dev with Ctrl+C before building:
tiss build               # generate dist/ for static hosting
```

Initialization refuses to overwrite a nonempty directory. All site settings are optional; new sites enable native CSS, local image optimization, per-file caching and browser security defaults. The package includes the framework library, executable, and optional local HTMX starter without the demonstration site or its generated outputs.

Run `cargo package --workspace --allow-dirty` to create source archives for Tisser and its code generator. Since the crates are unpublished, extract both archives and restore the workspace before installing from them.

```bash
# From target/package after packaging version 0.1.0
tar -xzf tisser-0.1.0.crate
tar -xzf tisser-codegen-0.1.0.crate
mv tisser-codegen-0.1.0 tisser-0.1.0/route-codegen
cd tisser-0.1.0
cp Cargo.toml.orig Cargo.toml
cp route-codegen/Cargo.toml.orig route-codegen/Cargo.toml
cargo update -p tisser-codegen
cargo install --path . --locked
```

To run the repository demonstration site directly:

```bash
cargo run -- build             # incremental static build into dist/
cargo run -- build --full      # explicitly rebuild every output
cargo run -- dev               # watch app/, public/ and configuration, rebuild and serve
cargo run -- serve             # build once, then serve
cargo run -- serve --no-build  # serve the existing dist/
```

The dev/server commands bind to `http://127.0.0.1:3000` by default. Use `--bind 127.0.0.1:8080` for a different port or `--site /path/to/site` for a different site root. During `dev`, successful rebuilds refresh the browser automatically; generated Rust backends also recompile and restart on Rust source changes. Failed builds keep the last successful publication. A static host can publish **the contents of `dist/`** (serving `index.html` for directories) without running Rust or Node at all. The framework uses a managed directory link for atomic publication, so copy or upload the contents of that directory with the link followed.

## Project creation for humans and agents

`tiss init` (`tiss new` is an alias) prompts for a project name and recommended defaults or customization on a terminal. In scripts and agents use `--yes`; noninteractive stdin/stdout never prompt. A path can be provided explicitly, or `--name` selects a directory if no path is given. All creation choices can be set with flags or a TOML recipe; flags override the recipe, then defaults apply. Boolean switches accept `--backend` or `--backend=false`, similarly for HTMX, Docker, Git and other toggles. `tiss init --help` lists all values.

```bash
tiss init shop --yes --backend --orm sqlx --htmx --docker --skip-install
tiss init docs --yes --starter documentation --git=false
tiss init minimal --yes --empty
tiss init browser-app --yes --scripts typescript --tailwind --typecheck \
  --linter eslint --package-manager npm --skip-install
tiss init my-site --yes --config starter.toml
```

Example `starter.toml` (creation recipe, not the site's runtime config):

```toml
name = "my-site"
starter = "blog"          # default, empty, blog, documentation, htmx-app, api-only
backend = false
htmx = true
scripts = "javascript"   # none, javascript, typescript
linter = "none"          # none, biome, eslint
package_manager = "none" # none, npm, bun
tailwind = false
typecheck = false
docker = true
git = false
agents = true
skip_install = true
```

- **Standalone**: no application Cargo package or JavaScript server is required. Tisser builds HTML and static fragments and serves them directly. Images are fully prebuilt for static export. The CLI includes native CSS by default.
- **Rust backend**: the scaffold uses the local Tisser crate (optionally choose `--framework-path /path/to/tisser`), a Cargo package, generated API routes and application-owned data providers. Choose `--orm none|seaorm|diesel|sqlx` and for Diesel `--diesel-async=false` if you prefer a synchronous provider. The ORM starter demonstrates an application-owned SQLite query (a static data provider, or `GET /api/database` for the API-only starter), not an authentication system or framework-managed database. Use your own schema, persistence and credentials. Images default to hybrid delivery.
- **Client scripting**: a dependency-free JavaScript project needs no package manager. TypeScript uses the native compiler if present (or in a Rust backend); a standalone CLI without it uses project-local `tsc` and npm/Bun. Optional linting, type-checking and Tailwind select corresponding packages. `--skip-install` generates all configuration without installing dependencies; run the selected package manager before using the tooling. The wizard does not ask about native CSS or image optimization because both are enabled in the new project.
- **Agents and Docker**: `AGENTS.md` is generated with project-specific instructions and a local copy of the [agent reference](docs/agents.md) at `docs/tisser-agent-guide.md`, unless `--agents=false`. Both files stay outside the published site. Choose `--docker` for a multi-stage Dockerfile and ignore file. The static starter exports the contents of `dist/` into Nginx; the backend starter copies the complete active publication and app sources into a native Rust runtime image. For the unpublished local crate, pass a named build context: `docker build --build-context tisser=/absolute/path/to/tisser -t my-site .` (build engine with named-context support required). Adjust generated security and host rules for your deployment before release.

The CLI previews the resolved choices. It refuses an existing nonempty target. Use `tiss dev`, `tiss build` and `tiss serve` in either project mode. Backend projects advertise `[package.metadata.tisser] backend = true`; the standalone CLI builds the Cargo binary and delegates to the shared backend command, so registration of application hooks is not lost. `tiss dev` keeps the old backend running while Cargo compiles; a successful compile restarts the process, and a failed one waits for the next source edit.

### Build checks and fixture rendering

```bash
tiss build                 # warning checks before atomic publication
tiss build --nocheck        # skip warning-only checks
tiss build --memory-limit 2GiB  # bound build memory scheduling
tiss check                  # evaluate and check without publishing
tiss build --test-render    # full render validation, fixtures only, no publication
```

Normal builds evaluate the actual candidate HTML, warn about unresolved local links,
anchors, assets and static HTMX fragment targets before publishing, and continue after
warnings. The private SQLite check cache stores compressed link facts, anchors,
reverse dependencies and warning results keyed by verified HTML hashes. Warm builds
revalidate changed documents and incoming links to changed or missing files, anchors,
redirects and deferred images. A change to the base URL or runtime route patterns
revalidates the full inventory. A full build
reconstructs the cache, and missing, incompatible or damaged cache files are rebuilt
automatically. The cache is separate from the generation manifest and is reconciled
against the candidate after rollback or validation-only builds. Dynamic endpoints and application-owned API
paths are not treated as missing static files. Template syntax, conflicting routes,
unsafe paths and other build errors remain errors even with `--nocheck`.

`--test-render` validates a full static build plus every server and incremental
page/fragment using fixtures. It calls neither live static/collection nor live
runtime-data providers, and does not run build lifecycle hooks or promote a
publication or ISR cache. A static dynamic route may use its usual `params.json`,
`test-render.json` or (for a collection) its last published payloads. Every runtime
endpoint must have at least one explicit fixture.

For `app/video/[id]/page.html` (server/ISR) place
`app/video/[id]/page.test.json` beside the template:

```json
[
  {"params":{"id":"demo"},"data":{"title":"Fixture video","token":"fake-token"}}
]
```

Use `fragment.test.json` for fragments; `test-render.json` is the shared
fallback and also supplies static route fixtures. Parameters must satisfy the
route pattern. Examples and fixtures should use fake data exclusively.
A missing runtime fixture or render error fails validation, without modifying
the live publication. Optional configured local asset compilation still runs.

## App folder routing

```
app/
  layout.html                    # root layout, wraps every full page
  not-found.html                 # optional custom HTTP 404, exported as 404.html
  page.html                      # /
  about/
    page.html                    # /about/
    data.json                    # optional page data
  catalog/
    layout.html                  # nested layout
    page.html                    # /catalog/
    [slug]/
      page.html                  # /catalog/:slug/
      params.json                # concrete static routes
  fragments/
    welcome/
      fragment.html              # /fragments/welcome/fragment.html
  _components/
    nav.html                     # include, never a route
public/
  style.css                      # /style.css
  vendor/htmx.min.js             # local HTMX runtime
```

Literal directories and bracketed route parameters become URL segments. `page.html` generates an `index.html`, and `fragment.html` or `fragment.NAME.html` generates an unwrapped HTML fragment. The Axum server redirects directory URLs without a trailing slash to their canonical trailing-slash URL by default. Set `[routing] trailing_slash=false` to keep existing slashless URLs: both canonical metadata and sitemap use slashless URLs, and the Rust server serves their prebuilt index.html without a redirect (slash aliases redirect to the canonical route). Static hosting needs equivalent rewrite rules. `layout.html` files wrap pages from the innermost directory up to the root. Directory names starting with `_` or `.` are private, and other HTML files are templates, not routes. Page/parameter segment names currently support ASCII letters, digits, hyphens and underscores. `app/` sources and JSON data are not served directly. Everything under `public/` is public.

Parenthesized route groups organize templates and independent layouts without adding URL segments. For example, `app/(main)/page.html` serves `/` and `app/(plain)/plain/[slug]/page.html` serves `/plain/:slug/`. Physical ancestors supply each group's layouts, metadata and data files; an optional root layout wraps both. The static/runtime Rust providers receive the physical app-relative pattern including group names. Colliding concrete paths and ambiguous runtime patterns are rejected. API handlers can likewise live in `app/(main)/api/status/route.rs` and register `/api/status`.

Use [MiniJinja](https://docs.rs/minijinja/latest/minijinja/) for runtime templates. `layout.html` can render the already-rendered child as `{{ content }}`. Every page and layout receives `route` (the resolved URL), `params` (named parameters) and `data` (an object). `data.json` is optional on literal routes; dynamic templates receive their individual parameter record as `data`. HTML interpolation is escaped by default. Includes use app-relative names, e.g. `{% include "_components/nav.html" %}`. A template error fails the build before any outputs are replaced. Template sources must be trusted application code.

### Static parameterized pages

`app/blog/[slug]/params.json`:

```json
[
  {"slug": "hello", "title": "Hello world"},
  {"slug": "rust", "title": "Why Rust?"}
]
```

`app/blog/[slug]/page.html`:

```html
<h1>{{ data.title }}</h1>
<p>Slug: {{ params.slug }}</p>
```

This generates `/blog/hello/` and `/blog/rust/`. Adding or editing one JSON record renders only the associated concrete page. Multiple named segments work; every record must contain the strings for all of them. Catch-all and optional catch-all routes also work; see configuration and examples below.

## Optional configuration

The site root may contain `tisser.toml`. The file, sections, and individual settings are optional. With no config, static file routing, layouts, and incremental builds work as before; optional features are off. The example in the source checkout enables the local sitemap and per-file caching; other features remain configurable. Unknown keys and invalid enabled-feature settings fail clearly. `dev` watches this file and the separate sitemap policy, including creation/deletion, and publishes a new runtime snapshot after a successful build.

```toml
[site]
base_url = "https://example.com" # an origin, required for sitemap

[routing]
runtime = true
trailing_slash = true # false for Next.js-style slashless canonical URLs
max_concurrent = 8

[images]
enabled = true
mode = "hybrid" # build-time, on-demand, hybrid (default)
prebuild_widths = [640]
cache_max_bytes = 268435456 # 256 MiB runtime disk cache
cache_max_entries = 1024
auto = false # true enhances ordinary img tags, including Markdown output
widths = [320, 640, 1280]
convert = true
formats = ["webp", "avif"] # also jpeg, png
quality = 80 # JPEG/AVIF and optional lossy WebP
webp_lossy = false # opt in to cwebp
placeholder = false # optional tiny blurred preview
placeholder_format = "webp" # use "jpeg" for a quality-50 JPEG preview
png_compression = "default"

[images.overrides."images/logo.png"]
mode = "build-time"
convert = false
widths = [128, 256]
png_compression = "best"

[cache]
enabled = true
incremental_index = true
# Optional on Linux/Btrfs with btrfs-progs installed:
generation_snapshots = false
fingerprint_assets = true
immutable_max_age = 31536000
html_max_age = 0
unversioned_max_age = 0
retain_immutable_seconds = 604800

[sitemap]
enabled = true
robots = true
lastmod = "auto"
images = true
hreflang = true

[prefetch]
enabled = true
mode = "opt-out"
viewport = false

[metadata]
enabled = true
[metadata.defaults]
title = "Home"
title_template = "%s · My Site"
description = "A Rust-powered site"
```

The included `/features/` page exercises image helpers and link prefetch when enabled. `/guide/routing/parameters/` demonstrates a catch-all path. `/_next-rust/` is reserved for framework-generated assets.

### Path parameters and Rust data providers

- `app/blog/[slug]/page.html`: one segment, `params.slug` is a string.
- `app/docs/[...path]/page.html`: one or more segments; `params.path` is an array of strings.
- `app/docs/[[...path]]/page.html`: zero or more segments; an omitted path is represented by an empty array.

For static builds, supply `params.json` next to the template, e.g. `[{"path":["rust","async"]},{"path":["intro"]}]`. For an optional catch-all, add `{}` to generate the parent URL. Catch-all segments must be terminal. A Rust app can supply records instead of JSON and generate metadata/data from them:

```rust
use tisser::{build::{Builder, BuildMode}, metadata::Metadata};
use serde_json::json;

let builder = Builder::new(".")
    .with_static_params(|pattern| Ok((pattern == "blog/[slug]")
        .then(|| vec![json!({"slug":"rust", "title":"Rust"})])))
    .with_metadata(|_url, _params, data| Ok(Metadata {
        description: data.get("description").and_then(|v| v.as_str()).map(str::to_owned),
        ..Default::default()
    }));
builder.build(BuildMode::Incremental)?;
```

With `routing.runtime = true`, patterns without a `params.json`/static provider can render unenumerated paths when served by Axum. Optional `data.json` defaults are merged with parsed params. To serve database-backed routes or allow additional paths for a statically enumerated route, add `.with_runtime_data(|pattern, params| -> anyhow::Result<Option<serde_json::Value>> { ... })`; `None` means not found. This is a synchronous application hook run in a bounded blocking pool, so providers must be bounded and return promptly. Explicit Axum handlers win, then concrete static files, then runtime patterns ordered by specificity (literal > named > catch-all > optional). Ambiguous runtime shapes and colliding static outputs are rejected. Request-time responses are `no-store` and never regenerate the static cache. Use `server::with_site(router, builder)` after building to enable this fallback; `with_static_files` remains a strictly static option. Runtime-only paths do not appear in static export, sitemap or prefetch manifest. Optional ISR is described below.

### Colocated Rust params

In a compiled native application, put `params.rs` next to a parameterized
`page.html` or `fragment.html`. Export a function named `params` returning
the concrete data records for that folder. For example,
`app/shop/[slug]/params.rs`:

```rust
use tisser::serde_json::{Value, json};

pub fn params() -> anyhow::Result<Vec<Value>> {
    Ok(vec![json!({"slug":"tea", "name":"Tea set"})])
}
```

Use `pub async fn params()` with the same result type for async database or
service queries. The function runs during a normal static build, not during
Cargo compilation or request-time rendering. Records include each route
parameter and the template's data fields. A page and static fragment in the
same directory share the result. An empty vector enumerates no routes.

New backend starters call `tisser_codegen::app::generate()` from `build.rs` and
register all discovered files with:

```rust
let (builder, router) = tisser::app!(builder);
tisser::cli::backend(builder, router).await
```

For existing native apps, replace `tisser::api::generate()` in build.rs and
the standalone `tisser::api_routes!()` initialization with those two
conventions (you may still merge your own Axum routes). No per-route
registration is needed. Existing API-only generation and explicit global
providers remain supported. Priority for each dynamic static route is
registered collection, colocated params, global static provider, then
`params.json`. Route groups are matched by physical app-relative paths.
Fixture-mode builds use the usual `test-render.json` instead of live providers.
For complex shared application state, explicit
`Builder::with_static_route_params` / `with_static_route_params_async` or
the global provider APIs still support captured closures.

### Async data providers

Use `with_static_params_async(|pattern: String| async move { ... })` for asynchronous build data and `with_runtime_data_async(|pattern: String, params: serde_json::Value| async move { ... })` for SSR and ISR. Both return the same `Result<Option<...>>` as their synchronous counterparts. Clone your database pool into each future. The last registration of each provider kind wins; synchronous and asynchronous build and runtime providers can be mixed independently.

In a Tokio application call `builder.rebuild(BuildMode::Incremental).await?` to build, `builder.load_runtime_async().await?` to load an existing publication, and `builder.runtime_page_async(path).await?` for uncached application-owned rendering. The synchronous methods remain available for synchronous providers and for ordinary synchronous callers using async providers. Build data queries run sequentially per route pattern; the runtime concurrency limit covers the async fetch and subsequent blocking HTML render. Provider errors propagate normally. An async application should use the async methods so a database future can make progress even on a single-threaded executor.

### Rendering modes

Put one MiniJinja comment on the first line of a route template:

| Directive | Behavior |
| --- | --- |
| `{# use static #}` | Build and export concrete pages or fragments. Dynamic routes require enumerated parameters. |
| `{# use incremental revalidate=300 #}` | Render on demand using the bounded ISR cache, with a 300-second fresh lifetime. Omit the option for the default 60 seconds. |
| `{# use server #}` | Render each request with `Cache-Control: no-store`. Exclude the endpoint from static exports, sitemap, prefetch and HTMX history snapshots. |

A declaration in `layout.html` establishes the default for descendant pages and fragments; a page or fragment may override that default. A server-only layout cannot have static or incremental descendants. Directives enable the necessary runtime routes automatically. Existing `routing.runtime` and explicit ISR configuration remain available for templates without declarations. A configured ISR policy can supply tags, stale lifetime and other settings for an incremental page; an inline revalidation interval takes precedence over its configured TTL.

Each endpoint can choose independently. For example, a static product page may fetch a server-rendered fragment via HTMX:

```html
{# use static #}
<h1>{{ data.name }}</h1>
<div hx-get="/shop/{{ params.slug }}/fragment.html" hx-trigger="load"></div>
```

Its sibling `fragment.html` can contain:

```html
{# use server #}
<p>{{ data.request_time_value }}</p>
```

The static provider supplies the page data during the build. The runtime provider supplies the fragment data on request, and the fragment is never evaluated by the static build. Request-time fragments use their `/fragment.html` endpoint without page layouts. Ordinary inline template includes render as part of the containing page; static templates cannot inline request-time endpoints and incremental templates cannot inline server-only endpoints. The native server is required for request-time routes. Applications own access control for all routes.

### Incremental static collections

A database-backed catalog can opt into a persistent revision index. Register a source for the physical dynamic route `shop/[product-slug]`. The framework provides `StaticEntry<Id>`, `StaticRecord<Id>` and `static_collection()`. Your application provides two queries.

For a PostgreSQL shop, a lightweight index query might be:

```sql
SELECT id, slug, updated_at
FROM products
WHERE published = true
```

The batch loader selects only fields needed by public pages and the observed revision:

```sql
SELECT id, name, description, price_cents, updated_at
FROM products
WHERE published = true AND id = ANY($1)
```

For example, an application using SQLx can implement the two functions as follows. The database owns the schema and pool configuration.

```rust
use tisser::{StaticEntry, StaticRecord};
use serde_json::json;
use sqlx::PgPool;

async fn published_index(db: &PgPool) -> anyhow::Result<Vec<StaticEntry<i64>>> {
    let rows = sqlx::query_as::<_, (i64, String, String)>(
        "SELECT id, slug, updated_at::text FROM products WHERE published = true"
    ).fetch_all(db).await?;
    Ok(rows.into_iter().map(|(id, slug, revision)|
        StaticEntry::slug(id, slug, revision)
    ).collect())
}

async fn load_by_ids(db: &PgPool, ids: Vec<i64>) -> anyhow::Result<Vec<StaticRecord<i64>>> {
    let rows = sqlx::query_as::<_, (i64, String, String, i64, String)>(
        "SELECT id, name, description, price_cents, updated_at::text
         FROM products WHERE published = true AND id = ANY($1)"
    ).bind(ids).fetch_all(db).await?;
    Ok(rows.into_iter().map(|(id, name, description, price_cents, revision)| StaticRecord {
        id,
        revision,
        data: json!({ "name": name, "description": description, "price_cents": price_cents }),
    }).collect())
}
```

Use a consistent timestamp representation and session timezone for both queries (for example, PostgreSQL sessions configured for UTC). Initialize `updated_at` on insert and update it with full precision whenever a render-relevant field changes. If a product page includes a category name, both queries can join the category and return a composite revision such as `concat(p.updated_at::text, '|', c.updated_at::text)`. This makes category updates invalidate affected product pages too.

Register the queries from your compiled Rust backend, for example:

```rust
use tisser::{build::{Builder, BuildMode}, static_collection};

// db is the application's PgPool.
let index_db = db.clone();
let builder = Builder::new(".").with_static_collection(
    "shop/[product-slug]",
    static_collection()
        .index_async(move || {
            let db = index_db.clone();
            async move { published_index(&db).await }
        })
        .load_async(move |ids| {
            let db = db.clone();
            async move { load_by_ids(&db, ids).await }
        })
        .revision("products-v1")
        .batch_size(256),
);
println!("{}", builder.rebuild(BuildMode::Incremental).await?);
```

The synchronous equivalents are `.index(fn() -> Result<Vec<StaticEntry<Id>>>)` and `.load(fn(&[Id]) -> Result<Vec<StaticRecord<Id>>>)`. The async and sync variants can be mixed. IDs serialize as integers or strings (including UUIDs); multiple dynamic segments use explicit JSON route parameters in `StaticEntry.params`. The shorthand `StaticEntry::slug` handles a single named segment. Use the ordinary `data` and `params` template values.

On a cold build the framework loads all indexed records in bounded batches (256 IDs by default). On subsequent builds it reads the complete lightweight index once per collection, including when a page and fragment share it, and compares stable IDs, params and revisions against the last successful publication. Changed/new records and missing or corrupt cached payloads are fetched. Unchanged payloads are read locally, and template edits can rerender without querying product details. Deleted/unpublished records and old slugs disappear from the next publication and sitemap. A full build bypasses data reuse; bump `.revision("products-v2")` when the query/schema or interpretation of the payload changes.

Use a consistent database snapshot for both queries if your application can supply one. The framework matches batches by ID regardless of order, checks observed revisions and rejects missing, unexpected or duplicate records. If the index/load disagree, it restarts the collection from a fresh index, up to three attempts. Failures preserve the previous successful site and checkpoint. The summary reports indexed, loaded and reused records, index queries, batches and retries. Each collection takes precedence over the ordinary static provider and `params.json` for its registered route; the original full-list provider remains useful for small collections. A collection requires a compiled application registering the two functions. The standalone CLI can build filesystem-backed sites without a custom Rust app.

### Image optimization

Use the MiniJinja `image` helper in pages, layouts or fragments:

```jinja
{{ image('/demo/banner.png', 'Orange landscape', sizes='(max-width: 700px) 100vw, 700px', priority=true) }}
```

With optimization enabled, selected PNG/JPEG/WebP sources in `public/` get content-addressed responsive variants. `images.sources` can restrict optimization to exact public-relative filenames; otherwise all supported local images are selected. Widths are deduplicated and never upscale the original. The helper emits `<picture>` with configured responsive WebP/AVIF/JPEG/PNG sources, `srcset`/`sizes`, an original-image fallback, and intrinsic dimensions. Images are lazy by default; `priority=true` is eager/high priority. With the feature off or a source not selected, it emits normal `<img>` markup and accepts optional `width`, `height`, and `class`. Only locally configured images are optimized: no remote URL fetching or arbitrary request-selected format, size or quality. `max_pixels`, `max_source_bytes`, widths, JPEG/AVIF quality, AVIF speed, PNG compression and formats are configurable and bounded. Identical variants are shared across pages; unchanged variants avoid decoding/encoding. Animated PNG/WebP are preserved as originals (no still-frame variants). PNG optimization preserves native 8- or 16-bit pixel samples. WebP and PNG encoders are lossless at the selected resolution; JPEG and AVIF have quality-controlled lossy encoding. Set `images.convert=false` to resize/compress in the actual source format instead of converting. `png_compression` is `fast`, `default`, or `best`. Exact public-relative settings under `[images.overrides."images/logo.png"]` override global fields independently; `enabled=true` can opt in even when global optimization is off, and `enabled=false` opts out. Source limits can be overridden per image. The unchanged original remains available as fallback. Encoder-specific cache keys use effective encoding settings, so unrelated variants and pages stay cached.

### Image delivery modes

Image optimization itself is optional (`enabled=false` by default). When enabled, choose:

| Mode | During build | At request time |
|---|---|---|
| `build-time` | Generate every configured variant | Serve only files; supports pure static hosting |
| `on-demand` | Register variants and intrinsic dimensions only | Encode a registered variant on its first request |
| `hybrid` (default) | Prebuild common widths | Lazily encode the remaining registered variants |

```toml
[images]
enabled = true
auto = true
mode = "hybrid"
widths = [320, 640, 1280]
prebuild_widths = [640] # Omit/empty: configured width nearest 640 per image
cache_max_bytes = 268435456 # 256 MiB; 0 disables runtime disk persistence
cache_max_entries = 1024    # 0 also disables disk persistence
runtime_max_entry_bytes = 33554432 # encoded response limit
runtime_max_concurrent = 1  # simultaneous expensive encodes

[images.overrides."hero.jpg"]
mode = "build-time"         # all configured hero variants are ready
```

Hybrid and on-demand modes require the native `with_site` server. Select
`mode = "build-time"` for the entire project (and all enabled overrides) if
publishing only `dist/` on a static host; `--full` rebuilds all inputs in
the selected mode, it does not change the delivery strategy.

All three modes use the same content-addressed image URLs. The native server
generates only exact variants registered by the last successful build, from
the verified published local original; requests cannot select arbitrary files,
dimensions or encoders. Cold requests share a single in-flight encode per
variant. When encoding is busy or cannot safely complete, a noncacheable
redirect serves the original. The persistent disk cache lives under
`.next-rust/runtime-images/`, independent of the static export. Both the
byte and entry limits use least-recently-used eviction; cached hits refresh
recency and survive server restarts. See `builder.image_cache_stats()`.
The disk limit does not evict prebuilt export files. A value of zero disables
persistence, not on-demand optimization. `maximum_disk_cache_size` is an alias
for `cache_max_bytes`.

A successful build removes obsolete optimized image files (prebuilt and
runtime cached) immediately, even when general immutable asset retention is
enabled. Originals remain public. Existing HTML from an older revision may
refer to a removed image URL; do not serve obsolete HTML beyond the desired
deployment lifecycle. Ordinary non-image immutable assets keep their existing
grace period.

The runtime uses the same owning Builder for serving and backend-triggered
rebuilds. The local disk cache assumes one owning server/build coordinator;
restart/reload after an independent offline build, and use separate cache
directories for independent replicas. The no-build server requires the
matching published encoder revision and configuration for deferred images.

The exact-width lookup URL `/_next-rust/image?src=/demo/banner.png&width=640&format=webp`
redirects to a registered content-addressed variant (unknown sources/widths
return 404). It is enabled for hybrid/on-demand modes; `images.runtime=true`
preserves the legacy lookup endpoint in build-time mode.

### Blurred previews and image formats

Set `placeholder = true` in `[images]` or `[images.overrides."hero.jpg"]`
to generate a tiny blurred preview up to 16 pixels on its longest side and a
content-addressed external stylesheet. The default format is WebP. Set
`placeholder_format = "jpeg"` in the same section for a quality-50 JPEG preview.
The actual image and responsive
sources remain ordinary HTML and work without JavaScript. Previews are always
prebuilt, even with hybrid/on-demand variants. GIFs whose displayed frames
are provably opaque can use a blurred first-frame preview, including animated
GIFs. The original animation is served unchanged alongside the preview.
GIFs with potentially transparent canvases, other animated sources, and
transparent stills retain their original fallback without a misleading preview
showing through. Preview files
and dependent HTML invalidate and are cleaned up with their source; presentation
changes do not change content-history sitemap dates.

The default WebP encoder is native and lossless. Enable `webp_lossy = true`
to use the optional local libwebp `cwebp` executable, with `quality` as
its quality setting. Install it on the build machine and on any native server
that generates deferred variants. The encoder version and quality participate
in cache keys; a missing executable reports an error instead of silently
changing encoders. JPEG, PNG and WebP originals support native-format
optimization; static BMP, ICO, GIF, QOI and TIFF can also be decoded and
converted. Animated images and multipage TIFFs retain the original.
The decoder applies EXIF orientation (including swapped intrinsic dimensions)
and normalizes supported RGB/gray ICC profiles and declared color spaces to
sRGB before generating variants. Unsupported ICC color models retain the
original; test specialty/HDR color workflows before production deployment.
Remote image fetching is outside the framework.

### CSS background previews

With CSS compilation enabled, explicitly add a second background layer using
`tiss-placeholder()`. It resolves relative paths like `url()` in the source
stylesheet and uses the same `[images]` placeholder setting and per-image
overrides as HTML images.

```css
.hero {
    background-image: url("/images/hero.webp"), tiss-placeholder("/images/hero.webp");
    background-size: cover;
    background-position: center;
    background-repeat: no-repeat;
}
```

The compiler replaces the function with the generated preview URL (or
`none` when no safe preview is available). The full image stays above
the preview, retains its original resolution and animation, and loads
normally without JavaScript. Specify a single quoted local public path,
without query strings or fragments. No automatic extra layers are added to
unmarked CSS. Keep both layers aligned and use a fully covering opaque
foreground image; the preview remains a background layer behind it.
Imported stylesheets track their referenced previews independently of
asset fingerprinting, so changed, added or disabled previews invalidate
only affected compiled entries.

For an above-the-fold background whose original image is needed immediately,
put `{{ image_preload('/images/hero.webp') }}` in the page or layout's head.
It emits a standard high-priority image preload for the same original URL
used by compiled CSS, including the content fingerprint when enabled. Use
it selectively for critical backgrounds, not for every image or a responsive
`image-set()` that might select a different resource.

### Automatic HTML image optimization

Set `images.auto = true` with image optimization enabled to enhance ordinary local `<img src="/photos/example.jpg">` elements, including HTML generated from Markdown, layouts and fragments. The framework adds responsive `<picture>` sources and intrinsic dimensions, preserves authored attributes and explicit width/height, honors `loading` and high fetch priority, and uses an authored `sizes` value when present. Existing pictures, authored srcset, external URLs, query/fragment URLs, and tags with `data-no-optimize` or `data-optimize="false"` are left alone. Per-source overrides still apply. Animated originals are preserved. Only pages that actually depend on changed image variants invalidate; root-relative assets work in fragments, while relative paths are resolved for full documents. Wrapping images can affect CSS child selectors, so auto mode is opt-in.

### Redirects and custom not-found pages

An optional `redirects.toml` in the site root:

```toml
[[redirects]]
from = "/old-article"
to = "/articles/new"
status = 301
preserve_query = true
require_target = true

[[redirects]]
from = "/legacy"
to = "/new"
status = 308
```

Redirects are exact, same-site paths only (no external URLs or chains). Source aliases with a trailing slash compare identically; targets use the site's canonical slash policy for generated pages. Defaults are 301, preserve query, and require a managed target file. A restored concrete page/public file or explicit Axum route wins; runtime pages that actually resolve also win. Missing guarded targets are skipped with a build warning and checked again when serving. `require_target=false` allows an intentional internal dynamic destination. The server reloads the effective redirect map after a successful build, and exports it to `dist/_next-rust/redirects.json` for deployment tooling. External static hosts need equivalent HTTP redirect rules. Edits to the policy do not rerender ordinary pages.

Create `app/not-found.html` (and optional `app/not-found.json` data) to build a custom `dist/404.html`, wrapped by the root layout if present. The built-in server returns it with HTTP 404, no-store and noindex for missing page requests and supports HEAD. The error document is not a page route or a sitemap/prefetch entry. Explicit API handlers own their errors; ordinary missing asset requests do not receive a branded document. Use root-relative resource/navigation URLs in the error template and its layout because a 404 is displayed at the requested missing URL. Static hosts can use 404.html as their error document.

### Programmatic request middleware

With a compiled native backend using `tisser::app!`, optionally create
`app/middleware.rs` (at the root of the app directory):

```rust
use tisser::middleware::Request;
use tisser::axum::response::{IntoResponse, Redirect, Response};

pub async fn middleware(request: Request) -> Option<Response> {
    match request.path() {
        "/old" | "/old/" => Some(Redirect::permanent("/new/").into_response()),
        _ => None,
    }
}
```

The hook can inspect the method, URI (including query) and request headers,
and may asynchronously return any Axum response. `None` continues normal
dispatch; `Some(response)` short-circuits before API handlers, static files,
runtime pages or declarative redirects. Middleware responses are no-store,
and receive the same security defaults as other native responses. The
unchanged pass-through path preserves normal routing and caching. Register
the same hook explicitly with `Builder::with_request_middleware` if not
using file discovery.

Middleware runs only on requests reaching the native app, not during builds
or on plain static hosts. Keep `redirects.toml` or equivalent host rules for
static exports. This hook handles request-head decisions; for body handling,
or response postprocessing use your application-owned Axum middleware. For explicit local HTML rewrites, see [advanced delivery](docs/rendering-and-delivery.md#explicit-local-rewrites). Do not rely on this hook to protect already-public static
exports or bypass application authorization. When a decision depends on
the caller, ensure downstream responses cannot be served from a public
cache without consulting that decision. Dev-only reload endpoints are not
application routes.

### Inherited route guards

The three compiled file conventions serve different purposes:

| File | Purpose |
| --- | --- |
| `app/.../params.rs` | Build-time data for the dynamic route in its folder |
| `app/middleware.rs` | Site-wide request decisions before dispatch |
| `app/.../guard.rs` | Application-owned authorization for the physical route subtree |

For example, group members-only endpoints without adding a URL segment:

```text
app/
  middleware.rs
  (members)/
    guard.rs
    library/[slug]/
      params.rs
      page.html
    updates/page.html
    account/page.html
    admin/
      guard.rs
      dashboard/page.html
    api/profile/route.rs
```

The generated native application calls `tisser_codegen::app::generate()` and
`tisser::app!(builder)`, just as for colocated params. A guard exports
`pub async fn guard(request: tisser::guard::Request) -> tisser::guard::Decision`.
It returns `Decision::Allow` explicitly, or
`Decision::Deny(response)` (the convenience `Decision::deny(...)` accepts an
Axum `IntoResponse`). Reuse your own authorization function by re-exporting
it from a file, for example:

```rust
// app/(members)/guard.rs; require_member is application-owned.
pub use crate::access::require_member as guard;
```

The request head provides method, URI, path and headers. The framework
does not implement credentials, session management, role checks or an
authentication system. Guards on a matched file-based page, fragment or
API endpoint run from the outer physical ancestor to the innermost scope;
the first denial stops dispatch. A guard does not execute during a build,
fixture render or internal ISR regeneration. It does execute before every
authorized request receives protected content, including cache hits.

| Rendering mode | Unguarded | Guarded |
| --- | --- | --- |
| `use static` (default) | Public prebuilt HTML in dist | Private prebuilt HTML in the active generation's sibling private directory |
| `use incremental` | Public-content ISR | Shared internal ISR after a successful guard |
| `use server` | Request-time HTML | Guard, then fresh request-time HTML |

Protected static HTML is generated from the ordinary params/data providers
at build time and incrementally reused like public HTML. Its assets are
still ordinary public assets. Both trees commit together under the same
atomic generation; the protected tree is never included in `dist/`.
Guarded static requests read that private artifact after the guard rather
than calling runtime data providers. Report counts distinguish public and
private pages/fragments.

A guarded incremental directive (or explicit ISR config) is an opt-in to
**identical content for all authorized visitors**, not a per-user cache.
The guard runs first, then signed-in requests can reuse the shared URL-keyed
cache. Cookie/Authorization headers no longer automatically bypass that
guarded cache; query, HTMX, Range and no-cache policies still do. Never put
personalized data in guarded static or shared ISR output. Use server rendering
or guarded application APIs/fragments for per-user information; the ordinary
runtime-data provider still receives route pattern and params, not the full
request.

Guarded responses are `Cache-Control: no-store` and `X-Robots-Tag: noindex`.
Guarded framework-rendered HTML is excluded from public sitemap/prefetch
inventory, HTMX history and framework persistent-shell decoration. For HTML
returned by custom handlers, the application owns client-side history behavior. The renderer refuses includes
that cross into a different or stronger guarded scope. Public output
conflicting with a guarded runtime pattern is rejected; a guarded root
cannot publish a custom root not-found.html as the public 404.

Adding guard.rs requires recompiling the native app and rebuilding; a
standalone build or outdated registration fails rather than silently
publishing protected pages. A no-build startup checks the published guard
scope inventory and private artifact integrity. Existing copies of HTML
that were previously published publicly cannot be made private retroactively.
Do not deploy a public export of formerly protected material.

Scope covers framework-discovered endpoints, not arbitrary custom Axum
routes or assets under public/. Global middleware runs first and can
short-circuit; do not serve protected content from that hook. Direct
requestless runtime-page/fragment renderer helpers refuse guarded routes or
templates. For a manually mounted API use application-owned Axum policy.
Static hosts cannot execute guards; deploy guarded routes with the native
server and the complete protected publication.

#### Inspect guarded routes

```bash
tiss guards          # human-readable source inventory
tiss guards --json   # machine-readable inventory for scripts and agents
```

The command lists each guarded page, fragment (including named fragments)
and file-based API endpoint, its logical URL pattern(s), source file and
outer-to-inner guard chain. Route groups are omitted from URL patterns but
retained in source paths. HTML patterns use bracket notation (independent
of trailing-slash configuration); API paths match the generated Axum
registrations, including optional catch-all aliases. It also lists guard
files that cover no discovered endpoints.

This is a read-only source inventory: it does not compile the backend,
call application functions, expand dynamic parameters, read private page
data or publish a build. It reports declared coverage, not proof of runtime
authorization or compiled registration validity. Custom Axum routes and
authorization implemented in middleware or handlers are outside its scope.

### Metadata and sitemap

Enable `metadata.enabled` and add optional `metadata.json` declarations anywhere along the app directory hierarchy. Parent settings merge into child settings; per-record `data.metadata` and the Rust hook override inherited keys. `data.title` is used by default. `title_template` uses `%s`. Supported fields: `title`, `description`, `canonical`, `robots`, `open_graph` (`title`, `description`, `image`, `image_alt`, `url`, `kind`), `twitter` (`card`, `title`, `description`, `image`), `icons` (URL list), `structured_data` (JSON-LD), and `prefetch`; sitemap-specific fields are described below. The renderer inserts metadata into the initial document head, replacing managed tags; an existing layout need not have a special placeholder. Root-relative URLs become absolute when `site.base_url` is set. The resolved metadata is also available as template `metadata`. Example:

```json
{
  "title":"Rust guide",
  "description":"Learn Rust",
  "open_graph":{"kind":"article","image":"/demo/banner.png","image_alt":"Demo banner"},
  "last_modified":"2026-12-07"
}
```

### Audit the published sitemap and metadata

```bash
tiss build
tiss seo-audit
tiss seo-audit --strict
```

`tiss seo-audit` reads the existing `dist/` without rebuilding or invoking the
app. It checks the XML sitemap and any local partitions for invalid or duplicate
URLs, missing partition files, redirects, `noindex` pages, and disagreement
with rendered canonicals. It also checks sitemap hreflang self-links and
reciprocal links for same-origin alternates. [Sitemap protocol](https://www.sitemaps.org/protocol.html) ·
[Localized URLs](https://developers.google.com/search/docs/specialty/international/localized-versions)

The HTML audit checks titles, meta descriptions, and canonical links on the
pages in `dist/`. Missing or shared titles and descriptions on indexable
canonical pages are warnings. Fragments and the 404 document are excluded
from the HTML scan. [Title links](https://developers.google.com/search/docs/appearance/title-link) ·
[Meta descriptions](https://developers.google.com/search/docs/appearance/snippet)

Errors exit nonzero. Use `--strict` to also fail on warnings. The command
uses only local files, so a sitemap URL with no corresponding file is reported
as unverified. Live status codes, response headers, and runtime-only HTML
require a crawl of the served site.

### Sitemap policy: opt-in by default

Enable `sitemap.enabled` with `site.base_url` to emit `dist/sitemap.xml`. The optional root `sitemap.toml` controls inclusion independently of HTML generation. **The default is `mode = "opt-in"`, including when no policy file exists.** `mode = "opt-out"` includes all eligible generated pages unless explicitly excluded.

```toml
# sitemap.toml
mode = "opt-in"
include = ["/", "/about/", "/catalog/cedar/"]
exclude = ["/account", "/drafts/article/"]

[[pages]]
path = "/catalog/cedar/"
include = true
initial_last_modified = "2026-12-07" # known starting date; subsequent changes advance it
images = ["/images/cedar.jpg"]
alternates = { en = "/catalog/cedar/", fr = "/fr/catalog/cedar/" }
priority = 0.8     # optional protocol hint; Google ignores it
changefreq = "weekly"

# An explicitly known public URL not emitted by the static builder:
[[pages]]
path = "/reports/latest/"
manual = true
last_modified = "2026-12-07" # authoritative override, not an invented build timestamp
```

Paths are exact root-relative URL paths, not prefixes or glob patterns. Slashless/trailing-slash spellings are equivalent for selection, and a generated page's direct `index.html` URL shares its identity for exclusion and deduplication. Explicit local page decisions (`metadata.sitemap` or the page-local `sitemap.toml`) override conflicting global include/exclude declarations, with a build warning. Within the global policy, exclusion wins over inclusion. An actual or declared `noindex` remains a hard exclusion. Declared or rendered robots/googlebot/bingbot `noindex` directives exclude known pages. Exclusions apply to concrete and same-origin canonical paths (an explicitly opted-in local page can override a global exclusion); fragments, assets, and framework-generated file URLs cannot be re-added as manual entries. A stale include path doesn't manufacture a URL; `manual=true` is required for a deliberately listed custom/runtime URL and the application owner must ensure it exists and is publicly indexable.

**Per-page configuration:** place `sitemap.toml` beside `page.html`:

```toml
# app/about/sitemap.toml
include = true
initial_last_modified = "2026-12-07"
# last_modified = "2026-12-07" # optional authoritative override
# images = ["/images/about.png"]
# alternates = { en = "/about/", fr = "/fr/about/" }
```

Or use the page's `metadata.json` / a concrete `params.json` row's `metadata` object:

```json
{
  "sitemap": true,
  "sitemap_initial_last_modified": "2026-12-07",
  "sitemap_images": ["/images/about.png"],
  "sitemap_alternates": {"en": "/about/", "fr": "/fr/about/"}
}
```

`{"sitemap": false}` excludes a page. Sitemap inclusion and entry fields are not inherited from ancestor layouts or global metadata defaults; a page-folder declaration for a parameterized template applies to its generated rows, with concrete row declarations available. When a local and global entry conflict, the local entry takes precedence and the build emits a warning. Entry values are resolved page-local `sitemap.toml` > page/row metadata and Rust metadata hook > central `[[pages]]` > automatic inference. Local explicit exclusion wins within page/row declarations; noindex always excludes. Metadata-only sitemap declarations work with HTML metadata disabled. Unlike metadata used in a rendered HTML template, the two sitemap-specific TOML files do not affect HTML fingerprints. Changing them regenerates only relevant XML outputs.

**Enrichment settings** in `tisser.toml`:

- `lastmod = "auto"` (default): preserve observed per-page dates in the build manifest; advance only when primary rendered content, emitted SEO metadata, or referenced original local image bytes change. Full rebuilds, shared layout-only changes and responsive image variant settings do not reset dates. The heuristic treats primary markup edits as changes; it is not a semantic understanding of content. Unknown first-build dates are omitted rather than invented. `initial_last_modified` seeds unknown history once, while `last_modified` is an authoritative manual override. Keep the build manifest across builds; use explicit dates or seeds for imported content. `"explicit"` emits only explicit dates, `"off"` emits none. Dates must be ISO date or RFC3339.
- `images = true`: discover deduplicated original same-origin `<img src>` URLs in primary content, not every responsive derivative or shared layout image. Explicit `images` lists (including an empty list) override discovery and may name an explicitly configured CDN; the framework doesn't fetch remote images. Excluded paths are not emitted as same-origin image references.
- `hreflang = true`: emit declared language alternatives only; no automatic guessing of translations. Opt each same-origin translation into the sitemap independently, since otherwise its alternate link is omitted. External declared translations are supported. Use reciprocal alternate mappings, including the page itself. Supported optional metadata keys are `sitemap_images`, `sitemap_alternates`, `sitemap_priority`, `sitemap_changefreq`, `last_modified` and `sitemap_initial_last_modified`. Manual hints `priority`/`changefreq` are optional and [ignored by Google](https://developers.google.com/search/docs/crawling-indexing/sitemaps/build-sitemap).
- `max_urls` sets chunk size for sitemap indexes (protocol limits enforced); `robots = true` creates `robots.txt` with the sitemap location.

`dev` watches central and page-local sitemap files. Excluding a URL affects discoverability in the sitemap, **not access control, authentication, robots meta output, or guaranteed deindexing**. The sample site explicitly selects its existing public pages, seeds their known initial content dates, and opts `/features/` in with its local file. New routes stay excluded until selected.

### Link prefetch

Prefetch is optional (`enabled=false` by default). **Once enabled, ordinary links prefetch automatically by default—no attribute changes required.** Configure link selection and target policy separately:

```toml
[prefetch]
enabled = true
mode = "opt-out"        # normal anchors are eligible; opt-in mode requires data-prefetch
route_mode = "opt-out"  # all eligible concrete static targets unless excluded
include = []            # explicit paths for route_mode="opt-in"
exclude = ["/account/", "/internal/"]
exclude_noindex = true   # set false when the developer wants noindex pages eligible
hover = true
focus = true
viewport = false
hover_delay_ms = 80
respect_save_data = true
skip_slow_connections = true
max_entries = 8
max_concurrent = 2
ttl_seconds = 300
manifest_refresh_seconds = 5
revalidate_on_click = false # opt in to a server round trip before reuse
max_document_bytes = 524288
max_total_bytes = 2097152
```

```html
<a href="/catalog/">Ordinary link, prefetched in opt-out mode</a>
<a href="/account/" data-prefetch="false">Never prefetch this link</a>
<a href="/catalog/" data-prefetch>Explicit opt-in link</a>
```

`mode="opt-in"` requires the attribute; `mode="opt-out"` needs no changes to ordinary anchors. Only pages with links eligible under the selected link mode load the client script. `route_mode="opt-in"` selects concrete targets via `include` or page `metadata.prefetch:true`; `route_mode="opt-out"` allows all eligible static targets. An exact path in `exclude` or `metadata.prefetch:false` explicitly denies the target. `exclude_noindex` controls whether declared/rendered robots noindex excludes a target, independently of sitemap policy. Developers decide which pages are private by explicit exclusion; the framework doesn't infer privacy from URL names or equate sitemap exclusion with privacy. Runtime-only routes, other origins, query/fragment links, downloads, and HTMX action requests are not automatically prefetched; do not overlap static allowlisted URLs with private/mutating custom handlers.

Hover intent includes a configurable delay and cancellation when the pointer leaves before scheduling; focus and viewport triggers are switchable. Configurable connection checks respect save-data and slow connections by default. Per-document and total byte limits estimate the size of uncompressed generated HTML (0 disables that limit); entry/concurrency/lifetime limits bound speculative candidates. The lightweight generated script embeds trigger policy. It reads a small
deployment revision on demand and periodically while visible speculative
entries remain. It retains the allowlist across compatible shell navigation
and fetches it again only when the revision changes. The revision covers the
eligible HTML content hashes (including same-size edits), allowlist and policy.
A changed or inaccessible revision invalidates speculative entries.
Tisser's native server attaches a verified publication token to static HTML.
Compatible shell navigation may retain these public documents for
`ttl_seconds` (five minutes by default), with bounded least-recently-used
eviction and background invalidation. A click can reuse its entry locally
while the publication token remains known. Set `revalidate_on_click=true`
when every prefetched click must check the server first. Private, no-store and
explicit no-cache responses cannot use this version-bound cache.
Native serving returns the revision, manifest and prefetch script with
`Cache-Control: no-store`. The script URL includes a code revision to bypass
cached older runtimes during upgrades. Configure equivalent rules on external
hosts for `/_next-rust/prefetch-version.txt`, `/_next-rust/prefetch.json`
and `/_next-rust/prefetch.js`. Browser-managed native prefetch caches and
responses without the verified publication token follow HTTP freshness. In Chromium-compatible browsers, native document [Speculation Rules](https://developer.mozilla.org/en-US/docs/Web/API/Speculation_Rules_API) allow genuine prefetch reuse; other browsers use `<link rel="prefetch">`. Browser cache policy and timing can still cause a normal request/revalidation. No custom SPA navigation or service worker; links work with JavaScript off. Trigger, connection, target or budget updates rebuild only generated prefetch assets; a link-mode change rerenders only pages whose script-inclusion decision changes. Disabling prefetch removes its generated files.

## Incremental caching

The build engine is independent of Axum (`src/build.rs`). It uses BLAKE3, Rayon and a persistent manifest (`.next-rust/manifest.json`). The plan for each page includes its own URL, parameter record and ancestor layout list. Rendering observes the actual HTML template dependencies, including includes and missing optional includes. Output content hashes detect missing or modified artifacts. Consequently:

- Unchanged pages, fragments and assets are not rendered or rewritten.
- Adding a source page or one data record builds only that concrete output.
- Shared template/layout edits rebuild their dependents, not unrelated pages.
- Deleted routes remove only tracked outputs; unrelated files are not wiped.
- A builder implementation/dependency revision invalidates previously generated HTML.

Builds detect available CPU workers and memory automatically, accounting for host headroom and Linux container memory limits. `tiss build --memory-limit 2GiB` (also available for `check`) sets an upper bound on the automatic memory budget. Sizes accept bytes (`B`), `KiB`, `MiB`, and `GiB`; a bare integer means MiB. The library equivalent is `Builder::with_build_memory_limit(bytes)`. `RAYON_NUM_THREADS` can further restrict framework Rayon workers. Publication uses up to eight independent I/O workers for per-file and bottom-up directory synchronization, with concurrency limited by the current build memory headroom. Each worker handles one path at a time, and publication waits for all required sync operations. A tight budget falls back to serial synchronization. Some codecs use internal threads. Collection loads adapt within their configured maximum batch size, independent image sources and rendering jobs are admitted according to estimated working sets, and compression streams through bounded buffers. The build report includes the effective limit, observed RSS, template loads and per-phase timings. Memory estimates guide scheduling and early errors when a job cannot fit. External providers, codecs, and other processes can allocate independently, so use a container or OS memory limit when hard enforcement is required. Build hooks can inspect `ctx.resources.workers()`, `memory_limit_bytes()`, `available_memory_bytes()` and `require_memory(bytes, operation)` to budget application work.

The builder holds the site build lock across discovery, evaluation and publication. Rendered files are staged on disk, and the previous complete site remains live until the entire next generation and its manifest are ready. A single directory-link switch activates the new generation. The persistent manifest and collection checkpoint belong to that generation. Unchanged builds do not create a new generation. Image variants and generated sitemap/prefetch files are separately cached and counted. A warm build in strict mode enumerates inputs and outputs. The optional persistent file-identity index reuses app/public/output directory inventories if all directory stamps match, avoids reading/hashing unchanged public files and verified outputs, and skips redundant staged-copy hashing when the source and independent copy identities remain verified (device, inode, size, mtime and ctime). Changes to directory entries fall back to full discovery; file contents are still checked independently of the directory listing. Lazy asset bytes are materialized only when needed for a dirty output/image. Set `[cache] incremental_index=true` to opt in on a trusted high-resolution local filesystem. Strict hashing is the default, and is required on untrusted/coarse/network filesystems: nonzero nanoseconds alone cannot prove timestamp precision. Unsupported file identities and changed stamps fall back to content verification. A full build always reads actual inputs. This is independent of HTTP caching. Reported Index counts show the fast path. Route enumeration is still O(number of routes); there is no external watching or assumption that an unreported external change cannot occur. A site's Cargo.lock and optional `.with_build_revision("my-renderer-v2")` participate in invalidation. Shared parameter records and a capped reusable key-serialization buffer avoid unnecessary data copies. Collections keep their payloads in content-addressed private cache files. With the optional file-identity index, verified unchanged collection payloads can reuse their stamps; rendering still verifies payload content on access. The build reuses bounded compiled template environments across renders while tracking each page’s actual dependencies and checking route access on each template lookup. The render worker pool writes completed outputs to a temporary disk workspace. The default build report includes the prepare, render and publish timings, output counts and grouped reasons for rebuilt outputs.

For Linux sites on Btrfs, set `[cache] generation_snapshots = true` to create public
generation subvolumes and snapshot the previous complete public output. Unchanged
files share extents while each generation owns an independent writable tree.
The snapshot transaction is durable before publication; newly written or removed
paths and their directories are synchronized before the atomic dist switch.
Private artifacts, manifests and generation leases retain their normal lifecycle.
The `btrfs` command from btrfs-progs is required for the optional optimization.
Unsupported filesystems, missing commands and inventories with nested subvolumes
or mount points use the ordinary copy/reflink path. Static export still contains
ordinary files. The publication timing indicates when a snapshot was used.
Compression also shares representations across routes with the same verified
content hash and encoder settings, while each route retains its own file.
Render timing reports the number of encodes, shared representations and
revalidated link documents.


### Atomic publication and recovery

`dist/` points to the active directory under `.next-rust/generations/`. Each generation contains its own private `manifest.json`, its public `dist/` and a reference to the previous generation. The familiar `.next-rust/manifest.json` path resolves to the active manifest. In existing projects, use `/dist` in `.gitignore` so both an ordinary directory and the managed link are ignored. Build errors leave the active generation intact; an abandoned render workspace or unpublished generation is reclaimed on a subsequent successful build. Files from the previous publication are copied independently so in-place edits of the active exported files do not mutate the backup. Unmanaged files in the output are preserved, unless they conflict with an output that must be generated. Active HTTP requests can retain their generation until they finish.

For recovery, retain the entire previous generation (including its manifest), identified by the `previous` file beside the active generation's manifest. Serve or copy the previous generation's `dist/` contents to recover a static deployment. Keep the private cache outside public hosting. Native applications use one Builder for serving and rebuilding so the runtime templates, cache metadata and static publication advance together. A standalone static-file server resolves the active link each request.

Atomic directory migration requires a filesystem supporting an atomic directory exchange (Linux or Apple platforms), and subsequent publication requires atomic replacement of a directory link. Existing ordinary `dist/` directories are exchanged into the retained previous generation on the first successful build. An unsupported filesystem/platform reports an error while preserving the old publication. Missing or corrupt managed manifests require restoring a complete generation or rebuilding into a clean export; individual collection payloads can be recovered automatically.

### Build lifecycle and backend-triggered rebuilding

Rust applications can prepare external content and refresh their own indexes through optional callbacks:

```rust
let builder = Builder::new(".")
    .before_build(|ctx| {
        // Read your CMS/database/vault, prepare input data or public assets.
        Ok(())
    })
    .after_build(|ctx, report| {
        // Publish your application index after static files are published.
        println!("{} pages built", report.pages.built);
        Ok(())
    });

// In an authenticated Rust backend handler or scheduled job:
let report = builder.rebuild(BuildMode::Incremental).await?;
```

Callbacks run in registration order under the site's build lock. Before callbacks execute before configuration and input discovery; failure prevents new framework output publication. After callbacks execute after the successful artifact/manifest/runtime snapshot publication, even for a no-op build. Failure returns a `PublishedBuildError` (available via anyhow downcast, containing the successful report); it does not roll back published files or other application side effects. A subsequent successful rebuild runs the callbacks again. Callbacks must not recursively trigger a build of the same site. When using the existing app/public dev watcher, callbacks should write generated inputs only when their bytes change, otherwise their own file events can trigger repeated rebuilds. Backend-triggered rebuilds do not require a watcher.

`rebuild(BuildMode::Full)` requests a full build; `try_rebuild(mode).await?` returns `None` immediately when a rebuild on the same Builder's clones is in progress. Async builds use a blocking worker and are serialized across clones; cancelling an awaiting caller does not cancel the started publication or release its gate prematurely. Other Builder instances remain protected by the existing filesystem lock. Use the same Builder clone in your Axum application and trigger rebuilds only from your own authorized endpoints or backend jobs. There is no built-in public rebuild HTTP endpoint or external-directory watcher. External content format, import and indexing are owned by the application.

### Preload local fonts

Use `font_preload()` in a page or layout's head for the local font files that
are needed for the initial paint. Keep their normal `@font-face` declarations
in CSS; the helper emits a font preload with the anonymous CORS mode browsers
use for CSS fonts.

```html
<head>
  {{ font_preload('/fonts/body.woff2') }}
  <link rel="stylesheet" href="/site.css">
</head>
```

The helper accepts root-relative public WOFF2, WOFF, TTF and OTF paths. When
asset fingerprinting is enabled, the preload uses the same versioned URL as
compiled CSS and participates in incremental dependency tracking. Declare only
fonts used in the initial viewport, since preloads compete for bandwidth.

### Browser and asset caching

Enable `[cache] enabled = true` to generate content-addressed copies of selected file types and rewrite resource URLs in rendered HTML (script, stylesheet, image, media, preload and icon references). The original names still work. Changing an asset updates its own hash and references in dependent HTML and compiled CSS. Ordinary navigation links are preserved. HTML with an explicit `<base>`, absolute external URLs, internal dependencies in uncompiled CSS/JavaScript, and hand-authored `srcset` are left unchanged. Relative CSS/module imports still work because copies live next to originals. Those mutable assets revalidate. Enable the native CSS and JavaScript compilers for dependency-aware bundles.

The Axum `with_site` integration sends per-file content-hash ETags, supports conditional GET/HEAD with ETags (timestamp validators are deliberately omitted to avoid stale same-second edits), and gives fingerprinted assets and image variants a configurable immutable lifetime (default one year). HTML and original asset URLs default to `max-age=0, must-revalidate`; increase `html_max_age` or `unversioned_max_age` only if stale responses for that duration are acceptable. API handlers own their own caching policies; request-time pages remain `no-store`. Old ordinary fingerprinted assets and JS chunks are retained for a configurable grace period (seven days by default, zero to remove on the next build). Obsolete optimized image variants are removed on the next successful build instead. Only public files belong in this cache; retained versions are still public until removed. For a static export, configure equivalent HTTP headers and deployment retention at your host. `cache.extensions` controls fingerprinted extensions. Disable fingerprinting independently with `fingerprint_assets=false`.

## File-based Rust API routes

A native backend project can automatically register `app/api/**/route.rs`. Unlike templates, Rust handlers are compiled by Cargo, so the standalone CLI alone serves static output and does not compile API source at request time.

From an installed CLI, create a backend-enabled project with the local framework source:

```bash
tiss init my-site --yes --backend --htmx --framework-path /absolute/path/to/tisser
cd my-site
cargo run
```

The starter uses Tisser at runtime and the lightweight `tisser-codegen` crate in `[build-dependencies]`. It calls `tisser_codegen::app::generate()` from `build.rs` and initializes the configured builder and automatically discovered router with `let (builder, router) = tisser::app!(builder);`. The older `tisser::api::generate()` and `tisser::api_routes!()` remain supported for API-only registration. Each file exports a method router. Example `app/api/status/route.rs`:

```rust
use tisser::axum::{Json, routing::{get, MethodRouter}};
async fn status() -> Json<&'static str> {
    Json("ok")
}
pub fn route() -> MethodRouter {
    get(status)
}
```

This maps to `GET /api/status` automatically. Add methods using `.post(handler)`, `.put(handler)`, etc. `app/api/items/[id]/route.rs` maps to `/api/items/{id}`, accessible with Axum's `Path` extractor; terminal catch-all and optional catch-all parameters are supported. API routes do not generate static pages or enter the sitemap. The router can be combined with normal Axum routes and middleware. The installed CLI's `tiss dev` command recompiles and restarts the backend after successful Rust source changes, and incrementally rebuilds templates/assets. All shared backend commands retain the application's registered providers and routes.

## HTMX, static and dynamic

The example homepage uses a static fragment:

```html
<button hx-get="/fragments/welcome/fragment.html" hx-target="#result">Load</button>
<div id="result"></div>
```

It works on static hosting too. HTMX **2.0.11** is included locally in `public/vendor/` under its upstream license (from the official `htmx.org` package); no CDN or frontend build is required. To add request-time operations, compose your Axum router with `tisser::server::with_static_files`. `Renderer::load` reads the application's templates; `Renderer::fragment` renders one without page layouts using request-specific data. See [`examples/with_api.rs`](examples/with_api.rs), which serves a dynamic `/api/status` HTML fragment alongside static pages:

```bash
cargo run --example with_api
```

A page can use `<button hx-get="/api/status" hx-target="#result">Refresh</button>`. This endpoint requires the Rust backend; static hosting alone can't execute it. Application handlers are responsible for their own authentication, authorization, validation and state. The example is an in-memory demonstration, not a production API.

## Environment variables: private by default

Server configuration and public browser configuration are **separate**. The
framework never forwards the entire process environment to a template or JS.

- `.env` and `.env.local`: private server values. Read with
  `builder.backend_env()?` (or `BackendEnv::load(site_root)?`). Process
  overrides win, then `.env.local`, then `.env`. The framework does not
  mutate process-global environment settings.
- `.env.public`: explicitly declares literal `PUBLIC_*` values intended
  for all visitors. `.env.public.local` can override declared keys, and
  deployment process values override **only** explicitly declared keys.
  The optional `[env] public = ["PUBLIC_SITE_NAME"]` list can declare keys
  without putting values in the file. No private-file lookup or interpolation
  is performed for public variables.
- In an HTML template: `{{ public_env.PUBLIC_SITE_NAME }}`.
  In compiled browser JS/TS: `import.meta.env.PUBLIC_SITE_NAME`.
  JS requires direct access to a declared, populated key; no whole-map or
  computed access. These values are **public**, including in the static build
  and its manifest. Changing one value invalidates only outputs that use it.
- Never copy passwords, API secrets or signing keys into `public/`, site
  data or the frontend source graph. Environment files are rejected from the
  published tree; the native server refuses to serve environment paths.
  Keep private files out of Git and publish only `dist/`. Serve a trusted application-owned output directory; the server also rejects environment paths and symlinks along static request paths.

```rust
let settings = builder.backend_env()?;
let database_url = settings.require_secret("DATABASE_URL")?;
// Pass database_url.expose_secret() only to a server-side database API.
```

## Optional native JavaScript and TypeScript

Enable the Rust-native Rolldown/Oxc compiler at installation or in Cargo:
```bash
cargo install --path . --locked --features javascript
```
```toml
# For a Rust backend depending on the framework
tisser = { path = "../tisser", features = ["javascript"] }
```

In the site's `tisser.toml`:
```toml
[javascript]
enabled = true
source_dir = "frontend"
minify = true
target = "es2022"
sourcemaps = false
tree_shake = true

[javascript.entries]
"scripts/site.js" = "site.ts"
"scripts/counter.js" = "counter.tsx"

[javascript.loaders] # explicit, supported asset extensions
txt = "text"
svg = "file"
woff2 = "file"
```

A template loads `<script type="module" src="/scripts/site.js"></script>`.
The builder rewrites this logical URL to a versioned ESM entry. The logical
URL also exports that entry for backend-authored HTML and module callers.
Imports stay within the isolated browser sources and the project's installed
`node_modules`. JS, TS, JSX and TSX are compiled to browser JS; TS syntax
is erased by the native compiler. Optional project-local type-checking is
described below. Packages are optional; native compilation does not require
Node. The init wizard may install selected packages. Use your preferred package manager
if your frontend imports third-party packages. Use ordinary ES module imports
and `import("./feature")` for shared and lazy-loaded chunks. Source maps are
optional and omit embedded original sources. Set `tree_shake=false` if a
project deliberately needs to retain unused module exports. Explicit asset
loaders support `text`, `file` (hashed emitted assets), `data-url`,
`base64` and `binary` for supported image, text, font, media or Wasm
extensions. Imports remain inside the isolated frontend/package graph, and
environment files and arbitrary extensions remain excluded.

### Optional project-local tools

```toml
[tooling]
typecheck = true
tsconfig = "tsconfig.json"
tailwind = true
tailwind_input = "frontend/styles/tailwind.css"
typescript_emit = false # true only for standalone tsc-based TypeScript projects
```

Install the selected local packages (`typescript`, `tailwindcss` and
`@tailwindcss/cli` as needed) using npm or Bun. Tisser invokes the project-local
executables; type errors fail the build when type-checking or TSC emission is
selected. Tailwind generates `/tailwind.css` and TSC emission generates
JavaScript assets in staging, not in the authored `public/` directory. Built
assets go through the usual dependency-aware pipeline. The native compiler
does not execute project TS code at build time. Project tooling settings and
dependencies are trusted application code.

The cache records the browser graph's actual module files and used public keys,
plus file inventory and resolution settings. Changing HTML alone skips the
compiler; changing one dependency recompiles the graph and publishes only added
or changed artifacts, with stable unrelated chunk and entry IDs. Pages referencing
changed entries are rebuilt; other pages reuse their HTML. Cached immutable
chunks follow the configured retention policy. The default HTML/HTMX profile
does not compile or depend on Rolldown/Oxc.

### React islands and HTMX

React may own a component island in a static page while HTMX controls markup
outside the island. Install React dependencies if needed, import them in a JSX
or TSX entry, and mount the component with React's browser API. React SSR is not
required. The checked-in legacy esbuild example is still available separately.

## Optional native CSS compiler

The `css` Cargo feature is included by default (`--no-default-features`
opts out). Enable `javascript` in addition if you want both compilers.
CSS uses the Rust-native
Lightning CSS compiler, independently of JavaScript or Node.js.

```toml
[css]
enabled = true
source_dir = "styles"
minify = true

[css.targets] # Optional minimum browser versions; omit for modern CSS
safari = "13.1"
firefox = "90"
chrome = "90"

[css.entries]
"assets/site.css" = "site.css"
"admin.css" = "admin.css"
```

Use ordinary `<link rel="stylesheet" href="/assets/site.css">` tags. The
compiler bundles local `@import` dependencies in cascade order, including
media, supports and layer conditions. It optionally minifies CSS and applies
browser-target compatibility transformations and vendor prefixes. With
`minify = false` output is formatted; configured targets may still transform
and combine declarations. External HTTP(S) and data imports stay external
and are never fetched during builds. External imports are allowed at the start
of the entry stylesheet before local imports. Repeated or cyclic local imports
within an entry are rejected to avoid changing cascade order; different
entries can share the same dependency.

Source files are scoped to the configured directory; local imports may not
escape it, follow symlinks, access hidden files or import non-CSS sources.
Relative `url()` paths resolve from the source file's location in a virtual
public root: `styles/parts/card.css` with `url(../images/card.png)` refers to
`public/images/card.png`. With public asset fingerprinting enabled, local
resource URLs in compiled CSS use the same content-addressed paths as HTML,
including URLs in `image-set()` and font declarations. Query strings and
fragments are preserved. Remote, data, fragment-only and untracked resource
URLs retain their usual behavior. Use absolute URLs in custom properties with
ambiguous relative resources. Stylesheets are not copied from `styles/` to the output directly.
For already published CSS, use `source_dir = "public"` with identical
entry URL/source names; the compiler replaces only those published entries,
leaving authored files and other public assets unchanged.

Each entry is cached using its actual imported sources, referenced public
asset versions and compiler settings. Editing an imported stylesheet or
changing, adding or removing a fingerprinted resource recompiles only entries
depending on it;
only pages referencing changed output hashes rebuild. The logical CSS URL
and a content-hashed version are published, integrated with HTTP caching and
optional Brotli/gzip. Existing immutable asset retention applies. A missing
or invalid import fails the build before publication. CSS imports are for
ordinary CSS; CSS Modules, Sass and Tailwind processing are separate concerns.

By default, Tisser links to the content-hashed URL for each compiled stylesheet.
Set `stable_urls = ["assets/site.css"]` in `[css]` to keep that URL as
`/assets/site.css` while `admin.css` stays hashed. List output names from
`[css.entries]`.
The first build switches existing links to the logical URL. Later stylesheet
edits reuse the referring pages and publish the updated CSS and enabled
compression sidecars. With `[cache] enabled = true` and the default
`unversioned_max_age = 0`, Tisser serves the stable URL with an ETag that
browsers can revalidate on requests.

Set `[htmx] mode = "auto"` to inject the local, content-addressed HTMX runtime
only on full pages containing actual HTMX attributes (including those in
layouts/includes). Use `data-htmx="on"` for host pages whose behavior is
introduced by JavaScript or a later fragment; `data-htmx="off"` suppresses
automatic injection. Fragments never get an injected script. An authored HTMX
script is preserved without a duplicate. Other modes: `manual` (default),
`always`, and `off` (do not inject; authored scripts are left alone).

The bundled HTMX 2.0.11 runtime supports independent controls for script tags
and JavaScript evaluation in swapped HTML.

## Precompressed static output

```toml
[compression]
enabled = true
gzip = true
brotli = true
min_bytes = 512
gzip_level = 6
brotli_quality = 4
```

Build-time compression generates `.gz` and/or `.br` siblings of eligible
text outputs without changing the originals. The cache keys each representation
by the original content hash and encoder settings; unrelated page changes do
not recompress existing files. The native `with_site` server negotiates verified
variants using `Accept-Encoding`, sets `Vary` and (when HTTP caching is enabled) distinct representation ETags,
and never dynamically compresses API or SSR responses. For a static export,
configure the static host to serve the precompressed sidecars with the proper
Content-Encoding and Vary headers.

## Optional persistent-shell navigation

Next-style smooth route changes without requiring a SPA or React:

```toml
[navigation]
enabled = true
mode = "opt-out"      # ordinary links by default; "opt-in" uses data-navigation
max_document_bytes = 8388608
timeout_ms = 10000
view_transitions = false      # opt in to browser View Transitions
respect_reduced_motion = false # opt in to skipping View Transitions for reduced motion
exclude = ["/api/*", "/admin/*", "/admin"]
allow_no_store = false
```

Motion policy belongs to the application. When `view_transitions` is enabled,
set `respect_reduced_motion = true` to skip framework-managed transitions for
visitors who request reduced motion. Otherwise those transitions run whenever
the browser supports them. Tisser does not change application-authored CSS
animations, parallax, or JavaScript animation behavior.

Mark a shared layout once; no per-link changes are required:

```html
<!doctype html>
<html data-next-rust-shell="site">
<head>
  <title>{{ data.title }}</title>
</head>
<body>
  <header>Persistent navigation and controls</header>
  <main data-next-rust-outlet="content">{{ content }}</main>
</body>
</html>
```

A shell can have multiple uniquely named, non-nested outlets. The builder
hashes the authored shell outside them, injects a small versioned script only
into marked full documents, and keeps the complete static HTML for direct
requests, crawlers and no-JS visitors. Clicking an eligible same-origin link
fetches the destination HTML, verifies shell/head compatibility, replaces the
outlet contents, updates route metadata and URL/history, and handles focus,
scroll and back/forward. Header, persistent widgets and audio can stay alive.

Use `data-no-navigation` on a link or ancestor to force normal navigation.
Modified clicks, downloads, external links, HTMX action/boost links, excluded
paths, unmarked or incompatible documents, redirects and failed requests use
native navigation. Use root-relative shared assets; route-relative resources can require native navigation. Sites with `security.enabled=true` use native document navigation immediately; the framework does not inject the persistent-shell runtime for these sites. Documents with different shared resources, active inline
scripts/handlers inside outlets, or response security policies which cannot be
transferred also use a full navigation. Private/no-store routes use native
navigation by default; `allow_no_store=true` is an explicit application choice
for compatible shells, never permission to prefetch/cache private responses.

The existing prefetch configuration applies to persistent navigation. Eligible
documents can share the in-flight prefetch or reuse fresh prefetched HTML;
completed revalidation-required responses use normal HTTP validation instead
of an unbounded application cache. Prefetch budgets reset after navigation.
The navigation script enforces the actual decompressed document size and timeout.

Run shell initialization once and route-specific controls on the lifecycle:

```js
document.addEventListener("next-rust:navigation:before", (event) => {
  // Unmount route-local islands or release route-scoped resources.
});
document.addEventListener("next-rust:navigation:after", (event) => {
  // Initialize newly inserted controls or React islands.
  // event.detail.outlets contains the preserved outlet elements.
});
```

The router aborts route-owned HTMX requests and cleans up the old outlet elements at commit. HTMX processes the new outlet markup automatically. Executable incoming scripts
are not copied or re-run; pages that require such scripts get a real document
load. An application that replaces its own query URL in place can call
`window.__nextRustNavigation?.syncUrl()` afterwards. The router preserves
normal direct-link/SEO behavior and remains opt-in.

## Incremental Static Regeneration (ISR)

Static export remains the default. Explicitly select public request-time
routes that may use an in-memory, bounded ISR cache:

```toml
[routing]
runtime = true

[isr]
enabled = true
max_entries = 256
max_bytes = 67108864
max_entry_bytes = 2097152

[isr.routes."posts/[slug]"]
ttl_seconds = 60
stale_seconds = 120
tags = ["posts"]
cache_noindex = false
```

The key is the physical app-relative route pattern (including route groups).
Opted-in routes are rendered on demand instead of emitted in the static export;
literal/parameterized routes outside this list keep existing static-first
semantics. Data may come from static parameter records or `with_runtime_data`.
During the TTL, the cache returns the last generated page. During the stale
window it serves that page while one background task regenerates it. After the
stale window, a single regeneration supplies concurrent misses. A failed
refresh may use stale HTML only within the window. Errors/404s are not cached.

Call `builder.invalidate_isr_path("/posts/a")` or
`builder.invalidate_isr_tag("posts")` from backend code after content mutations.
`builder.isr_stats()` reports entries, bytes and active generations. Changes
to tracked templates/public values/assets and seeded data invalidate affected
cached pages on rebuild. The cache is process-local (not persistent or shared
between replicas) and expires on restart.

Only public data should use ISR. Cookie, Authorization, query, HTMX, Range,
no-cache and no-store request semantics bypass ISR. A developer can additionally
deny a particular result via `with_runtime_cache_policy`; rendered noindex
pages are not cached unless explicitly allowed. HTTP responses remain
`Cache-Control: no-store`, even for an internal cache HIT, so intermediaries
cannot reuse them as public static pages. `X-Next-Rust-Cache` reports
MISS/HIT/STALE/BYPASS. Custom authenticated APIs remain outside this mechanism.

## Optional browser security defaults

New scaffolds enable opinionated HTTP headers and HTMX hardening. Existing
projects opt in explicitly:

```toml
[security]
enabled = true
report_only = false
hsts = false # enable only for your established HTTPS deployment
export_headers = true # for static hosts supporting _headers
htmx_hardening = true
htmx_history_cache = false
permissions_policy = "camera=(), microphone=(), geolocation=()"
```

The default restrictive CSP allows same-origin scripts, styles, connections
and media, local/data images and native speculation rules; it disallows
inline executable scripts/styles, embedded objects and framing. Customize
`security.csp` for intentional external integrations, or start with report-only
mode. Native responses include nosniff, frame denial, referrer policy and
permissions policy. Explicit application response headers take precedence.
Static hosts must apply equivalent rules (the optional `_headers` export
works on hosts supporting that convention; the static Docker starter includes
an Nginx policy). HTMX disables eval, script-tag evaluation, cross-origin
requests, injected indicator styles, and local history snapshots by default.
Style indicators with external CSS; use explicit event listeners and carefully
review any relaxation. These settings are defense in depth, **not**
authentication, authorization, CSRF protection, or a substitute for validating
application data and access rules. Use server-only rendering directives and
no-store responses for private pages, with application-owned access control.

Native request budgets are enabled in new projects, and basic per-IP route
rate limiting is opt-in. See [secure defaults and optional controls](docs/security.md)
for precise settings, typed private environment access, cookie and CSRF helpers,
API caching, trusted hosts/proxies, error correlation and literal CSP hashing.

## Development checks

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
# Optional native frontend compilers:
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets --all-features
# Local Chromium browser checks (with a locally installed Playwright package):
TISS_BIN=target/debug/tiss PLAYWRIGHT_MODULE=/path/to/playwright \
  node tests/browser/roadmap.cjs
# Optionally set TISS_FIREFOX_EXECUTABLE=/path/to/playwright/firefox
# to exercise the real Firefox link-prefetch fallback too.
```

Run the synthetic 10,000-page fixtures to measure incremental builds locally.

```bash
cargo test --release --locked --test build ten_thousand_pages_only_render_the_changes -- --nocapture
cargo test --release --locked --test features ten_thousand_feature_enabled_pages_only_render_one_new_page -- --nocapture
```

The framework forbids unsafe Rust in its own code. Release builds use the
standard level-3 optimization and panic unwinding, ThinLTO, one codegen unit,
symbol stripping and checked integer arithmetic. Generated Rust backend
projects use the same settings. The release profile favors smaller, fast
portable binaries over minimum Rust compilation time.
Development profiles retain only line-table debugging info and disable
incremental compiler caching by default, keeping local target directories
smaller. The test profile inherits those settings. Enable full debug information
or incremental compilation in your application's Cargo profile if desired:

```toml
[profile.dev]
debug = 2
incremental = true
```

For one-off builds, use `CARGO_PROFILE_DEV_DEBUG=2`,
`CARGO_PROFILE_DEV_INCREMENTAL=true`, or `CARGO_PROFILE_RELEASE_STRIP=none`.
Standalone static sites using the installed CLI don't need a Rust target
directory. Cargo profiles belong to the workspace being built; existing
downstream apps can adopt these settings in their own root manifest.

### Dependency checks

Install cargo-deny once and check the locked dependency graph, including both
optional frontend compilers and target-specific dependencies:

```bash
cargo install cargo-deny --version 0.22.3 --locked
cargo deny --locked check advisories licenses
```

The advisory check refreshes RustSec's database. License requirements outside
the allowlist fail the check. The policy in `deny.toml` includes two narrowly
scoped, expiring advisory exceptions: an unmaintained compile-time macro used
by the AVIF encoder, and an archive-validation advisory in a transitive CSS
source-map library. The CSS pipeline works with text stylesheets and never
loads serialized source-map archives. Neither exception permits a new direct
dependent, and both must be revisited by 2027-02-08.

## License

Tisser is available under either the [MIT License](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your choice.
Third-party components retain their respective licenses, including MPL-2.0
for the CSS tooling and the [bundled HTMX license](public/vendor/htmx.LICENSE).
