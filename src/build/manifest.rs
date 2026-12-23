//! Build manifest, route plans and render dependency model.
use super::{MANIFEST_VERSION, collection_cache, directives, filesystem::safe_relative};
use crate::{
    assets::{AssetCatalog, AssetDeps},
    env::{EnvDeps, PublicEnv},
    file_index::{self, AssetData, InputIndex, Stamp},
    htmx,
    images::{self, ImageCatalog, ImageVariant},
    javascript,
    metadata::Metadata,
    redirects, sitemap,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufReader, ErrorKind},
    path::Path,
    sync::Arc,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Page,
    Fragment,
    Json,
    Asset,
    Image,
    Versioned,
    Generated,
    NotFound,
    Compressed,
}

// Discard legacy inline check facts without allocating the old document graph.
fn legacy_link_facts<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<bool, D::Error> {
    serde::de::IgnoredAny::deserialize(decoder)?;
    Ok(true)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Entry {
    pub(super) kind: Kind,
    pub(super) key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) route_source: Option<String>,
    #[serde(
        default,
        rename = "link_facts",
        deserialize_with = "legacy_link_facts",
        skip_serializing
    )]
    pub(super) legacy_link_facts: bool,
    pub(super) dependencies: Dependencies,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) env_dependencies: EnvDeps,
    pub(super) output_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) output_stamp: Option<Stamp>,
    #[serde(default)]
    pub(super) image_dependencies: Dependencies,
    #[serde(default)]
    pub(super) auto_image_candidate: bool,
    #[serde(default)]
    pub(super) auto_image_policy: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) auto_image_dependencies: images::AutoDependencies,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) asset_dependencies: AssetDeps,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) retired_at: Option<u64>,
    #[serde(default)]
    pub(super) prefetch_opt_in: bool,
    #[serde(default)]
    pub(super) prefetch_opt_out: bool,
    #[serde(default)]
    pub(super) prefetch_enabled: bool,
    #[serde(default)]
    pub(super) htmx_usage: htmx::Usage,
    #[serde(default)]
    pub(super) htmx_injected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) htmx_security: Option<bool>,
    #[serde(default)]
    pub(super) navigation_candidate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) navigation_script: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sitemap_content: Option<sitemap::ContentRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Manifest {
    pub(super) version: u32,
    pub(super) entries: BTreeMap<String, Entry>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) private_entries: BTreeMap<String, Entry>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) guard_scopes: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) approved_script_hashes: BTreeSet<String>,
    #[serde(default)]
    pub(super) image_catalog: ImageCatalog,
    #[serde(default)]
    pub(super) asset_catalog: AssetCatalog,
    #[serde(default)]
    pub(super) redirects: redirects::Redirects,
    #[serde(default)]
    pub(super) asset_inputs: InputIndex,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) inventories: BTreeMap<String, file_index::Inventory>,
    #[serde(default)]
    pub(super) public_env: PublicEnv,
    #[serde(default)]
    pub(super) javascript: javascript::Graph,
    #[serde(default)]
    pub(super) css: crate::css::Graph,
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "collection_cache::deserialize_checkpoints"
    )]
    pub(super) collections: collection_cache::Checkpoints,
}

impl Manifest {
    pub(super) fn empty() -> Self {
        Self {
            version: MANIFEST_VERSION,
            entries: BTreeMap::new(),
            private_entries: BTreeMap::new(),
            guard_scopes: BTreeSet::new(),
            approved_script_hashes: BTreeSet::new(),
            image_catalog: ImageCatalog::new(),
            asset_catalog: AssetCatalog::new(),
            redirects: redirects::Redirects::new(),
            asset_inputs: InputIndex::new(),
            inventories: BTreeMap::new(),
            public_env: PublicEnv::default(),
            javascript: javascript::Graph::default(),
            css: crate::css::Graph::default(),
            collections: BTreeMap::new(),
        }
    }

