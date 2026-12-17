//! Optional native browser asset compiler. The browser graph is explicitly separate
//! from backend code, environment files and the static output tree.
use crate::{
    assets::AssetCatalog,
    env::{EnvDeps, PublicEnv},
    file_index::AssetData,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path, sync::Arc};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JavascriptConfig {
    pub enabled: bool,
    pub source_dir: String,
    /// Public, relative logical .js URLs mapped to source entry modules.
    pub entries: BTreeMap<String, String>,
    pub minify: bool,
    pub sourcemaps: bool,
    pub target: String,
    pub tree_shake: bool,
    /// Explicit extension-to-loader mappings for browser-safe assets.
    pub loaders: BTreeMap<String, AssetLoader>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AssetLoader {
    Text,
    File,
    DataUrl,
    Base64,
    Binary,
}
impl Default for JavascriptConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            source_dir: "frontend".into(),
            entries: BTreeMap::new(),
            minify: true,
            sourcemaps: false,
            target: "es2022".into(),
            tree_shake: true,
            loaders: BTreeMap::new(),
        }
    }
}
impl JavascriptConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        ensure!(
            crate::build::safe_relative(&self.source_dir)
                && self
                    .source_dir
                    .split('/')
                    .all(|part| !part.starts_with('.'))
                && !matches!(
                    self.source_dir.split('/').next(),
                    Some("app" | "src" | "public" | "dist" | "target" | "node_modules")
                ),
            "javascript.source_dir must be an isolated frontend directory"
        );
        ensure!(
            !self.entries.is_empty(),
            "javascript.entries cannot be empty"
        );
        for ext in self.loaders.keys() {
            ensure!(
                matches!(
                    ext.as_str(),
                    "txt"
                        | "csv"
                        | "svg"
                        | "png"
                        | "jpg"
                        | "jpeg"
                        | "gif"
                        | "webp"
                        | "avif"
                        | "ico"
                        | "woff"
                        | "woff2"
                        | "ttf"
                        | "otf"
                        | "wasm"
                        | "mp3"
                        | "ogg"
                        | "mp4"
                ),
                "unsupported browser asset extension: {ext}"
            );
        }
        for (url, source) in &self.entries {
            ensure!(
                crate::build::safe_relative(url)
                    && url.ends_with(".js")
                    && url
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"/_.-".contains(&b))
                    && !url.starts_with("_next-rust/")
                    && !crate::env::protected_path(url)
                    && !crate::assets::is_versioned_name(url),
                "invalid JavaScript entry URL"
            );
            ensure!(
                crate::build::safe_relative(source)
                    && !crate::env::protected_path(source)
                    && source.rsplit_once('.').is_some_and(|(_, ext)| matches!(
                        ext,
                        "js" | "mjs" | "jsx" | "ts" | "tsx" | "mts" | "cts" | "cjs"
                    )),
                "invalid JavaScript entry source"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Graph {
    key: String,
    files: BTreeMap<String, String>,
    env: EnvDeps,
    artifacts: BTreeMap<String, String>,
    catalog: AssetCatalog,
}

pub(crate) struct Artifact {
    pub path: String,
    pub hash: String,
    pub bytes: Arc<AssetData>,
    pub immutable: bool,
}

#[allow(clippy::type_complexity)]
pub(crate) fn prepare(
    root: &Path,
    config: &JavascriptConfig,
    env: &Arc<PublicEnv>,
    previous: &Graph,
    full: bool,
) -> Result<(Graph, Vec<Artifact>, bool)> {
    if !config.enabled {
        return Ok((Graph::default(), Vec::new(), false));
    }
    #[cfg(not(feature = "javascript"))]
    {
        let _ = (root, env, previous, full);
        anyhow::bail!("javascript.enabled requires the optional Cargo feature javascript");
    }
    #[cfg(feature = "javascript")]
    native::prepare(root, config, env, previous, full)
}

impl Graph {
    pub(crate) fn catalog(&self) -> &AssetCatalog {
        &self.catalog
    }
}

#[cfg(feature = "javascript")]
mod native {
    use super::*;
    use crate::{
        assets::AssetInfo,
        build::{digest, safe_relative},
    };
    use anyhow::{Context, bail};
    use oxc::{
        allocator::Allocator,
        ast::ast::{Expression, ImportMeta, StaticMemberExpression},
        ast_visit::{Visit, walk},
        parser::Parser,
        span::SourceType,
    };
    use rolldown::{
        Bundler, BundlerOptions, BundlerTransformOptions, HashCharacters, InputItem, OutputFormat,
        Platform, RawMinifyOptions, SourceMapType, TsConfig,
        plugin::{
            HookLoadArgs, HookLoadReturn, HookTransformArgs, HookTransformReturn, Plugin,
            SharedLoadPluginContext, SharedTransformPluginContext,
        },
    };
    use rolldown_common::{ModuleType, Output, TreeshakeOptions};
    use std::{borrow::Cow, collections::BTreeSet, fs, path::PathBuf, sync::Mutex};
    use walkdir::WalkDir;

    #[derive(Debug)]
    struct BrowserGraph {
        root: PathBuf,
        source: PathBuf,
        env: Arc<PublicEnv>,
        files: Arc<Mutex<BTreeMap<String, String>>>,
        used: Arc<Mutex<BTreeSet<String>>>,
        asset_extensions: BTreeSet<String>,
    }
    impl BrowserGraph {
        fn check(&self, id: &str) -> Result<PathBuf> {
            let path = Path::new(id);
            // Browser code may import its own graph and explicitly installed dependencies.
            let canonical = path.canonicalize().context("resolve browser module")?;
            ensure!(
                canonical == path
                    && (canonical.starts_with(&self.source)
                        || canonical.starts_with(self.root.join("node_modules"))),
                "browser imports must stay in the frontend or project node_modules"
            );
            let relative = canonical
                .strip_prefix(&self.root)?
                .to_str()
                .context("UTF-8 browser module path")?;
            ensure!(
                safe_relative(relative) && !crate::env::protected_path(relative),
                "environment files cannot be imported into browser code"
            );
            ensure!(
                matches!(
                    canonical.extension().and_then(|x| x.to_str()),
                    Some("js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "mts" | "cts" | "json")
                ) || canonical
                    .extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|ext| self.asset_extensions.contains(ext)),
                "unsupported browser module type"
            );
            Ok(canonical)
        }
    }
    impl Plugin for BrowserGraph {
        fn register_hook_usage(&self) -> rolldown::plugin::HookUsage {
            rolldown::plugin::HookUsage::Load | rolldown::plugin::HookUsage::Transform
        }
        fn name(&self) -> Cow<'static, str> {
            "next-rust-browser-graph".into()
        }
        async fn load(
            &self,
            _ctx: SharedLoadPluginContext,
            args: &HookLoadArgs<'_>,
        ) -> HookLoadReturn {
            // Rolldown may synthesize its own virtual modules, but they have no disk contents.
            if args.id.starts_with('\0') {
                return Ok(None);
            }
            let path = self.check(args.id)?;
            let relative = path
                .strip_prefix(&self.root)?
                .to_str()
                .context("UTF-8 browser module path")?
                .to_owned();
            let bytes = fs::read(&path)?;
            self.files
                .lock()
                .expect("graph files")
                .insert(relative, digest(&bytes));
            Ok(None)
        }
        async fn transform(
            &self,
            _ctx: SharedTransformPluginContext,
            args: &HookTransformArgs<'_>,
        ) -> HookTransformReturn {
            if !args.code.contains("import") || !args.code.contains("meta") {
                return Ok(None);
            }
            let Ok(source_type) = SourceType::from_path(args.id) else {
                return Ok(None);
            };
            if !source_type.is_javascript() && !source_type.is_typescript() {
                return Ok(None);
            }
            let allocator = Allocator::default();
            let parsed = Parser::new(&allocator, args.code.as_str(), source_type).parse();
            ensure!(
                parsed.diagnostics.is_empty(),
                "invalid syntax in browser module using import.meta"
            );
            let mut visitor = EnvVisitor {
                env: &self.env,
                error: None,
                used: BTreeSet::new(),
            };
            visitor.visit_program(&parsed.program);
            if let Some(error) = visitor.error {
                bail!("{error}");
            }
            self.used.lock().expect("graph env").extend(visitor.used);
            Ok(None)
        }
    }
    struct EnvVisitor<'a> {
        env: &'a PublicEnv,
        error: Option<&'static str>,
        used: BTreeSet<String>,
    }
    impl<'a> Visit<'a> for EnvVisitor<'_> {
        fn visit_static_member_expression(&mut self, expr: &StaticMemberExpression<'a>) {
            if let Expression::StaticMemberExpression(inner) = &expr.object
                && matches!(inner.object, Expression::ImportMeta(_))
                && inner.property.name == "env"
            {
                let key = expr.property.name.as_str();
                if expr.optional
                    || inner.optional
                    || !self.env.declared(key)
                    || self.env.get(key).is_none()
                {
                    self.error = Some(
                        "browser environment access requires an explicitly declared, populated PUBLIC_ key",
                    );
                } else {
                    self.used.insert(key.to_owned());
                }
                return;
            }
            if matches!(expr.object, Expression::ImportMeta(_)) && expr.property.name != "env" {
                // Ordinary native import.meta.url and other standard properties aren't environment access.
                return;
            }
            walk::walk_static_member_expression(self, expr);
        }
        fn visit_import_meta(&mut self, _: &ImportMeta) {
            self.error = Some(
                "use direct import.meta.env.PUBLIC_NAME access; environment enumeration and computed access are unsupported",
            );
        }
    }

    fn structure(root: &Path, source: &Path, config: &JavascriptConfig) -> Result<String> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(include_bytes!("javascript.rs"));
        hasher.update(include_bytes!("../Cargo.lock"));
        hasher.update(crate::build::application_lock(root)?.as_bytes());
        hasher.update(&serde_json::to_vec(config)?);
        let mut roots = vec![source.to_owned()];
        if root.join("node_modules").exists() {
            roots.push(root.join("node_modules"));
        }
        for directory in roots {
            for entry in WalkDir::new(&directory)
                .sort_by_file_name()
                .follow_links(false)
            {
                let entry = entry?;
                let relative = entry.path().strip_prefix(root)?;
                if crate::env::protected_path(&relative.to_string_lossy()) {
                    continue;
                }
                hasher.update(relative.to_string_lossy().as_bytes());
                hasher.update(b"\0");
                if entry.file_type().is_symlink() {
                    hasher.update(fs::read_link(entry.path())?.to_string_lossy().as_bytes());
                    hasher.update(b"\0");
                }
                if entry.file_type().is_file()
                    && matches!(
                        entry.file_name().to_str(),
                        Some(
                            "package.json"
                                | "tsconfig.json"
                                | "jsconfig.json"
                                | "package-lock.json"
                                | "pnpm-lock.yaml"
                                | "yarn.lock"
                                | "bun.lock"
                                | "bun.lockb"
                        )
                    )
                {
                    hasher.update(&fs::read(entry.path())?);
                }
            }
        }
        for ancestor in source
            .ancestors()
            .skip(1)
            .take_while(|p| *p != root && p.starts_with(root))
        {
            let path = ancestor.join("package.json");
            if path.is_file() {
                hasher.update(&fs::read(path)?);
            }
        }
        for name in [
            "package.json",
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "bun.lock",
            "bun.lockb",
        ] {
            if root.join(name).is_file() {
                hasher.update(&fs::read(root.join(name))?);
            }
        }
        Ok(hasher.finalize().to_hex().to_string())
    }
    fn same_files(root: &Path, files: &BTreeMap<String, String>) -> bool {
        files.iter().all(|(name, expected)| {
            safe_relative(name)
                && !crate::env::protected_path(name)
                && root.join(name).canonicalize().ok().as_ref() == Some(&root.join(name))
                && fs::read(root.join(name)).is_ok_and(|bytes| digest(&bytes) == *expected)
        })
    }
    fn checked_artifact(config: &JavascriptConfig, path: &str) -> bool {
        safe_relative(path)
            && !crate::env::protected_path(path)
            && (path.starts_with("_next-rust/js/") || config.entries.contains_key(path))
    }
    pub(super) fn prepare(
        root: &Path,
        config: &JavascriptConfig,
        env: &Arc<PublicEnv>,
        previous: &Graph,
        full: bool,
    ) -> Result<(Graph, Vec<Artifact>, bool)> {
        let source = root.join(&config.source_dir);
        ensure!(
            source.is_dir() && source.canonicalize()? == source,
            "javascript.source_dir must be a real directory, not a symlink"
        );
        let key = structure(root, &source, config)?;
        if !full
            && previous.key == key
            && env.matches(&previous.env)
            && same_files(root, &previous.files)
        {
            let mut artifacts = Vec::new();
            let mut valid = true;
            for (path, hash) in &previous.artifacts {
                if !checked_artifact(config, path) {
                    valid = false;
                    break;
                }
                let file = root.join("dist").join(path);
                if let Ok((bytes, fingerprint, _)) =
                    crate::file_index::discover(&file, path, None, None, false)
                    && fingerprint.hash == *hash
                {
                    artifacts.push(Artifact {
                        path: path.clone(),
                        hash: hash.clone(),
                        bytes,
                        immutable: immutable(path),
                    });
                } else {
                    valid = false;
                    break;
                }
            }
            if valid && !artifacts.is_empty() {
                return Ok((previous.clone(), artifacts, false));
            }
        }
        // Use a stable name based on the logical URL rather than an ordinal: adding an entry
        // must not rename unrelated existing entries.
        let names: BTreeMap<String, String> = config
            .entries
            .keys()
            .map(|url| {
                (
                    format!("entry-{}", &digest(url.as_bytes())[..16]),
                    url.clone(),
                )
            })
            .collect();
        let inputs = names
            .iter()
            .map(|(name, url)| -> Result<InputItem> {
                let entry = source.join(&config.entries[url]);
                ensure!(
                    entry.is_file()
                        && entry.canonicalize()? == entry
                        && !crate::env::protected_path(&config.entries[url]),
                    "browser entry file must be a regular frontend file"
                );
                Ok(InputItem {
                    name: Some(name.clone()),
                    import: entry.to_str().context("UTF-8 entry path")?.to_owned(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let define = env
            .public_values()
            .iter()
            .map(|(name, value)| {
                (
                    format!("import.meta.env.{name}"),
                    serde_json::to_string(value).expect("public value serialization"),
                )
            })
            .collect();
        let transform = BundlerTransformOptions {
            target: Some(rolldown::Either::Left(config.target.clone())),
            ..Default::default()
        };
        let options = BundlerOptions {
            cwd: Some(source.clone()),
            input: Some(inputs),
            platform: Some(Platform::Browser),
            format: Some(OutputFormat::Esm),
            entry_filenames: Some("[name]-[hash:16].js".to_owned().into()),
            chunk_filenames: Some("chunk-[name]-[hash:16].js".to_owned().into()),
            hash_characters: Some(HashCharacters::Hex),
            asset_filenames: Some("asset-[name]-[hash:16][extname]".to_owned().into()),
            treeshake: TreeshakeOptions::Boolean(config.tree_shake),
            module_types: Some(
                config
                    .loaders
                    .iter()
                    .map(|(ext, loader)| {
                        (
                            ext.clone(),
                            match loader {
                                AssetLoader::Text => ModuleType::Text,
                                AssetLoader::File => ModuleType::Asset,
                                AssetLoader::DataUrl => ModuleType::Dataurl,
                                AssetLoader::Base64 => ModuleType::Base64,
                                AssetLoader::Binary => ModuleType::Binary,
                            },
                        )
                    })
                    .collect(),
            ),
            sourcemap: config.sourcemaps.then_some(SourceMapType::File),
            sourcemap_exclude_sources: Some(true),
            minify: Some(RawMinifyOptions::Bool(config.minify)),
            define: Some(define),
            transform: Some(transform),
            tsconfig: Some(TsConfig::Auto(false)),
            ..Default::default()
        };
        let files = Arc::new(Mutex::new(BTreeMap::new()));
        let used = Arc::new(Mutex::new(BTreeSet::new()));
        let plugin = BrowserGraph {
            root: root.into(),
            source: source.clone(),
            env: env.clone(),
            files: files.clone(),
            used: used.clone(),
            asset_extensions: config.loaders.keys().cloned().collect(),
        };
        let bundle = std::thread::spawn(move || -> Result<_> {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?;
            runtime.block_on(async move {
                let mut bundler = Bundler::with_plugins(options, vec![Plugin::new_shared(plugin)])
                    .map_err(|e| anyhow::anyhow!("browser compiler setup failed: {e}"))?;
                bundler
                    .generate()
                    .await
                    .map_err(|e| anyhow::anyhow!("browser compilation failed: {e}"))
            })
        })
        .join()
        .map_err(|_| anyhow::anyhow!("browser compiler worker panicked"))??;
        let files = files.lock().expect("graph files").clone();
        ensure!(
            structure(root, &source, config)? == key && same_files(root, &files),
            "browser inputs changed during compilation"
        );
        let mut graph = Graph {
            key,
            files,
            env: env.dependencies(&used),
            ..Graph::default()
        };
        let mut artifacts = Vec::new();
        let mut aliases = Vec::new();
        for item in bundle.assets {
            let path = format!("_next-rust/js/{}", item.filename());
            ensure!(
                checked_artifact(config, &path),
                "invalid compiler output path"
            );
            let data = item.content_as_bytes().to_vec();
            let hash = digest(&data);
            if let Output::Chunk(chunk) = &item
                && chunk.is_entry
                && let Some(url) = names.get(chunk.name.as_str())
            {
                graph.catalog.insert(
                    url.clone(),
                    AssetInfo {
                        hash: digest(format!("{path}:{hash}").as_bytes()),
                        path: path.clone(),
                    },
                );
                let mut alias = format!("export * from '/{path}';\n");
                if chunk.exports.iter().any(|e| e == "default") {
                    alias.push_str(&format!("export {{ default }} from '/{path}';\n"));
                }
                aliases.push((url.clone(), alias.into_bytes()));
            }
            graph.artifacts.insert(path.clone(), hash.clone());
            artifacts.push(Artifact {
                immutable: immutable(&path),
                path,
                hash,
                bytes: AssetData::memory(data),
            });
        }
        ensure!(
            graph.catalog.len() == config.entries.len(),
            "compiler did not produce every browser entry"
        );
        for (path, data) in aliases {
            let hash = digest(&data);
            graph.artifacts.insert(path.clone(), hash.clone());
            artifacts.push(Artifact {
                path,
                hash,
                bytes: AssetData::memory(data),
                immutable: false,
            });
        }
        Ok((graph, artifacts, true))
    }
    fn immutable(path: &str) -> bool {
        path.starts_with("_next-rust/js/") && !path.ends_with(".map")
    }
}
