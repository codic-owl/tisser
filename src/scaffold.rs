//! Initialize a standalone HTML-first project without overwriting existing work.
mod choices;
mod database;
mod frontend;

use anyhow::{Context, Result, ensure};
pub use choices::{Choices, InitArgs, InitOptions, Linter, Orm, PackageManager, Scripts, Starter};
use std::{collections::BTreeMap, fs, io::Write, path::Path, process::Command};

const LAYOUT: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>{{ data.title | default('Tisser') }}</title>
  <link rel="stylesheet" href="/style.css">
<!-- tisser:frontend -->
</head>
<body><main>{{ content }}</main></body>
</html>
"#;
const PAGE: &str = r#"<h1>Hello from Tisser</h1>
<p>Static HTML, rendered in Rust. Only changed pages rebuild.</p>
<p><a href="/about/">About</a></p>
"#;
const HTMX: &str = r##"<button hx-get="/fragments/hello/fragment.html" hx-target="#result">Load fragment</button>
<p id="result" aria-live="polite"></p>
"##;
const STYLE: &str = "body { font-family: system-ui, sans-serif; margin: 3rem auto; max-width: 48rem; padding: 0 1rem; line-height: 1.6; }\nbutton { padding: .5rem 1rem; }\n.htmx-indicator { opacity: 0; transition: opacity 200ms ease-in; }\n.htmx-request .htmx-indicator, .htmx-request.htmx-indicator { opacity: 1; }\n";
const API: &str = r#"use tisser::axum::{
    Json,
    routing::{MethodRouter, get},
};

async fn status() -> Json<&'static str> {
    Json("ok")
}

pub fn route() -> MethodRouter {
    get(status)
}
"#;

