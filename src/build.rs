//! Filesystem routing and content-addressed incremental builds.
//!
//! Only dirty outputs are rendered. A manifest records each output's inputs,
//! templates read during rendering, and generated content hash.
mod checks;
mod collection_cache;
mod directives;
mod fonts;
mod pipeline;
pub(crate) mod publication;
mod render_tests;
mod social;

const MANIFEST_VERSION: u32 = 1;
const MANIFEST_NAME: &str = "manifest.json";

mod builder;
mod decoration;
mod discovery;
mod evaluation;
mod filesystem;
mod manifest;
mod renderer;
mod reports;
mod resources;
mod runtime;

pub use builder::Builder;
pub(crate) use filesystem::{application_lock, digest, relative_name, safe_relative};
pub use renderer::Renderer;
pub use reports::*;
pub use resources::{BuildResources, ResourceUsage};
pub(crate) use runtime::{PublishedSite, RuntimeResponse};
