//! Shared CLI for standalone sites and compiled application backends.
use crate::{
    build::{BuildMode, BuildOptions, Builder},
    dev::DevWatcher,
    scaffold, server,
};
use anyhow::{Context, Result, ensure};
use axum::Router;
use clap::{Args, Parser, Subcommand};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};

mod backend_process;

#[derive(Parser)]
#[command(
    name = "tiss",
    version,
    about = "Tisser — HTML-first Rust web framework"
)]
struct Cli {
    /// Site directory containing app/ and optional public/.
    #[arg(long, global = true, default_value = ".")]
    site: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Parser)]
#[command(name = "tiss", version, about = "Tisser application backend")]
struct BackendCli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Clone, Debug, Args)]
pub struct BuildArgs {
    /// Rebuild all outputs and fetch all collection data.
    #[arg(long)]
    pub full: bool,
    /// Skip link and asset warnings.
    #[arg(long)]
    pub nocheck: bool,
    /// Test static and request-time template rendering using fixtures.
    #[arg(long)]
    pub test_render: bool,
    /// Upper memory budget for the build, e.g. 2048MiB or 2GiB (bare numbers are MiB).
    #[arg(long, value_parser = parse_memory_limit)]
    pub memory_limit: Option<u64>,
}
#[derive(Clone, Debug, Args)]
pub struct DevArgs {
    #[arg(long, default_value = "127.0.0.1:3000")]
    pub bind: SocketAddr,
}
#[derive(Clone, Debug, Args)]
pub struct ServeArgs {
    #[arg(long, default_value = "127.0.0.1:3000")]
    pub bind: SocketAddr,
    #[arg(long)]
    pub no_build: bool,
}
impl Default for ServeArgs {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:3000".parse().expect("local address"),
            no_build: false,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Initialize an independent project in an empty directory.
    #[command(alias = "new")]
    Init(scaffold::InitArgs),
    /// Generate dist/ and reuse unchanged outputs.
    Build(BuildArgs),
    /// Check the site without publishing.
    Check(BuildArgs),
    /// Audit the existing dist/ sitemap and HTML metadata for SEO.
    #[command(alias = "audit")]
    SeoAudit {
        /// Exit unsuccessfully if the audit reports any warnings.
        #[arg(long)]
        strict: bool,
    },
    /// Report source-declared guarded routes without compiling or building.
    Guards {
        /// Emit a machine-readable inventory.
        #[arg(long)]
        json: bool,
    },
    /// Watch templates and assets and restart compiled application code when it changes.
    Dev(DevArgs),
    /// Print Nginx header directives for the existing static publication.
    NginxHeaders,
    /// Build and serve the site.
    Serve(ServeArgs),
}

pub async fn run() -> Result<()> {
    let cli = Cli::parse();
    if let Command::Init(args) = cli.command {
        let (root, options) = args.resolve(&cli.site)?;
        println!("Project {}", root.display());
        println!("{}", toml::to_string_pretty(&options)?);
        scaffold::initialize(&root, &options)?;
        println!(
            "Initialized {}. Run tiss --site {} dev",
            root.display(),
            root.display()
        );
        return Ok(());
    }
    let root = cli.site.canonicalize().context("open site directory")?;
    // This is a source inventory, not an invocation of the application.
    if let Command::Guards { json } = cli.command {
        return crate::guard_inventory::print(&root, json);
    }
    if let Command::SeoAudit { strict } = cli.command {
        return crate::audit::run(&root, strict);
    }
    if matches!(cli.command, Command::NginxHeaders) {
        return export_nginx(&Builder::new(root)).await;
    }
    if let Some(project) = backend_process::Project::discover(&root)? {
        return project.run(cli.command).await;
    }
    execute(Builder::new(root), Router::new(), cli.command).await
}

/// Execute the same build/dev/serve commands in an application-owned Rust
/// backend, retaining its registered hooks, router and data providers.
pub async fn backend(builder: Builder, router: Router) -> Result<()> {
    let cli = BackendCli::parse();
    execute(
        builder,
        router,
        cli.command.unwrap_or(Command::Serve(ServeArgs::default())),
    )
    .await
}

