use crate::routing::{RoutePattern, is_route_group};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

/// Generate the API route registration module for a Cargo application.
pub fn generate() -> Result<()> {
    generate_cargo(false)
}

/// Generate API routes exclusively under the existing `app/api` directory.
///
/// Intended for API-only applications that validate app source guards on startup
/// through Tisser's Builder. For grouped roots use `generate`. For source-based
/// guards use `tisser_codegen::app::generate` and `tisser::app!`.
pub fn generate_ungrouped() -> Result<()> {
    generate_cargo(true)
}

fn generate_cargo(ungrouped: bool) -> Result<()> {
    let root = std::env::var_os("CARGO_MANIFEST_DIR").context("missing CARGO_MANIFEST_DIR")?;
    let out = std::env::var_os("OUT_DIR").context("missing OUT_DIR")?;
    let root = Path::new(&root);
    let app = root.join("app");
    let watch = if ungrouped {
        let api = app.join("api");
        ensure!(
            fs::symlink_metadata(&api)?.is_dir(),
            "app/api must be a real directory"
        );
        api
    } else {
        // Watch the parent even if the first API directory does not exist yet.
        app
    };
    let app = root.canonicalize()?.join("app");
    let (files, guards) = if ungrouped {
        let app_guard = app.join("guard.rs");
        ensure!(
            !app_guard.exists(),
            "guard.rs requires tisser::app::generate() and tisser::app!(builder)"
        );
        discover_tree(&app, &app.join("api"))?
    } else {
        discover_tree(&app, &app)?
    };
    println!("cargo:rerun-if-changed={}", watch.display());
    write_legacy(&Path::new(&out).join("tisser_api.rs"), &files, &guards)
}

/// Generate registrations without requiring Cargo environment variables.
pub fn generate_at(root: &Path, output: &Path) -> Result<()> {
    let (files, guards) = discover(root)?;
    write_legacy(output, &files, &guards)
}

fn write_legacy(output: &Path, files: &ApiFiles, guards: &BTreeSet<String>) -> Result<()> {
    ensure!(
        guards.is_empty(),
        "guard.rs requires tisser::app::generate() and tisser::app!(builder)"
    );
    fs::write(output, source(files, guards, false)?).context("write generated API routes")
}

pub fn generate_app_at(root: &Path, out: &Path) -> Result<()> {
    let (files, guards) = discover(root)?;
    let legacy = if guards.is_empty() {
        source(&files, &guards, false)?
    } else {
        "{ compile_error!(\"guard.rs requires tisser::app!(builder), not api_routes!()\"); }\n"
            .into()
    };
    fs::write(out.join("tisser_api.rs"), legacy)?;
    fs::write(
        out.join("tisser_app_api.rs"),
        source(&files, &guards, true)?,
    )
    .context("write guarded API registrations")
}

pub type ApiFiles = Vec<(PathBuf, RoutePattern)>;

pub fn is_json_source(path: &str) -> bool {
    let Some(folder) = path.strip_suffix("/response.json") else {
        return false;
    };
    let mut parts = folder.split('/');
    parts.find(|part| !is_route_group(part)) == Some("api")
        && !folder.split('/').any(|part| part.starts_with(['_', '.']))
}

pub fn discover(root: &Path) -> Result<(ApiFiles, BTreeSet<String>)> {
    let app = root.canonicalize()?.join("app");
    discover_tree(&app, &app)
}

fn discover_tree(app: &Path, scan_root: &Path) -> Result<(ApiFiles, BTreeSet<String>)> {
    let mut files = Vec::new();
    let mut guards = BTreeSet::new();
    if scan_root.exists() {
        ensure!(
            fs::symlink_metadata(app)?.is_dir(),
            "app must be a real directory"
        );
        ensure!(scan_root.is_dir(), "API source root must be a directory");
        for entry in WalkDir::new(scan_root).sort_by_file_name() {
            let entry = entry?;
            ensure!(
                !entry.file_type().is_symlink(),
                "symlink in app: {}",
                entry.path().display()
            );
            if entry.file_type().is_file() && entry.file_name() == "guard.rs" {
                let relative = relative_name(app, entry.path())?;
                if let Some(scope) = crate::guards::scope_for_file(&relative) {
                    RoutePattern::parse(scope)?;
                    guards.insert(scope.to_owned());
                }
            }
            if entry.file_type().is_file() && entry.file_name() == "route.rs" {
                let parent = entry.path().parent().context("API route parent")?;
                let relative = parent.strip_prefix(app)?;
                let parts = relative
                    .components()
                    .map(|s| {
                        s.as_os_str()
                            .to_str()
                            .context("API route path must be UTF-8")
                    })
                    .collect::<Result<Vec<_>>>()?;
                if parts
                    .iter()
                    .any(|s| s.starts_with('_') || s.starts_with('.'))
                {
                    continue;
                }
                if parts.iter().find(|part| !is_route_group(part)).copied() != Some("api") {
                    continue;
                }
                let pattern = RoutePattern::parse(&parts.join("/"))?;
                files.push((entry.path().to_owned(), pattern));
            }
        }
    }
    Ok((files, guards))
}

fn source(
    files: &[(PathBuf, RoutePattern)],
    guards: &BTreeSet<String>,
    with_builder: bool,
) -> Result<String> {
    let mut registrations = BTreeMap::new();
    let mut shapes = BTreeSet::new();
    let mut result = String::from("{\n");
    for (index, (path, pattern)) in files.iter().enumerate() {
        let path = path.to_str().context("API source path must be UTF-8")?;
        result.push_str(&format!("#[path = {path:?}] mod __tisser_api_{index};\n"));
        for (route, shape) in pattern.axum_paths() {
            ensure!(shapes.insert(shape.clone()), "ambiguous API route: {route}");
            registrations.insert(route, index);
        }
    }
    if with_builder {
        let guarded = files.iter().any(|(_, pattern)| {
            guards
                .iter()
                .any(|scope| crate::guards::contains(scope, pattern.name()))
        });
        let name = if guarded { "builder" } else { "_builder" };
        result.push_str(&format!("|{name}: &::tisser::build::Builder| {{\n"));
    }
    result.push_str("::tisser::axum::Router::new()\n");
    for (route, index) in registrations {
        let pattern = files[index].1.name();
        if with_builder
            && guards
                .iter()
                .any(|scope| crate::guards::contains(scope, pattern))
        {
            result.push_str(&format!(
                ".route({route:?}, builder.guard_api({pattern:?}, __tisser_api_{index}::route()))\n"
            ));
        } else if with_builder {
            result.push_str(&format!(
                ".route({route:?}, ::tisser::api::with_static_json({pattern:?}, __tisser_api_{index}::route()))\n"
            ));
        } else {
            result.push_str(&format!(
                ".route({route:?}, __tisser_api_{index}::route())\n"
            ));
        }
    }
    if with_builder {
        result.push_str("}\n");
    }
    result.push_str("}\n");
    Ok(result)
}

pub(crate) fn safe_relative(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', ':', '\0'])
        && name
            .split('/')
            .all(|s| !s.is_empty() && s != "." && s != "..")
        && Path::new(name)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

pub(crate) fn relative_name(base: &Path, path: &Path) -> Result<String> {
    let name = path
        .strip_prefix(base)?
        .components()
        .map(|c| c.as_os_str().to_str().context("non-UTF-8 filename"))
        .collect::<Result<Vec<_>>>()?
        .join("/");
    ensure!(safe_relative(&name), "unsupported filename: {name}");
    Ok(name)
}
