//! Evaluate dirty plans against the previous manifest.
use super::filesystem::{write_asset_atomic, write_atomic};
use super::{
    decoration::{Decoration, Surface},
    directives,
};
use super::{
    filesystem::{digest, verify_existing},
    manifest::{Dependencies, Entry, Input, Kind, Plan, Sources, dependency_hash},
    renderer::TemplateCache,
    reports::{BuildMode, RebuildReason},
};
use crate::{
    assets::{AssetCatalog, AssetDeps},
    env::{EnvDeps, PublicEnv},
    htmx,
    images::{self, ImageCatalog},
    navigation, prefetch, sitemap,
};
use anyhow::{Context, Result};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

pub(super) enum Decision {
    Reused(Box<Entry>),
    Build(RebuildReason),
}

pub(super) enum Outcome {
    Reused(Entry),
    Built(Entry, RebuildReason),
}

#[derive(Clone, Copy)]
pub(super) struct Evaluation<'a> {
    pub(super) sources: &'a Arc<Sources>,
    pub(super) templates: &'a TemplateCache,
    pub(super) public_env: &'a Arc<PublicEnv>,
    pub(super) images: &'a Arc<ImageCatalog>,
    pub(super) assets: &'a AssetCatalog,
    pub(super) base: &'a url::Url,
    pub(super) dist: &'a Path,
    pub(super) spool: &'a Path,
    pub(super) mode: BuildMode,
    pub(super) prefetch: &'a crate::config::PrefetchConfig,
    pub(super) htmx: &'a htmx::HtmxConfig,
    pub(super) security: &'a crate::security::SecurityConfig,
    pub(super) navigation: Option<&'a navigation::Script>,
    pub(super) auto_images: bool,
    pub(super) fast_index: bool,
    pub(super) indexed_outputs: &'a AtomicUsize,
    pub(super) private: bool,
}
#[derive(Default)]
struct RenderFacts {
    dependencies: Dependencies,
    image_dependencies: Dependencies,
    env_dependencies: EnvDeps,
    asset_dependencies: AssetDeps,
    auto_image_dependencies: images::AutoDependencies,
    auto_image_candidate: bool,
    navigation_candidate: bool,
    htmx_usage: htmx::Usage,
    opted: prefetch::Eligibility,
    sitemap_content: Option<sitemap::ContentRecord>,
}