async fn execute(builder: Builder, router: Router, command: Command) -> Result<()> {
    match command {
        Command::Init(_) => anyhow::bail!("initialize from the standalone tiss executable"),
        Command::Build(args) => run_build(&builder, args, true).await?,
        Command::Check(args) => run_build(&builder, args, false).await?,
        Command::SeoAudit { strict } => crate::audit::run(builder.root(), strict)?,
        Command::Guards { json } => crate::guard_inventory::print(builder.root(), json)?,
        Command::NginxHeaders => export_nginx(&builder).await?,
        Command::Dev(args) => {
            let reload = crate::dev_reload::DevReload::default();
            let watcher = DevWatcher::from_builder(builder.clone())?.with_reload(reload.clone());
            println!("{}", builder.rebuild(BuildMode::Incremental).await?);
            let app = reload.router(server::with_site(router, builder.clone()));
            tokio::select! {
                result = watcher.run() => result?,
                result = server::serve(app, args.bind) => result?,
                result = tokio::signal::ctrl_c() => result?,
            }
        }
        Command::Serve(args) => {
            if args.no_build {
                builder.load_runtime_async().await?;
            } else {
                println!("{}", builder.rebuild(BuildMode::Incremental).await?);
            }
            ensure!(
                builder.output_dir().is_dir(),
                "dist/ does not exist; build the site first"
            );
            server::serve(server::with_site(router, builder), args.bind).await?;
        }
    }
    Ok(())
}

async fn export_nginx(builder: &Builder) -> Result<()> {
    ensure!(
        builder.output_dir().is_dir(),
        "build the site before exporting headers"
    );
    builder.load_runtime_async().await?;
    print!(
        "{}",
        crate::security::nginx_headers(&builder.published_snapshot().files.security)?
    );
    Ok(())
}

fn parse_memory_limit(value: &str) -> Result<u64, String> {
    let value = value.trim().to_ascii_lowercase();
    let digits = value.bytes().take_while(u8::is_ascii_digit).count();
    let (number, suffix) = value.split_at(digits);
    let scale = match suffix {
        "" | "m" | "mib" => 1024 * 1024,
        "g" | "gib" => 1024 * 1024 * 1024,
        "k" | "kib" => 1024,
        "b" => 1,
        _ => return Err("use a positive integer in bytes, KiB, MiB or GiB".into()),
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(scale))
        .filter(|n| *n > 0)
        .ok_or_else(|| "invalid build memory limit".into())
}

async fn run_build(builder: &Builder, args: BuildArgs, publish: bool) -> Result<()> {
    let limited;
    let builder = if let Some(limit) = args.memory_limit {
        limited = builder.clone().with_build_memory_limit(limit);
        &limited
    } else {
        builder
    };
    let report = builder
        .rebuild_with(BuildOptions {
            mode: if args.full {
                BuildMode::Full
            } else {
                BuildMode::Incremental
            },
            check: !args.nocheck,
            test_render: args.test_render,
            publish,
        })
        .await?;
    println!("{report}");
    Ok(())
}

impl Command {
    fn backend_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        match self {
            Self::Build(options) | Self::Check(options) => {
                args.push(
                    if matches!(self, Self::Check(_)) {
                        "check"
                    } else {
                        "build"
                    }
                    .into(),
                );
                if options.full {
                    args.push("--full".into());
                }
                if options.nocheck {
                    args.push("--nocheck".into());
                }
                if options.test_render {
                    args.push("--test-render".into());
                }
                if let Some(bytes) = options.memory_limit {
                    args.extend(["--memory-limit".into(), format!("{bytes}B")]);
                }
            }
            Self::Dev(options) => {
                args.extend(["dev".into(), "--bind".into(), options.bind.to_string()])
            }
            Self::Serve(options) => {
                args.extend(["serve".into(), "--bind".into(), options.bind.to_string()]);
                if options.no_build {
                    args.push("--no-build".into());
                }
            }
            Self::Guards { json } => {
                args.push("guards".into());
                if *json {
                    args.push("--json".into());
                }
            }
            Self::NginxHeaders => args.push("nginx-headers".into()),
            Self::SeoAudit { .. } => unreachable!("SEO audit uses published files directly"),
            Self::Init(_) => unreachable!("standalone initialization"),
        }
        args
    }
}

fn cargo_manifest(root: &Path) -> PathBuf {
    root.join("Cargo.toml")
}

#[cfg(test)]
mod resource_tests {
    use super::*;
    #[test]
    fn memory_limit_passes_through_backend_and_rejects_invalid_values() {
        let args = BackendCli::try_parse_from(["tiss", "build", "--memory-limit", "2GiB"]).unwrap();
        let forwarded = args.command.unwrap().backend_args();
        let mut cli = vec!["backend".to_owned()];
        cli.extend(forwarded);
        let backend = BackendCli::try_parse_from(cli).unwrap();
        assert!(matches!(
            backend.command,
            Some(Command::Build(BuildArgs {
                memory_limit: Some(2_147_483_648),
                ..
            }))
        ));
        assert!(parse_memory_limit("0").is_err());
        assert!(parse_memory_limit("999999999999999999999GiB").is_err());
        assert_eq!(parse_memory_limit("256").unwrap(), 256 * 1024 * 1024);
    }
}
