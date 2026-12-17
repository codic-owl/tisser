//! Selection and rendering of route-local error and not-found templates.
use super::RuntimeSite;
use crate::build::{
    decoration::{Decoration, Surface},
    directives,
    manifest::{RenderPlan, StaticRow},
    renderer::render_page,
};
use crate::{metadata::Metadata, routing::RoutePattern};
use anyhow::Result;
use serde_json::{Map, Value};
use std::sync::Arc;
impl RuntimeSite {
    pub(super) fn status_html(&self, path: &str, status: u16) -> Result<Option<String>> {
        let suffix = if status == 404 { "not-found" } else { "error" };
        let fragment = path
            .rsplit('/')
            .next()
            .filter(|name| crate::routing::is_fragment_file(name));
        if fragment.is_none()
            && (path.starts_with("/_next-rust/")
                || path.starts_with("/api/")
                || path.rsplit('/').next().is_some_and(|p| p.contains('.')))
        {
            return Ok(None);
        }
        let matched = self.match_route(path);
        let mut candidates = Vec::new();
        let mut params = Value::Object(Map::new());
        if let Some((route, ref route_params)) = matched {
            params = route_params.clone();
            let mut folder = route.pattern.name();
            if let Some(filename) = fragment {
                let specific = format!("{}.{suffix}.html", filename.trim_end_matches(".html"));
                candidates.push(if folder.is_empty() {
                    specific
                } else {
                    format!("{folder}/{specific}")
                });
            }
            loop {
                candidates.push(if folder.is_empty() {
                    format!("{suffix}.html")
                } else {
                    format!("{folder}/{suffix}.html")
                });
                if folder.is_empty() {
                    break;
                }
                folder = folder.rsplit_once('/').map_or("", |(parent, _)| parent);
            }
        } else if status == 404 {
            // An unmatched public URL may inherit a nested 404, but never a
            // guarded template: no route authorization has run for it.
            let parent = fragment
                .and_then(|name| path.strip_suffix(name))
                .unwrap_or(path);
            let parts: Vec<_> = parent
                .trim_matches('/')
                .split('/')
                .filter(|p| !p.is_empty())
                .collect();
            if !self.has_status_templates {
                return Ok(None);
            }
            let mut matching = Vec::new();
            for (source, template) in self.sources.iter() {
                let Some((folder, filename)) = source.rsplit_once('/') else {
                    continue;
                };
                if filename != "not-found.html"
                    || !template.guards.is_empty()
                    || folder
                        .split('/')
                        .any(|part| part.starts_with('_') || part.starts_with('.'))
                {
                    continue;
                }
                let Ok(pattern) = RoutePattern::parse(folder) else {
                    continue;
                };
                for depth in (0..=parts.len()).rev() {
                    if let Some(found) =
                        pattern.match_path(&format!("/{}", parts[..depth].join("/")))
                    {
                        matching.push((depth, pattern.specificity(), source.clone(), found));
                        break;
                    }
                }
            }
            matching.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| a.2.cmp(&b.2))
            });
            if let Some((_, _, source, found)) = matching.into_iter().next() {
                candidates.push(source);
                params = found;
            }
        }
        let Some(source) = candidates.into_iter().find(|name| {
            self.sources.contains_key(name)
                && name != "not-found.html"
                && (matched.is_some() || self.sources[name].guards.is_empty())
        }) else {
            return Ok(None);
        };
        let mut layouts = Vec::new();
        if fragment.is_none() {
            let folder = source.rsplit_once('/').map_or("", |(folder, _)| folder);
            let parts: Vec<_> = folder.split('/').filter(|s| !s.is_empty()).collect();
            for depth in 0..=parts.len() {
                let layout = if depth == 0 {
                    "layout.html".to_owned()
                } else {
                    format!("{}/layout.html", parts[..depth].join("/"))
                };
                if self.sources.contains_key(&layout) {
                    layouts.push(layout);
                }
            }
        }
        let title = if status == 404 {
            "Page Not Found"
        } else {
            "Something went wrong"
        };
        let plan = RenderPlan {
            source,
            layouts,
            route: path.to_owned(),
            params,
            data: StaticRow::Memory(Arc::new(serde_json::json!({"title":title,"status":status}))),
            metadata: (fragment.is_none()).then(|| {
                Box::new(Metadata {
                    title: Some(title.into()),
                    robots: Some("noindex, nofollow".into()),
                    ..Default::default()
                })
            }),
        };
        let html = render_page(
            &plan,
            &self.sources,
            &self.images,
            &self.public_env,
            false,
            directives::Access::Server,
        )?
        .html;
        let surface = if fragment.is_none() {
            Surface::StatusPage
        } else {
            Surface::StatusFragment
        };
        let decorated = Decoration::new(
            &self.config,
            &self.base,
            &self.images,
            &self.assets,
            self.navigation.as_ref(),
        )
        .apply(html, &plan, surface)?;
        Ok(Some(decorated.html))
    }
}