#[derive(Default)]
struct ProjectFiles(BTreeMap<String, Vec<u8>>);
impl ProjectFiles {
    fn insert(&mut self, path: &str, content: impl AsRef<[u8]>) {
        self.0.insert(path.to_owned(), content.as_ref().to_vec());
    }
    fn write(&self, root: &Path) -> Result<()> {
        match fs::symlink_metadata(root) {
            Ok(metadata) => {
                ensure!(
                    metadata.file_type().is_dir(),
                    "init target must be a real directory"
                );
                ensure!(
                    fs::read_dir(root)?.next().is_none(),
                    "init target is not empty: {}",
                    root.display()
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => fs::create_dir_all(root)?,
            Err(error) => return Err(error.into()),
        }
        for (name, bytes) in &self.0 {
            let path = root.join(name);
            fs::create_dir_all(path.parent().context("starter file parent")?)?;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .with_context(|| format!("create {}", path.display()))?
                .write_all(bytes)?;
        }
        Ok(())
    }
}

/// Compatibility entry point for simple project initialization.
pub fn init(root: &Path, htmx: bool, framework_path: Option<&Path>) -> Result<()> {
    let options = InitOptions::resolve(
        root,
        Choices {
            htmx: Some(htmx),
            backend: Some(framework_path.is_some()),
            framework_path: framework_path.map(Path::to_owned),
            skip_install: Some(true),
            ..Default::default()
        },
    )?;
    initialize(root, &options)
}

/// Generate an independent project using already resolved interactive or declarative choices.
pub fn initialize(root: &Path, options: &InitOptions) -> Result<()> {
    let mut files = ProjectFiles::default();
    let mode = if options.backend {
        "hybrid"
    } else {
        "build-time"
    };
    let mut config = format!(
        "# Tisser project settings.\n[cache]\nenabled = true\n\n[images]\nenabled = true\nauto = true\nmode = \"{mode}\"\n\n[css]\nenabled = true\nsource_dir = \"public\"\nminify = true\n[css.entries]\n\"style.css\" = \"style.css\"\n"
    );
    let tags = frontend::add(&mut files, options, &mut config)?;
    config.push_str(&format!(
        "\n[security]\nenabled = true\nexport_headers = {}\n\n[security.requests]\nenabled = true\n",
        !options.backend
    ));
    if options.htmx {
        config.push_str("\n[htmx]\nmode = \"auto\"\n");
    }
    if options.starter != Starter::ApiOnly {
        files.insert(
            "app/layout.html",
            LAYOUT.replace("<!-- tisser:frontend -->\n", &tags),
        );
        add_starter(&mut files, options);
    }
    files.insert("public/style.css", STYLE);
    files.insert(crate::config::CONFIG_FILE, config);
    files.insert("sitemap.toml", "# Enable sitemap in tisser.toml after setting site.base_url.\nmode = \"opt-in\"\ninclude = []\nexclude = []\n");
    files.insert(".gitignore", "/dist\n/.next-rust/\n/target/\n/node_modules/\n.env\n.env.*\n!.env.public\n!.env.example\n!.env.public.example\n*.sqlite3\n");
    files.insert(
        ".env.example",
        "# Server-only values. Copy to .env or .env.local.\n",
    );
    files.insert(
        ".env.public.example",
        "# Only PUBLIC_ values intended for every visitor. Copy to .env.public.\n",
    );
    if options.htmx {
        files.insert(
            "public/vendor/htmx.min.js",
            include_bytes!("../public/vendor/htmx.min.js"),
        );
        files.insert(
            "public/vendor/htmx.LICENSE",
            include_bytes!("../public/vendor/htmx.LICENSE"),
        );
        if options.starter != Starter::ApiOnly {
            files.insert(
                "app/fragments/hello/fragment.html",
                "<strong>Hello from a statically built fragment!</strong>\n",
            );
        }
    }
    if options.backend {
        add_backend(&mut files, options)?;
    }
    if options.agents {
        files.insert("AGENTS.md", agents(options));
        files.insert(
            "docs/tisser-agent-guide.md",
            include_str!("../docs/agents.md"),
        );
    }
    if options.docker {
        add_docker(&mut files, options)?;
    }
    let install = !options.skip_install && frontend::needs_install(&files);
    files.write(root)?;
    if options.git {
        run(root, "git", &["init", "-q"])?;
    }
    if install {
        let program = match options.package_manager {
            PackageManager::Npm => "npm",
            PackageManager::Bun => "bun",
            PackageManager::None => unreachable!("validated package choices"),
        };
        run(root, program, &["install"])?;
    }
    Ok(())
}

fn run(root: &Path, command: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(command)
        .args(args)
        .current_dir(root)
        .status()
        .with_context(|| format!("start {command}; project files have been created"))?;
    ensure!(
        status.success(),
        "{command} failed ({status}); project files have been created"
    );
    Ok(())
}

fn add_starter(files: &mut ProjectFiles, options: &InitOptions) {
    let page = match options.starter {
        Starter::Default | Starter::HtmxApp => {
            files.insert(
                "app/about/page.html",
                "<h1>About</h1>\n<p><a href=\"/\">Home</a></p>\n",
            );
            PAGE.to_owned()
        }
        Starter::Empty => "<h1></h1>\n".to_owned(),
        Starter::Blog => {
            files.insert(
                "app/blog/[slug]/page.html",
                "<article><h1>{{ data.title }}</h1><p>{{ data.body }}</p></article>\n",
            );
            files.insert(
                "app/blog/[slug]/params.json",
                r#"[{"slug":"hello","title":"Hello Tisser","body":"Your first post."}]"#,
            );
            "<h1>Blog</h1>\n<a href=\"/blog/hello/\">Hello Tisser</a>\n".into()
        }
        Starter::Documentation => {
            files.insert(
                "app/docs/[...path]/page.html",
                "<article><h1>{{ data.title }}</h1><p>{{ data.body }}</p></article>\n",
            );
            files.insert("app/docs/[...path]/params.json", r#"[{"path":["getting-started"],"title":"Getting started","body":"Write HTML and build with Tisser."}]"#);
            "<h1>Documentation</h1>\n<a href=\"/docs/getting-started/\">Getting started</a>\n"
                .into()
        }
        Starter::ApiOnly => unreachable!(),
    };
    files.insert(
        "app/page.html",
        format!("{page}{}", if options.htmx { HTMX } else { "" }),
    );
}

fn add_backend(files: &mut ProjectFiles, options: &InitOptions) -> Result<()> {
    let path = options
        .framework_path
        .as_ref()
        .context("backend framework path")?;
    let quoted = toml::Value::String(
        path.to_str()
            .context("framework path must be UTF-8")?
            .to_owned(),
    )
    .to_string();
    let codegen_path = path.join("route-codegen");
    let codegen = if codegen_path.join("Cargo.toml").is_file() {
        let path = toml::Value::String(
            codegen_path
                .to_str()
                .context("codegen path must be UTF-8")?
                .to_owned(),
        );
        format!("{{ path = {path} }}")
    } else {
        toml::Value::String(tisser_codegen::VERSION.to_owned()).to_string()
    };
    let features = if options.native_javascript {
        ", features = [\"javascript\"]"
    } else {
        ""
    };
    let manifest = format!(
        r#"[package]
name = "{}"
version = "0.1.0"
edition = "2024"
rust-version = "1.100"
publish = false

[package.metadata.tisser]
backend = true

[dependencies]
tisser = {{ path = {quoted}{features} }}
anyhow = "1"
tokio = {{ version = "1", features = ["macros", "rt-multi-thread"] }}
{}
[build-dependencies]
tisser-codegen = {codegen}

[profile.dev]
debug = "line-tables-only"
incremental = false

[profile.release]
lto = "thin"
codegen-units = 1
strip = "symbols"
overflow-checks = true
"#,
        options.name,
        database::dependencies(options)
    );
    files.insert("Cargo.toml", manifest);
    files.insert(
        "build.rs",
        "fn main() {\n    tisser_codegen::app::generate().expect(\"generate app registrations\");\n}\n",
    );
    let (module, configure, router) = match (options.orm, options.starter) {
        (Orm::None, _) => ("", "", ""),
        (_, Starter::ApiOnly) => (
            "mod data;\n",
            "",
            "    let router = data::api(&builder, router)?;\n",
        ),
        (_, _) => (
            "mod data;\n",
            "    let builder = data::configure(builder)?;\n",
            "",
        ),
    };
    files.insert(
        "src/main.rs",
        format!(
            r#"{module}use tisser::build::Builder;

#[tokio::main]
async fn main() -> anyhow::Result<()> {{
    let builder = Builder::new(env!("CARGO_MANIFEST_DIR"));
{configure}    let (builder, router) = tisser::app!(builder);
{router}    tisser::cli::backend(builder, router).await
}}
"#
        ),
    );
    files.insert("app/api/status/route.rs", API);
    database::add(files, options);
    files.insert(
        "rust-toolchain.toml",
        include_str!("../rust-toolchain.toml"),
    );
    Ok(())
}

fn agents(options: &InitOptions) -> String {
    let mut text = format!(
        "# {}\n\nRead [the local Tisser agent guide](docs/tisser-agent-guide.md) for exact framework conventions, configuration, rendering, fixtures and commands. Inspect `tisser.toml` and existing source before editing.\n\n- Run `tiss build --test-render` for fixture-only rendering checks; `tiss check` may call actual build data. Use local/fake data for validation.\n- Use `tiss dev` for development and `tiss build` for incremental atomic publication. Edit sources, not generated `dist/` or `.next-rust/`; keep these out of source control.\n- Routes live under `app/`; `page.html` uses ancestor layouts, and `fragment.html` or `fragment.NAME.html` serves partial HTML.\n- First-line MiniJinja comments select `{{# use static #}}`, `{{# use incremental revalidate=60 #}}` or `{{# use server #}}`. Server rendering is not authorization.\n- Static assets are in `public/`. Image optimization and native CSS compilation are enabled in `tisser.toml`. Use logical asset URLs.\n- Server environment values belong in `.env`; only explicitly declared PUBLIC_ values may reach templates or browser bundles. Never put secrets in public files or fixtures.\n",
        options.name
    );
    if options.backend {
        text.push_str("- The native backend owns API routes in app/api and application data providers. Colocate static providers as params.rs, use app/middleware.rs for global request decisions, and guard.rs for inherited access policy. Guarded static HTML stays outside dist; never expose private generation files. Keep tisser::app! registration. Run `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test`.\n");
    } else {
        text.push_str("- This is a standalone project; do not add a Rust backend or a JavaScript runtime unless the application needs one.\n");
    }
    if options.orm != Orm::None {
        text.push_str("- The database example uses a local in-memory SQLite URL by default; replace the example query and configure DATABASE_URL for application-owned data.\n");
    }
    if options.htmx {
        text.push_str("- HTMX is enabled; keep links and forms progressively enhanced.\n");
    }
    if options.package_manager != PackageManager::None {
        let pm = if options.package_manager == PackageManager::Npm {
            "npm"
        } else {
            "bun"
        };
        text.push_str(&format!(
            "- Use `{pm} install` for frontend dependencies.\n"
        ));
        if options.linter != Linter::None {
            text.push_str(&format!("- Run `{pm} run lint`.\n"));
        }
        if options.typecheck {
            text.push_str(&format!("- Run `{pm} run typecheck`.\n"));
        }
    }
    text
}

fn add_docker(files: &mut ProjectFiles, options: &InitOptions) -> Result<()> {
    let toolchain = "1.100.1";
    let mut docker = String::from(
        "# syntax=docker/dockerfile:1\n# Build with --build-context tisser=/path/to/framework\n",
    );
    match options.package_manager {
        PackageManager::Npm => docker.push_str("FROM node:22-bookworm-slim AS node\n"),
        PackageManager::Bun => docker.push_str("FROM oven/bun:1 AS bun\n"),
        PackageManager::None => {}
    }
    docker.push_str(&format!(
        "FROM rust:{toolchain}-bookworm AS build\nWORKDIR /app\n"
    ));
    match options.package_manager {
        PackageManager::Npm => docker.push_str("COPY --from=node /usr/local/ /usr/local/\n"),
        PackageManager::Bun => {
            docker.push_str("COPY --from=bun /usr/local/bin/bun /usr/local/bin/bun\n")
        }
        PackageManager::None => {}
    }
    let framework = if options.backend {
        options
            .framework_path
            .as_deref()
            .unwrap_or_else(|| Path::new("/framework"))
    } else {
        Path::new("/framework")
    };
    for item in [
        "Cargo.toml",
        "build.rs",
        "Cargo.lock",
        "rust-toolchain.toml",
        "README.md",
        "docs/agents.md",
        "LICENSE-MIT",
        "LICENSE-APACHE",
        "deny.toml",
        "src/",
        "route-codegen/",
        "public/vendor/",
    ] {
        let source = serde_json::to_string(&format!("/{item}"))?;
        let mut target_path = framework
            .join(item)
            .to_str()
            .context("framework path must be UTF-8")?
            .to_owned();
        if item.ends_with('/') && !target_path.ends_with('/') {
            target_path.push('/');
        }
        let target = serde_json::to_string(&target_path)?;
        docker.push_str(&format!("COPY --from=tisser [{source}, {target}]\n"));
    }
    if !options.backend {
        docker.push_str(&format!(
            "RUN cargo install --locked --path /framework{}\n",
            if options.native_javascript {
                " --features javascript"
            } else {
                ""
            }
        ));
    }
    docker.push_str("COPY . .\n");
    match options.package_manager {
        PackageManager::Npm => docker.push_str("RUN if [ -f package-lock.json ]; then npm ci; else npm install; fi\n"),
        PackageManager::Bun => docker.push_str("RUN if [ -f bun.lock ] || [ -f bun.lockb ]; then bun install --frozen-lockfile; else bun install; fi\n"),
        PackageManager::None => {}
    }
    if options.backend {
        if options.orm == Orm::Diesel {
            docker.push_str("RUN apt-get update && apt-get install -y --no-install-recommends libsqlite3-dev && rm -rf /var/lib/apt/lists/*\n");
        }
        docker.push_str(&format!(r#"RUN if [ ! -f Cargo.lock ]; then cargo generate-lockfile; fi && cargo build --locked --release
RUN target/release/{name} build
RUN mkdir -p /deploy/.next-rust/generations && \
    cp -a app public tisser.toml sitemap.toml Cargo.lock dist /deploy/ && \
    generation="$(dirname "$(readlink dist)")" && \
    cp -a "$generation" /deploy/.next-rust/generations/ && \
    for f in redirects.toml .env.public; do if [ -f "$f" ]; then cp "$f" /deploy/; fi; done
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates{sqlite} && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=build /app/target/release/{name} /usr/local/bin/site
COPY --chown=10001:10001 --from=build /deploy/ /app/
RUN chown 10001:10001 /app
USER 10001:10001
EXPOSE 3000
CMD ["site", "serve", "--no-build", "--bind", "0.0.0.0:3000"]
"#, name=options.name, sqlite=if options.orm == Orm::Diesel {" libsqlite3-0"} else {""}));
    } else {
        docker.push_str("RUN tiss build && tiss nginx-headers > /tisser-headers.conf && mkdir /export && cp -a dist/. /export/\nFROM nginx:alpine\nCOPY --from=build /export/ /usr/share/nginx/html/\nCOPY --from=build /tisser-headers.conf /etc/nginx/tisser-headers.conf\nCOPY nginx.conf /etc/nginx/conf.d/default.conf\n");
        files.insert("nginx.conf", crate::security::nginx_static_config());
    }
    files.insert("Dockerfile", docker);
    files.insert(
        ".dockerignore",
        "target\n.next-rust\ndist\nnode_modules\n.git\n.env\n.env.*\n!.env.public\n*.sqlite3\n",
    );
    Ok(())
}
