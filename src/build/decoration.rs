//! One policy-driven HTML delivery pipeline for static and request-time renders.
use super::manifest::RenderPlan;
use crate::{
    assets::{self, AssetCatalog, AssetDeps},
    config::{Config, PrefetchConfig},
    htmx,
    images::{self, ImageCatalog},
    navigation, prefetch,
    security::{self, SecurityConfig},
};
use anyhow::Result;
use url::Url;

#[derive(Clone, Copy)]
pub(super) enum Surface {
    PublicPage,
    PrivatePage,
    NotFoundPage,
    PublicFragment,
    PrivateFragment,
    StatusPage,
    StatusFragment,
}
impl Surface {
    fn document(self) -> bool {
        matches!(
            self,
            Self::PublicPage | Self::PrivatePage | Self::NotFoundPage | Self::StatusPage
        )
    }
    fn private(self) -> bool {
        matches!(
            self,
            Self::PrivatePage | Self::PrivateFragment | Self::StatusPage | Self::StatusFragment
        )
    }
    fn status(self) -> bool {
        matches!(self, Self::StatusPage | Self::StatusFragment)
    }
}

pub(super) struct Decoration<'a> {
    pub base: &'a Url,
    pub images: &'a ImageCatalog,
    pub assets: &'a AssetCatalog,
    pub security: &'a SecurityConfig,
    pub prefetch: &'a PrefetchConfig,
    pub htmx: &'a htmx::HtmxConfig,
    pub navigation: Option<&'a navigation::Script>,
    pub auto_images: bool,
}
#[derive(Default)]
pub(super) struct Decorated {
    pub html: String,
    pub assets: AssetDeps,
    pub auto_images: images::AutoDependencies,
    pub image_candidate: bool,
    pub navigation_candidate: bool,
    pub prefetch: prefetch::Eligibility,
    pub htmx: htmx::Usage,
}

impl<'a> Decoration<'a> {
    pub(super) fn new(
        config: &'a Config,
        base: &'a Url,
        images: &'a ImageCatalog,
        assets: &'a AssetCatalog,
        navigation: Option<&'a navigation::Script>,
    ) -> Self {
        Self {
            base,
            images,
            assets,
            security: &config.security,
            prefetch: &config.prefetch,
            htmx: &config.htmx,
            navigation,
            auto_images: config.images.auto,
        }
    }

    pub(super) fn apply(
        &self,
        mut html: String,
        plan: &RenderPlan,
        surface: Surface,
    ) -> Result<Decorated> {
        let mut output = Decorated::default();
        if surface.document() {
            let disabled = PrefetchConfig::default();
            let prefetch = if matches!(surface, Surface::PublicPage) {
                self.prefetch
            } else {
                &disabled
            };
            let (decorated, eligible) =
                prefetch::decorate(html, plan.metadata.as_deref(), prefetch)?;
            html = decorated;
            if matches!(surface, Surface::PublicPage | Surface::PrivatePage) {
                output.prefetch = eligible;
            }
            let (decorated, usage) = htmx::decorate(html, self.htmx)?;
            output.htmx = usage;
            html = if let Some(history) = self
                .security
                .htmx_policy()
                .filter(|_| usage.active(self.htmx))
            {
                security::harden_htmx(decorated, history && !surface.status())?
            } else {
                decorated
            };
        }
        output.image_candidate = html
            .as_bytes()
            .windows(4)
            .any(|w| w.eq_ignore_ascii_case(b"<img"));
        if self.auto_images && output.image_candidate && !surface.status() {
            (html, output.auto_images) = images::decorate_html(
                html,
                self.base,
                &plan.route,
                surface.document(),
                self.images,
            )?;
        }
        if surface.document() {
            html = images::hoist_placeholder_styles(html)?;
        }
        (html, output.assets) = assets::rewrite_html(
            html,
            self.base,
            &plan.route,
            surface.document(),
            self.assets,
        )?;
        if surface.private() {
            html = htmx::disable_history(html)?;
        } else if surface.document() {
            (html, output.navigation_candidate) =
                navigation::decorate(html, self.navigation, &plan.route)?;
        }
        security::validate_html(&html, &self.security.approved_script_hashes)?;
        output.html = html;
        Ok(output)
    }
}
