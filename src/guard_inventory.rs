//! Read-only inventory of source-declared route guards. No application code,
//! providers, rendering, or public/private publication is involved.
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{collections::BTreeSet, fmt, path::Path};

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Page,
    Fragment,
    Api,
}
impl Kind {
    fn label(&self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::Fragment => "fragment",
            Self::Api => "api",
        }
    }
}
#[derive(Serialize)]
struct Route {
    kind: Kind,
    /// HTML route patterns or actual generated Axum registration paths.
    paths: Vec<String>,
    source: String,
    guards: Vec<String>,
}
#[derive(Serialize)]
struct Report {
    coverage: &'static str,
    guard_files: Vec<String>,
    routes: Vec<Route>,
    unused_guard_files: Vec<String>,
}

fn guard_file(scope: &str) -> String {
    if scope.is_empty() {
        "app/guard.rs".into()
    } else {
        format!("app/{scope}/guard.rs")
    }
}
fn inherited(scopes: &BTreeSet<String>, folder: &str) -> Vec<String> {
    crate::guard::matching_scopes(scopes, folder)
        .iter()
        .map(|scope| guard_file(scope))
        .collect()
}
fn scan(root: &Path) -> Result<Report> {
    let app = root.join("app");
    let root_meta = std::fs::symlink_metadata(&app).context("open app directory")?;
    ensure!(root_meta.is_dir(), "app must be a real directory");
    let (inventory, _) = crate::file_index::Inventory::read(&app, None, false)?;
    let scopes = crate::guard::scopes(&inventory.files)?;
    let guard_files: Vec<_> = scopes.iter().map(|scope| guard_file(scope)).collect();
    let mut routes = Vec::new();
    if !scopes.is_empty() {
        for source in &inventory.files {
            let (folder, filename) = source.rsplit_once('/').unwrap_or(("", source));
            if !crate::routing::is_endpoint_file(filename)
                || folder
                    .split('/')
                    .any(|part| part.starts_with('_') || part.starts_with('.'))
            {
                continue;
            }
            let guards = inherited(&scopes, folder);
            if guards.is_empty() {
                continue;
            }
            let pattern = crate::routing::RoutePattern::parse(folder)
                .with_context(|| format!("route app/{source}"))?;
            let logical = pattern
                .name()
                .split('/')
                .filter(|part| !part.is_empty() && !crate::routing::is_route_group(part))
                .collect::<Vec<_>>()
                .join("/");
            let (kind, path) = if filename == "page.html" {
                (Kind::Page, format!("/{logical}"))
            } else {
                (
                    Kind::Fragment,
                    if logical.is_empty() {
                        format!("/{filename}")
                    } else {
                        format!("/{logical}/{filename}")
                    },
                )
            };
            routes.push(Route {
                kind,
                paths: vec![path],
                source: format!("app/{source}"),
                guards,
            });
        }
        // Reuse the exact discovery used by the compiled API router, including
        // its route groups, exclusions and optional catch-all aliases.
        let (apis, api_scopes) = crate::api::discover(root)?;
        ensure!(
            scopes == api_scopes,
            "guard declarations changed during inventory; rerun tiss guards"
        );
        let canonical_app = root.canonicalize()?.join("app");
        for (source, pattern) in apis {
            let guards = inherited(&scopes, pattern.name());
            if !guards.is_empty() {
                routes.push(Route {
                    kind: Kind::Api,
                    paths: pattern
                        .axum_paths()
                        .into_iter()
                        .map(|(path, _)| path)
                        .collect(),
                    source: format!(
                        "app/{}",
                        crate::build::relative_name(&canonical_app, &source)?
                    ),
                    guards,
                });
            }
        }
    }
    routes.sort_by(|a, b| a.paths.cmp(&b.paths).then_with(|| a.source.cmp(&b.source)));
    let used: BTreeSet<_> = routes
        .iter()
        .flat_map(|route| route.guards.iter())
        .collect();
    let unused_guard_files = guard_files
        .iter()
        .filter(|file| !used.contains(file))
        .cloned()
        .collect();
    Ok(Report {
        coverage: "source",
        guard_files,
        routes,
        unused_guard_files,
    })
}
impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{} guarded endpoints ({} guard files)",
            self.routes.len(),
            self.guard_files.len()
        )?;
        for route in &self.routes {
            writeln!(f, "\n{:8} {}", route.kind.label(), route.paths.join(", "))?;
            writeln!(f, "         {}", route.source)?;
            writeln!(f, "         guards: {}", route.guards.join(" -> "))?;
        }
        if !self.unused_guard_files.is_empty() {
            writeln!(f, "\nGuard files with no discovered endpoints:")?;
            for file in &self.unused_guard_files {
                writeln!(f, "  {file}")?;
            }
        }
        write!(
            f,
            "\nSource-declared coverage only; dynamic patterns are not expanded. Custom routes, middleware and compiled policy behavior are not inspected."
        )
    }
}
pub(crate) fn print(root: &Path, json: bool) -> Result<()> {
    let report = scan(root)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{report}");
    }
    Ok(())
}
