# Add a Rust backend

[Getting started](getting-started.md) · [Home and reference](../README.md) · [Deployment](deployment.md)

Choose a native backend when you need database queries, custom HTTP endpoints,
request-time rendering or application logic. You still write HTML templates
in `app/`; Rust code supplies data and routes. No JavaScript runtime is
required.

## 1. Create a backend project

Install the CLI as described in the [getting-started guide](getting-started.md#2-install-the-cli).
From your projects directory, replace the example framework path with the
absolute path to your local Tisser source checkout:

```bash
tiss init shop --yes --backend --orm none --htmx --scripts none --git=false --skip-install \
  --framework-path /absolute/path/to/tisser
cd shop
tiss dev
```

The first startup compiles the Rust application. Visit
**http://127.0.0.1:3000/api/status**; it returns the JSON string `"ok"`.
The generated `Cargo.toml` depends on Tisser; `build.rs` calls
`tisser_codegen::app::generate()` to discover application registrations. The
generated main uses `tisser::app!(builder)` for the configured builder and
API router. The CLI recognizes the backend metadata in Cargo.toml,
compiles the application and delegates its commands. Use `tiss dev` to
watch templates and recompile/restart the backend on Rust source changes.

For a database starter, substitute `--orm sqlx`, `--orm seaorm` or
`--orm diesel`. The starter demonstrates an application-owned query; Tisser
does not own your database schema, credentials, migrations or authentication.

## 2. Add an API route

An application route lives under `app/api/`. For example:

**`app/api/hello/route.rs`**

```rust
use tisser::axum::{Json, routing::{get, MethodRouter}};

async fn hello() -> Json<&'static str> {
    Json("Hello from Rust")
}

pub fn route() -> MethodRouter {
    get(hello)
}
```

This registers `GET /api/hello`. Rust handlers can use normal Axum
extractors, return typed JSON or HTML, and compose with application middleware.
The route is not a static page. Everything requiring access control must use
your application-owned authorization and validation.

For a frontend that owns its own routes, see [Use Tisser as a JavaScript
backend](javascript-frontend.md). The guide covers the API-only starter,
same-origin API calls, and opt-in build-time JSON responses.

## 3. Choose when each template renders

Put a MiniJinja comment on the first line of a page or fragment:

| Directive | Rendering | Native server required? |
| --- | --- | --- |
| `{# use static #}` | Generated during the build (default) | No; application code may still participate at build time |
| `{# use incremental revalidate=60 #}` | First request generates; public result cached for 60 seconds | Yes |
| `{# use server #}` | Render each request, with no-store HTTP responses | Yes |

Each endpoint can have its own mode, including a page and a separate
fragment. A layout can establish a default for descendants; private
server-only layouts cannot wrap static or incremental exports.

**Server rendering does not authenticate a visitor.** It controls where and
when the HTML renders. Keep private data out of public files, build records
and ISR caches, and enforce access in your application. The data-provider
callbacks receive a route pattern and its parameters, not the full HTTP
request. Use application-owned Axum middleware or handlers when access
depends on the authenticated caller.

## Mix static and server-rendered content

Suppose a shop page should get the product title and description from the
database at build time, but should look up availability only on request. For
a runnable example with no database, we'll use two in-memory providers.

Create a static provider alongside the dynamic template. No route-specific
registration is needed. You can also make this function async for database
queries.

**`app/shop/[slug]/params.rs`**

```rust
use tisser::serde_json::{Value, json};

pub fn params() -> anyhow::Result<Vec<Value>> {
    Ok(vec![json!({
        "slug": "tea",
        "name": "Tea set",
        "description": "A ceramic tea set."
    })])
}
```

Register the request-time provider in the generated entry point:

**`src/main.rs`**

```rust
use tisser::serde_json::json;
use tisser::build::Builder;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let builder = Builder::new(env!("CARGO_MANIFEST_DIR"))
        .with_runtime_data(|pattern, params| {
            match (pattern, params["slug"].as_str()) {
                ("shop/[slug]", Some("tea")) => {
                    Ok(Some(json!({"availability": "In stock"})))
                }
                ("news/[slug]", Some("release")) => {
                    Ok(Some(json!({"title": "New products are here"})))
                }
                _ => Ok(None),
            }
        });

    let (builder, router) = tisser::app!(builder);
    tisser::cli::backend(builder, router).await
}
```

The colocated static provider returns a record for each concrete slug.
For a centralized provider use `with_static_params`, which receives the
physical app-relative route pattern. The runtime provider receives the
pattern and parsed parameters. `None` from a runtime provider means not
found. In a real application these providers query your database or another
service; see [async providers](../README.md#async-data-providers) for use
with async database pools.

Create the two templates in `app/shop/[slug]/`:

**`app/shop/[slug]/page.html`**

```html
{# use static #}
<h1>{{ data.name }}</h1>
<p>{{ data.description }}</p>
<div hx-get="/shop/{{ params.slug }}/fragment.html" hx-trigger="load">
  Checking availability...
</div>
```

**`app/shop/[slug]/fragment.html`**

```html
{# use server #}
<p>{{ data.availability }}</p>
```

Open `/shop/tea/`. Tisser builds the core product page once, and HTMX fetches
only the live fragment. The fragment is never generated during a normal
static build. Images, product text and metadata can remain static even if
another part of the page changes on every request.

For example, a signed video token or other short-lived value can use this
same approach. Validate access before producing any private value.
A normal inline template include inherits the rendering mode of its
containing page; use a separate endpoint for independently rendered content.

## Add a public ISR page

Incremental static regeneration is different from an incremental **build**.
It caches request-time rendered HTML for public content rather than writing
that route into `dist/`. Add:

**`app/news/[slug]/page.html`**

```html
{# use incremental revalidate=60 #}
<h1>{{ data.title }}</h1>
<p>This is public content that can be refreshed periodically.</p>
```

The provider above supplies `/news/release/`. It is generated on first
request and reused while fresh. Public cache entries can also be invalidated
from application code. The cache is bounded, process-local and not shared
across replicas. Do not use it for per-user private data. See the
[ISR reference](../README.md#incremental-static-regeneration-isr).

## 4. Validate renders with fixtures

For a reproducible check without calling live build/runtime data providers,
supply example data next to each route in this tutorial. The static provider
page also needs a fixture because its records come from code.

**`app/shop/[slug]/test-render.json`**

```json
[
  {
    "params": {"slug": "tea"},
    "data": {"name": "Tea set", "description": "A ceramic tea set."}
  }
]
```

**`app/shop/[slug]/fragment.test.json`**

```json
[
  {
    "params": {"slug": "tea"},
    "data": {"availability": "Fixture stock"}
  }
]
```

**`app/news/[slug]/page.test.json`**

```json
[
  {
    "params": {"slug": "release"},
    "data": {"title": "Fixture news"}
  }
]
```

Stop `tiss dev` and run:

```bash
tiss build --test-render
tiss check
tiss build
tiss serve --no-build
```

The fixture command validates static and request-time templates without
publishing or warming the runtime cache. An application must still avoid
side effects during ordinary process initialization. The normal check and
build use real build data.

## 5. Make large database-backed sites incremental

For a few records, return all public records from `with_static_params`.
For large catalogs, register a revision-based `static_collection`:
provide a lightweight index of stable IDs, URL parameters and revisions,
then a batch loader for changed IDs. The configured `.batch_size(n)` is an upper bound; the framework may request smaller batches as available memory changes.

A common application revision is an `updated_at` column. Tisser compares
the index to the last successful publication, reuses unchanged payloads,
fetches added/changed records and removes deleted/unpublished routes.
The application owns the correctness of the revision, including changes to
joined data and a compatible query/schema revision. The full
[static collections reference](../README.md#incremental-static-collections)
contains the SQLx example and async/synchronous API.

## Programmatic middleware

For native request-time redirects, create `app/middleware.rs`:

**`app/middleware.rs`**

```rust
use tisser::middleware::Request;
use tisser::axum::response::{IntoResponse, Redirect, Response};

pub async fn middleware(request: Request) -> Option<Response> {
    if request.path() == "/old-shop/" {
        return Some(Redirect::permanent("/shop/tea/").into_response());
    }
    None
}
```

The hook is automatically registered by the generated application. It can
inspect the request head and return an HTTP response, or continue existing
routing via `None`. Returned responses are no-store. It does not execute on
a plain static host; retain static redirect rules for static exports.
See [middleware details](../README.md#programmatic-request-middleware) for
cache and security boundaries.

## Inherited guards

Use `guard.rs` to apply an application-owned access policy to a physical
route folder and its descendants, including registered API routes.
For example, create `app/(members)/guard.rs` and place your member pages
and APIs under that route group. A nested admin folder can add another
guard; outer guards must allow the request before inner guards run.

```rust
// app/(members)/guard.rs
// Implement require_member in your application's access module.
pub use crate::access::require_member as guard;
```

The function must have the signature
`pub async fn guard(request: tisser::guard::Request) -> tisser::guard::Decision`.
Return `Decision::Allow` or `Decision::deny(an_axum_response)`.
Tisser manages the scope and dispatch, not authentication.

Choose rendering independently of access:

| Guarded feature | Rendering directive |
| --- | --- |
| Same members-only article for everyone | `{# use static #}` (private prebuilt file) |
| Same periodically updated members-only content | `{# use incremental revalidate=60 #}` (shared internal cache) |
| Content that must render on each authorized request | `{# use server #}` |

Authorization runs before each response, including hits on prebuilt or ISR
HTML. Protected output is kept outside the public dist directory. Guarded
ISR is only for identical shared content; personalized data belongs in
request-time application logic or guarded API/fragment responses. All
guarded responses are no-store/noindex. See the
[complete guard reference](../README.md#inherited-route-guards) for
scope, fixture, build, asset and deployment rules. Use `tiss guards` to list guarded URL patterns and their inherited guard chains, or `tiss guards --json` for tooling. The command inspects source declarations without compiling or executing the backend.

## 6. Next steps

- [Private and public environment values](../README.md#environment-variables-private-by-default).
- [File-based Axum APIs](../README.md#file-based-rust-api-routes).
- [Secure defaults, native request policy and API helpers](security.md).
- [Build and deploy the native application](deployment.md#native-rust-backend).

## Advanced native rendering and delivery

For colocated request-time data, named fragments, progressive shells, shared data caching, local rewrites and explicit form helpers, see [Runtime data, progressive rendering and delivery](rendering-and-delivery.md).
