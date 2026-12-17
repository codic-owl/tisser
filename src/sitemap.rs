//! Public sitemap policy, content facts and XML generation.
mod content;
mod output;
mod policy;
pub(crate) const SITEMAP_FILE: &str = "sitemap.toml";
const MAX_IMAGES: usize = 1000;
pub(crate) use content::{ContentRecord, Observer, capture, now, rendered_noindex};
pub(crate) use output::generate;
pub(crate) use policy::{
    LocalPagePolicy, PageIdentities, Policy, output_key, policy_key, route_key,
    valid_hreflang_label,
};
