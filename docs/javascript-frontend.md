# Use Tisser as the backend for a JavaScript frontend

[Getting started](getting-started.md) · [Rust backend](backend.md) · [Deployment](deployment.md)

Use the API-only starter when a JavaScript framework owns the frontend routes.
Tisser runs the Rust API. Choose your frontend framework, package manager, and
build tool with their own project initializer. Keep the frontend in `frontend/`
if you want both projects in one repository.

## Create the backend

Set `--framework-path` to your local Tisser checkout.

```bash
tiss init my-app --yes --backend --starter api-only --scripts none \
  --htmx=false --framework-path /absolute/path/to/tisser
cd my-app
tiss dev
```

`GET http://127.0.0.1:3000/api/status` returns the JSON string `"ok"`.
Add routes under `app/api/`. For example, `app/api/projects/[id]/route.rs`
registers `/api/projects/{id}` and can use Axum's `Path` extractor. See the
[Rust API guide](backend.md#2-add-an-api-route) for an example handler.

## Connect the frontend

Run your framework's initializer in `frontend/`. For a React TypeScript app
using Vite, either of these commands creates the frontend:

```bash
npm create vite@latest frontend -- --template react-ts
bun create vite frontend --template react-ts
```

Use `npm install` and `npm run dev`, or `bun install` and `bun run dev`, from
`frontend/` in a second terminal. Configure the frontend's dev server to
forward `/api` requests to `http://127.0.0.1:3000`. For Vite, add this to the
existing `defineConfig` object in `vite.config.ts`.

```ts
server: {
  proxy: {
    '/api': 'http://127.0.0.1:3000',
  },
},
```

Open the frontend's URL and use relative URLs in browser code. The same calls
work in production when the frontend and API share an origin.

```ts
const response = await fetch('/api/status')
if (!response.ok) throw new Error(`API returned ${response.status}`)
const status = await response.json()
```

## Deploy

Run the frontend's own build. At the public hostname, forward `/api` and
`/api/*` to the Tisser backend and send other routes to the frontend. For a
single-page app, serve its built files and let its host fall back to `index.html`
for client-side routes such as `/projects/42`. For a server-rendered frontend,
forward those routes to the frontend's server. See the [deployment guide](deployment.md)
for Tisser's release build and reverse-proxy settings.

## Serve public JSON from the build

Put `response.json` next to the Rust route when you want to serve prebuilt
JSON for a public `GET`. The first-line declaration opts the route in.

**`app/api/catalog/response.json`**

```jinja
{# use static #}
{
  "title": {{ data.title | tojson }},
  "products": {{ data.products | tojson }}
}
```

Give that route a `data.json` with the public fields. `tiss build` validates the
rendered JSON and publishes `dist/api/catalog/index.json`. Tisser serves it at
`GET /api/catalog` and `HEAD /api/catalog`. A static host can serve the file
directly at `/api/catalog/index.json`. Requests to the published route read the
artifact without a database query. Supply only data you intend to publish.

By default, each JSON source needs `{# use static #}`. To publish all declared
JSON sources by default, set this in `tisser.toml`.

```toml
[api]
static_by_default = true
```

Use `{# use server #}` to opt an individual route out. A colocated `route.rs`
then handles requests. When a JSON artifact is published, it handles GET and
HEAD in the native application and any other methods use the Rust route.
Ordinary Rust-only routes always run at request time. Builds reject guarded
static JSON declarations. If a broader Rust route already matches the JSON
URL, add a colocated `route.rs` for the more specific route or choose another URL.

For a dynamic route such as `app/api/products/[slug]/response.json`, use
`params.json`, a colocated `params.rs`, or a
[static collection](../README.md#incremental-static-collections). To share
the existing `/shop/[slug]` collection with the JSON route, use both physical
app-relative patterns in the config.

```toml
[api.collections]
"api/products/[slug]" = "shop/[slug]"
```

The HTML and JSON outputs then share the same index and row loads. Use
`tojson` to serialize fields and select the public fields the API needs.
Rebuild to publish updates.
