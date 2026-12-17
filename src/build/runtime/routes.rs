//! Runtime route matching and protected publication access.
use crate::build::{
    filesystem::{ensure_directory, reject_symlink, safe_relative, verify_existing},
    manifest::{Entry, Kind},
    publication,
};
use crate::{
    file_index, isr,
    metadata::Metadata,
    routing::{RoutePattern, canonical_page},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
pub(in crate::build) struct RuntimeRoute {
    pub(in crate::build) filename: String,
    pub(in crate::build) pattern: RoutePattern,
    pub(in crate::build) kind: Kind,
    pub(in crate::build) server_only: bool,
    pub(in crate::build) guards: crate::guard::Chain,
    pub(in crate::build) private_static: bool,
    pub(in crate::build) source: String,
    pub(in crate::build) layouts: Vec<String>,
    pub(in crate::build) inherited: Metadata,
    pub(in crate::build) default_data: Option<Value>,
    pub(in crate::build) seed_data: BTreeMap<String, Arc<Value>>,
    pub(in crate::build) policy: Option<isr::IsrPolicy>,
    pub(in crate::build) key: String,
}
impl RuntimeRoute {
    pub(in crate::build) fn match_path(&self, path: &str) -> Option<Value> {
        if self.kind == Kind::Fragment {
            let parent = path.strip_suffix(&self.filename)?.strip_suffix('/')?;
            if parent.ends_with('/') {
                return None;
            }
            self.pattern
                .match_path(if parent.is_empty() { "/" } else { parent })
        } else {
            self.pattern.match_path(path)
        }
    }
    pub(in crate::build) fn canonical(&self, path: &str, trailing_slash: bool) -> String {
        if self.kind == Kind::Fragment {
            path.to_owned()
        } else {
            canonical_page(path.trim_matches('/'), trailing_slash)
        }
    }
    pub(in crate::build) fn matches_output(&self, output: &str) -> bool {
        let path = if self.kind == Kind::Page {
            if output == "index.html" {
                "/".to_owned()
            } else if let Some(parent) = output.strip_suffix("/index.html") {
                format!("/{parent}/")
            } else {
                format!("/{output}")
            }
        } else {
            format!("/{output}")
        };
        self.match_path(&path).is_some()
    }
    pub(in crate::build) fn private_filename(&self, canonical: &str) -> String {
        let path = canonical.trim_matches('/');
        if self.kind == Kind::Fragment {
            path.to_owned()
        } else if path.is_empty() {
            "index.html".into()
        } else {
            format!("{path}/index.html")
        }
    }
}

#[derive(Default)]
pub(in crate::build) struct PrivatePublication {
    pub(in crate::build) root: Option<PathBuf>,
    pub(in crate::build) entries: BTreeMap<String, String>,
}
impl PrivatePublication {
    pub(in crate::build) fn from_entries(output: &Path, entries: &BTreeMap<String, Entry>) -> Self {
        if entries.is_empty() {
            return Self::default();
        }
        Self {
            root: publication::private_output(output),
            entries: entries
                .iter()
                .filter_map(|(path, entry)| {
                    entry
                        .route_source
                        .as_ref()
                        .map(|source| (path.clone(), source.clone()))
                })
                .collect(),
        }
    }
    pub(in crate::build) fn load(
        output: &Path,
        entries: &BTreeMap<String, Entry>,
        routes: &[RuntimeRoute],
    ) -> Result<Self> {
        let private = Self::from_entries(output, entries);
        if !entries.is_empty() {
            let root = private
                .root
                .as_ref()
                .context("private output requires a complete managed generation; rebuild site")?;
            ensure_directory(root, false)?;
            let (inventory, _) = file_index::Inventory::read(root, None, true)?;
            ensure!(
                inventory.files.len() == entries.len(),
                "private publication inventory differs; rebuild site"
            );
            for (path, entry) in entries {
                ensure!(
                    routes.iter().any(|route| route.private_static
                        && route.kind == entry.kind
                        && entry.route_source.as_deref() == Some(route.source.as_str())
                        && route.matches_output(path)),
                    "private publication route changed; rebuild site"
                );
                ensure!(
                    verify_existing(&root.join(path), entry, false)?.is_some(),
                    "private output missing or modified; rebuild site"
                );
            }
        }
        Ok(private)
    }
    pub(in crate::build) async fn read(
        &self,
        route: &RuntimeRoute,
        canonical: &str,
    ) -> Result<Option<String>> {
        let name = route.private_filename(canonical);
        if self
            .entries
            .get(&name)
            .is_none_or(|source| source != &route.source)
        {
            return Ok(None);
        }
        let root = self.root.as_ref().context("missing private generation")?;
        ensure!(safe_relative(&name), "invalid private output");
        let mut current = root.clone();
        ensure_directory(&current, false)?;
        for segment in name.split('/') {
            current.push(segment);
            reject_symlink(&current)?;
        }
        Ok(Some(
            tokio::fs::read_to_string(current)
                .await
                .context("read private output")?,
        ))
    }
}

pub(in crate::build) fn validate_runtime_output(
    output: &str,
    source: Option<&str>,
    routes: &[RuntimeRoute],
) -> Result<()> {
    let json_endpoint = source
        .filter(|name| crate::api::is_json_source(name))
        .and_then(|_| output.strip_suffix("/index.json"))
        .map(|folder| format!("/{folder}"));
    for route in routes
        .iter()
        .filter(|route| route.server_only || route.policy.is_some())
    {
        if !route.matches_output(output)
            && !json_endpoint
                .as_ref()
                .is_some_and(|path| route.match_path(path).is_some())
        {
            continue;
        }
        let specific_static = route.guards.is_empty()
            && source.is_some_and(|source| {
                let endpoint = &route.filename;
                let (pattern, name) = source.rsplit_once('/').unwrap_or(("", source));
                name == endpoint.as_str()
                    && RoutePattern::parse(pattern)
                        .is_ok_and(|pattern| pattern.specificity() > route.pattern.specificity())
            });
        ensure!(
            specific_static,
            "static output {output} conflicts with request-time route app/{}",
            route.source
        );
    }
    Ok(())
}