    pub(super) fn load(path: &Path) -> Result<Self> {
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok(Self::empty());
            }
            Err(e) => return Err(e).context("read build manifest"),
        };
        let manifest: Self = serde_json::from_reader(BufReader::with_capacity(64 * 1024, file))
            .context(
                "invalid build manifest (back up and remove .next-rust/manifest.json to recover)",
            )?;
        ensure!(
            manifest.version == MANIFEST_VERSION,
            "unsupported build manifest version"
        );
        for path in manifest.entries.keys() {
            ensure!(
                safe_relative(path),
                "invalid output in build manifest: {path}"
            );
        }
        for (path, entry) in &manifest.private_entries {
            ensure!(
                safe_relative(path)
                    && matches!(entry.kind, Kind::Page | Kind::Fragment)
                    && entry.route_source.is_some(),
                "invalid private output in build manifest"
            );
        }
        Ok(manifest)
    }
}

pub(super) struct Source {
    pub(super) text: String,
    pub(super) hash: String,
    pub(super) declaration: Option<directives::Declaration>,
    pub(super) guards: Vec<String>,
}
pub(super) type Sources = BTreeMap<String, Source>;
// A deferred shell depends on the presence of its endpoint, not the HTML
// body or data which will be delivered separately.
pub(super) fn dependency_hash<'a>(sources: &'a Sources, name: &str) -> Option<&'a str> {
    if let Some(name) = name.strip_prefix("@deferred:") {
        return sources.contains_key(name).then_some("endpoint-present");
    }
    sources.get(name).map(|source| source.hash.as_str())
}

pub(super) type Dependencies = BTreeMap<String, Option<String>>;

#[derive(Clone, Debug)]
pub(super) enum StaticRow {
    Memory(Arc<Value>),
    Stored(collection_cache::StoredRow),
}
#[derive(Serialize)]
pub(super) enum RowKey<'a> {
    Memory(&'a Value),
    Stored { payload: &'a str, params: &'a Value },
}
impl StaticRow {
    /// Route expansion only requires the indexed parameters, not the payload.
    pub(super) fn route_data(&self) -> &Value {
        match self {
            Self::Memory(data) => data,
            Self::Stored(row) => row.params(),
        }
    }
    /// The verified blob digest plus parameters identifies collection content.
    pub(super) fn key(&self) -> RowKey<'_> {
        match self {
            Self::Memory(data) => RowKey::Memory(data),
            Self::Stored(row) => RowKey::Stored {
                payload: row.payload_hash(),
                params: row.params(),
            },
        }
    }

    pub(super) fn estimated_bytes(&self) -> u64 {
        fn value_bytes(value: &Value) -> u64 {
            match value {
                Value::String(value) => value.len() as u64 + 32,
                Value::Array(values) => {
                    values.iter().map(value_bytes).fold(32, u64::saturating_add)
                }
                Value::Object(values) => values
                    .iter()
                    .map(|(key, value)| (key.len() as u64).saturating_add(value_bytes(value)))
                    .fold(64, u64::saturating_add),
                _ => 32,
            }
        }
        match self {
            Self::Memory(data) => value_bytes(data),
            Self::Stored(row) => row.estimated_bytes(),
        }
    }

    pub(super) fn data(&self) -> Result<Arc<Value>> {
        match self {
            Self::Memory(data) => Ok(Arc::clone(data)),
            Self::Stored(row) => row.data(),
        }
    }
}

#[derive(Debug)]
pub(super) struct RenderPlan {
    pub(super) source: String,
    pub(super) layouts: Vec<String>,
    pub(super) route: String,
    pub(super) params: Value,
    pub(super) data: StaticRow,
    pub(super) metadata: Option<Box<Metadata>>,
}

pub(super) struct Plan {
    pub(super) kind: Kind,
    pub(super) key: String,
    pub(super) input: Input,
}
pub(super) enum Input {
    Render(RenderPlan),
    Asset(Arc<AssetData>),
    Image(ImageVariant),
}

pub(super) type Plans = BTreeMap<String, Plan>;
pub(super) type RouteMetadata = BTreeMap<String, Metadata>;
