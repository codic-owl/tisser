# Build and deploy

[Getting started](getting-started.md) · [Adding a backend](backend.md) · [Home and reference](../README.md)

Tisser separates the published static output from the native application.
Choose the deployment that matches your site's rendering and data needs.

## Before a release

In the project directory:

```bash
tiss build --test-render
tiss check
tiss build
```

Use `--test-render` with appropriate example fixtures for application-owned
and request-time routes. It validates rendering without promoting a new
publication or calling live data providers. Ordinary `tiss check` evaluates
the candidate without publishing and may use live build data. Fix build
errors and review warning-only link/asset checks before a release.

If you want public SEO metadata and a sitemap, configure these sections in
`tisser.toml` (edit existing sections, do not duplicate them):

```toml
[site]
base_url = "https://example.com"

[metadata]
enabled = true

[sitemap]
enabled = true
robots = true
```

Replace the example origin with your actual public HTTPS origin. Sitemap
inclusion is opt-in by default; explicitly choose the pages you want indexed
in the root `sitemap.toml`:

```toml
mode = "opt-in"
include = ["/", "/about/"]
```

Or use `mode = "opt-out"` plus intentional exclusions. Noindex pages are
excluded. See [metadata](../README.md#metadata-and-sitemap) and
[sitemap policy](../README.md#sitemap-policy-opt-in-by-default) for details.

## Static hosting

Use static export when all routes and fragments needed by visitors are
available at build time. A Rust backend may participate in the build
(e.g. querying a database) and still export a static site, provided the
published experience does not require a live backend.

The build produces a public `dist/` directory containing HTML, CSS,
JavaScript if used, and public image assets. Tisser's atomic publication uses
a managed directory link pointing to the current generation.

For a plain export, copy the **contents** of the active directory (following
that top-level link). For example, to an empty staging directory on your
local machine:

```bash
mkdir -p ../my-site-export
cp -a dist/. ../my-site-export/
```

Upload that directory's contents to the static host. Do not upload the site
root, Rust sources, environment files or the entire `.next-rust/` cache.
Configure the host to serve `index.html` in directories and to use your
chosen canonical trailing-slash policy. If you use declarative redirects,
custom 404, browser security headers or caching rules, configure their
equivalents on the static host. `_headers` output is provided when enabled;
only hosts that support that convention apply it automatically.

For static exports, use build-time image optimization with every variant
prebuilt (`[images] mode = "build-time"`, already the standalone default).
A static host cannot generate on-demand image variants, render server/ISR
pages, execute API handlers, run programmatic request middleware or perform
request-time data queries. Guarded static pages are deliberately absent
from this export; guard enforcement requires the compiled native server.
Use declarative redirects or equivalent host
rules for static exports.

Preview a successful build locally with:

```bash
tiss serve --no-build
```

## Native Rust backend

For live data, SSR, ISR, on-demand image variants or Axum API routes, run
the native application. For a generated backend project, build in release
mode from the application's deployment directory:

```bash
cargo build --release
cargo run --release -- build
cargo run --release -- serve --no-build --bind 127.0.0.1:3000
```

The latter command starts the already-built application's native HTTP server,
using its registered hooks/routes and active publication. In a real service,
run the compiled release binary under an appropriate process supervisor.
Terminate it normally during restarts. Supply private deployment options via
environment variables or application-owned settings.

Keep the backend's application runtime inputs and active publication
available to the process, including `app/`, `public/`, `tisser.toml`,
applicable policy and source files, the matching application `Cargo.lock`,
and `.next-rust/` plus `dist/`. Deferred image generation verifies the
published encoder revision, including that lockfile.
Guarded prebuilt HTML resides in the private sibling of the active
generation's dist; deploy the complete generation to the native server,
never publish the private sibling as a web root. The no-build server
requires matching compiled guard scopes and valid private artifacts.
The generated entry point uses the compile-time `CARGO_MANIFEST_DIR` as its
site root, so if building in another location, preserve that project path
or change the application entry point to accept a deployment-specific path.
Do not rely on copying only the executable and static `dist/` when you
need dynamic pages or on-demand images.

Use a reverse proxy or hosting service for HTTPS and public-facing ingress.
The default bind is loopback; expose a container or other interface only
when needed. Run the service with the minimum permissions required by your
application. ISR and runtime caches have their own lifecycle and are not
automatically shared/invalidated across replicas.

## Docker boilerplate

Choose the wizard's Docker option at creation time (or `--docker`). The
standalone scaffold produces a multi-stage Rust build and Nginx Alpine
static runtime; the native backend scaffold produces a Rust build and Debian
Bookworm slim runtime. These keep the build toolchain out of the final
image. The static Nginx starter generates its header include from the approved
publication using `tiss nginx-headers`; CSP hashes and configured header
settings match the native policy. If security configuration changes, rebuild
before exporting the header include again. Keep the include outside the
public web root. Review routing and ingress configuration
as the application evolves. The generated backend runs as an unprivileged
numeric user, and copies the active generation and matching Cargo.lock
rather than historical builds and build-only caches.

While the crate is unpublished, the generated Dockerfile expects a named
`tisser` build context. From the generated project's directory, replace
the example path:

```bash
docker build --build-context tisser=/absolute/path/to/tisser -t my-site .
```

A build engine with named-context support is required. To preview a locally
built static container, use:

```bash
docker run --rm -p 127.0.0.1:8080:80 my-site
```

For the native backend container, map the host port to container port 3000
instead. Inspect the generated Dockerfile and deployment config for your
specific options and dependencies. The generated backend Dockerfile includes the matching `Cargo.lock` for
hybrid/on-demand images. Its runtime tree is writable by the non-root
application user for native cache and authorized rebuild operations.
Persist build caches separately if the application needs warm rebuilds.
Public `.env.public` declarations can enter the build; private/local env
files remain excluded. Include any other runtime inputs your application
needs. Do not bake real credentials into the container, its build context,
or static export.

## Security and caching checklist

- Treat `public/`, emitted HTML and JavaScript, and any static page data as
  visible to visitors. Keep secrets in backend configuration.
- Use server-only rendering for private material and enforce application
  authentication, authorization and request validation. `noindex` and
  server rendering are not access controls. Do not cache private results in ISR.
- Retain the scaffold's restrictive CSP, HTMX and other header defaults or
  review specific intentional relaxations. HSTS should be enabled once the
  chosen HTTPS deployment is established.
- Configure exact allowed hosts and trusted proxy networks for native servers;
  use the request budgets and optional per-route rate limits in
  [secure defaults and controls](security.md). Keep connection/DDoS and TLS
  policy at the edge where needed.
- Match native-server cache semantics on static hosts where possible:
  versioned assets can be cached as immutable; ordinary HTML and unversioned
  assets are revalidated by default. Keep old immutable assets available
  long enough for previously published HTML referencing them.
- Verify direct page navigation, 404/redirect behavior, critical assets,
  metadata, mobile layout and any application API operations on the
  deployment candidate. Review resource limits and custom error handling.
- Before using runtime/SSR routes, check your own application authorization
  and data-source behavior. Tisser provides framework primitives, not an
  authentication system or a managed database.

## Useful commands

| Command | Purpose |
| --- | --- |
| `tiss dev` | Local server, watch/rebuild, live reload |
| `tiss build` | Incremental build and atomic publication |
| `tiss build --full` | Rebuild all outputs and fetch collection data again |
| `tiss check` | Build/check candidate without publication |
| `tiss build --test-render` | Validate rendering with fixtures, without publication |
| `tiss serve` | Build, then serve |
| `tiss serve --no-build` | Serve the existing publication |

All accept a site directory via the CLI's global `--site` option. See
[build checks](../README.md#build-checks-and-fixture-rendering),
[browser and asset caching](../README.md#browser-and-asset-caching) and
[security defaults](../README.md#optional-browser-security-defaults) for
configuration details.