impl Evaluation<'_> {
    pub(super) fn dependencies_match(&self, entry: &Entry, plan: &Plan) -> bool {
        entry
            .dependencies
            .iter()
            .all(|(name, hash)| dependency_hash(self.sources, name) == hash.as_deref())
            && self.public_env.matches(&entry.env_dependencies)
            && entry
                .image_dependencies
                .iter()
                .all(|(name, hash)| self.images.get(name).map(|s| &s.fingerprint) == hash.as_ref())
            && entry.auto_image_policy == (self.auto_images && entry.auto_image_candidate)
            && entry
                .auto_image_dependencies
                .iter()
                .all(|(name, hash)| self.images.get(name).map(|i| &i.fingerprint) == hash.as_ref())
            && entry
                .asset_dependencies
                .iter()
                .all(|(name, hash)| self.assets.get(name).map(|a| &a.hash) == hash.as_ref())
            && (entry.prefetch_enabled
                == prefetch::Eligibility {
                    opt_in: entry.prefetch_opt_in,
                    opt_out: entry.prefetch_opt_out,
                }
                .enabled(self.prefetch))
            && (!matches!(plan.kind, Kind::Page | Kind::NotFound)
                || (entry.htmx_injected == entry.htmx_usage.inject(self.htmx)
                    && entry.htmx_security
                        == self
                            .security
                            .htmx_policy()
                            .filter(|_| entry.htmx_usage.active(self.htmx))))
            && (!entry.navigation_candidate
                || entry.navigation_script.as_deref() == self.navigation.map(|s| s.path.as_str()))
            && (self.private
                || plan.kind != Kind::Page
                || entry
                    .sitemap_content
                    .as_ref()
                    .is_some_and(sitemap::ContentRecord::current))
    }

    pub(super) fn decision(
        &self,
        path: &str,
        plan: &Plan,
        previous: Option<&Entry>,
    ) -> Result<Decision> {
        let reason = match previous {
            _ if self.mode == BuildMode::Full => RebuildReason::FullBuild,
            None => RebuildReason::NewOutput,
            Some(entry) if entry.kind != plan.kind || entry.key != plan.key => {
                RebuildReason::ChangedInput
            }
            Some(entry) if !self.dependencies_match(entry, plan) => {
                RebuildReason::ChangedDependency
            }
            Some(entry) => {
                if let Some((stamp, indexed)) =
                    verify_existing(&self.dist.join(path), entry, self.fast_index)?
                {
                    let mut entry = entry.clone();
                    entry.output_stamp = stamp;
                    if indexed {
                        self.indexed_outputs.fetch_add(1, Ordering::Relaxed);
                    }
                    return Ok(Decision::Reused(Box::new(entry)));
                }
                RebuildReason::MissingOrModifiedOutput
            }
        };
        Ok(Decision::Build(reason))
    }

    pub(super) fn evaluate(
        &self,
        path: &str,
        plan: &Plan,
        previous: Option<&Entry>,
        decoded: &mut Option<image::DynamicImage>,
    ) -> Result<Outcome> {
        match self.decision(path, plan, previous)? {
            Decision::Reused(entry) => Ok(Outcome::Reused(*entry)),
            Decision::Build(reason) => self.build_dirty(path, plan, reason, decoded),
        }
    }

    pub(super) fn build_dirty(
        &self,
        path: &str,
        plan: &Plan,
        reason: RebuildReason,
        decoded: &mut Option<image::DynamicImage>,
    ) -> Result<Outcome> {
        let target = self.spool.join(path);
        let mut facts = RenderFacts::default();
        let output_hash = match &plan.input {
            Input::Render(render) if plan.kind == Kind::Json => {
                let rendered = self.templates.render(
                    render,
                    self.images,
                    self.public_env,
                    false,
                    directives::Access::Static,
                )?;
                serde_json::from_str::<serde_json::Value>(&rendered.html).with_context(|| {
                    format!(
                        "app/{} generated invalid JSON for {}",
                        render.source, render.route
                    )
                })?;
                facts.dependencies = rendered.dependencies;
                facts.env_dependencies = rendered.env_dependencies;
                facts.image_dependencies = rendered.image_dependencies;
                let bytes = rendered.html.as_bytes();
                write_atomic(&target, bytes, true)?;
                digest(bytes)
            }
            Input::Render(render) => {
                let rendered = self.templates.render(
                    render,
                    self.images,
                    self.public_env,
                    !self.private && plan.kind == Kind::Page,
                    directives::Access::Static,
                )?;
                let surface = match (plan.kind, self.private) {
                    (Kind::Page, false) => Surface::PublicPage,
                    (Kind::Page, true) => Surface::PrivatePage,
                    (Kind::NotFound, _) => Surface::NotFoundPage,
                    (_, false) => Surface::PublicFragment,
                    (_, true) => Surface::PrivateFragment,
                };
                let decorated = Decoration {
                    base: self.base,
                    images: self.images,
                    assets: self.assets,
                    security: self.security,
                    prefetch: self.prefetch,
                    htmx: self.htmx,
                    navigation: self.navigation,
                    auto_images: self.auto_images,
                }
                .apply(rendered.html, render, surface)?;
                let mut content = rendered.sitemap_content;
                if let Some(content) = &mut content {
                    content.noindex = sitemap::rendered_noindex(&decorated.html)?;
                    content.output_size = decorated.html.len();
                }
                facts = RenderFacts {
                    dependencies: rendered.dependencies,
                    image_dependencies: rendered.image_dependencies,
                    env_dependencies: rendered.env_dependencies,
                    asset_dependencies: decorated.assets,
                    auto_image_dependencies: decorated.auto_images,
                    auto_image_candidate: decorated.image_candidate,
                    navigation_candidate: decorated.navigation_candidate,
                    htmx_usage: decorated.htmx,
                    opted: decorated.prefetch,
                    sitemap_content: content,
                };
                write_atomic(&target, decorated.html.as_bytes(), true)?;
                digest(decorated.html.as_bytes())
            }
            Input::Asset(asset) => write_asset_atomic(&target, asset, true)?,
            Input::Image(variant) => {
                let bytes = variant.encode(decoded)?;
                write_atomic(&target, &bytes, true)?;
                digest(&bytes)
            }
        };
        Ok(self.built_outcome(plan, reason, output_hash, facts))
    }

    pub(super) fn compressed_outcome(
        &self,
        plan: &Plan,
        reason: RebuildReason,
        output_hash: String,
    ) -> Outcome {
        self.built_outcome(plan, reason, output_hash, RenderFacts::default())
    }

    fn built_outcome(
        &self,
        plan: &Plan,
        reason: RebuildReason,
        output_hash: String,
        facts: RenderFacts,
    ) -> Outcome {
        let RenderFacts {
            dependencies,
            image_dependencies,
            env_dependencies,
            asset_dependencies,
            auto_image_dependencies,
            auto_image_candidate,
            navigation_candidate,
            htmx_usage,
            opted,
            sitemap_content,
        } = facts;
        let entry = Entry {
            kind: plan.kind,
            key: plan.key.clone(),
            route_source: match &plan.input {
                Input::Render(render) => Some(render.source.clone()),
                _ => None,
            },
            legacy_link_facts: false,
            dependencies,
            env_dependencies,
            image_dependencies,
            auto_image_candidate,
            auto_image_policy: self.auto_images && auto_image_candidate,
            auto_image_dependencies,
            asset_dependencies,
            retired_at: None,
            output_hash,
            output_stamp: None,
            prefetch_opt_in: opted.opt_in,
            prefetch_opt_out: opted.opt_out,
            prefetch_enabled: opted.enabled(self.prefetch),
            htmx_usage,
            htmx_security: self.security.htmx_policy().filter(|_| {
                matches!(plan.kind, Kind::Page | Kind::NotFound) && htmx_usage.active(self.htmx)
            }),
            htmx_injected: matches!(plan.kind, Kind::Page | Kind::NotFound)
                && htmx_usage.inject(self.htmx),
            navigation_candidate,
            navigation_script: navigation_candidate
                .then(|| self.navigation.map(|s| s.path.clone()))
                .flatten(),
            sitemap_content,
        };
        Outcome::Built(entry, reason)
    }
}
