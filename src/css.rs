//! Optional CSS compilation with per-entry import and public asset dependency caches.
use crate::{
    assets::{AssetCatalog, AssetDeps, AssetInfo},
    build::safe_relative,
    file_index::AssetData,
    images::ImageCatalog,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CssConfig {
    pub enabled: bool,
    /// A site-relative directory containing browser CSS; public is also supported.
    pub source_dir: String,
    /// Logical public stylesheets mapped to source files under source_dir.
    pub entries: BTreeMap<String, String>,
    /// Compiled entries whose references use the logical URL.
    pub stable_urls: BTreeSet<String>,
    pub minify: bool,
    /// Minimum browser versions, e.g. safari = "13.1", chrome = "90".
    pub targets: BTreeMap<String, String>,
}
impl Default for CssConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            source_dir: "styles".into(),
            entries: BTreeMap::new(),
            stable_urls: BTreeSet::new(),
            minify: true,
            targets: BTreeMap::new(),
        }
    }
}
fn css_path(path: &str) -> bool {
    safe_relative(path)
        && path.ends_with(".css")
        && path.split('/').all(|p| !p.starts_with('.'))
        && !crate::env::protected_path(path)
}
fn version(value: &str) -> Option<u32> {
    let parts = value
        .split('.')
        .map(|p| p.parse::<u8>().ok())
        .collect::<Option<Vec<_>>>()?;
    if !(1..=3).contains(&parts.len()) || parts[0] == 0 {
        return None;
    }
    Some(
        u32::from(parts[0]) << 16
            | u32::from(*parts.get(1).unwrap_or(&0)) << 8
            | u32::from(*parts.get(2).unwrap_or(&0)),
    )
}
impl CssConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        ensure!(
            safe_relative(&self.source_dir)
                && self.source_dir.split('/').all(|p| !p.starts_with('.'))
                && !matches!(
                    self.source_dir.split('/').next(),
                    Some("app" | "src" | "dist" | "target" | "node_modules")
                ),
            "css.source_dir must be a browser styles directory"
        );
        ensure!(!self.entries.is_empty(), "css.entries cannot be empty");
        for (logical, source) in &self.entries {
            ensure!(
                css_path(logical)
                    && logical
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"/_.-".contains(&b))
                    && !logical.starts_with("_next-rust/")
                    && !crate::assets::is_versioned_name(logical),
                "invalid CSS entry URL: {logical}"
            );
            ensure!(css_path(source), "invalid CSS entry source: {source}");
        }
        for logical in &self.stable_urls {
            ensure!(
                self.entries.contains_key(logical),
                "css.stable_urls must name a compiled CSS entry: {logical}"
            );
        }
        for (name, value) in &self.targets {
            ensure!(
                matches!(
                    name.as_str(),
                    "android"
                        | "chrome"
                        | "edge"
                        | "firefox"
                        | "ie"
                        | "ios_saf"
                        | "opera"
                        | "safari"
                        | "samsung"
                ) && version(value).is_some(),
                "invalid CSS browser target: {name}={value}"
            );
        }
        Ok(())
    }
    /// Public entries may replace their exact original asset, never another asset.
    pub(crate) fn replaces_public(&self, logical: &str) -> bool {
        self.enabled
            && self.source_dir == "public"
            && self
                .entries
                .get(logical)
                .is_some_and(|source| source == logical)
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Graph {
    entries: BTreeMap<String, Entry>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    key: String,
    files: BTreeMap<String, String>,
    #[serde(default)]
    assets: AssetDeps,
    /// Source path to generated preview path (or no preview). Independent
    /// of the optional public-asset fingerprint catalog.
    #[serde(default)]
    image_previews: AssetDeps,
    hash: String,
}
fn output_path(logical: &str, hash: &str) -> String {
    format!(
        "{}.__nr_{hash}.css",
        logical.strip_suffix(".css").expect("validated CSS entry")
    )
}
impl Graph {
    pub(crate) fn catalog(&self) -> AssetCatalog {
        self.entries
            .iter()
            .map(|(logical, entry)| {
                (
                    logical.clone(),
                    AssetInfo {
                        hash: entry.hash.clone(),
                        path: output_path(logical, &entry.hash),
                    },
                )
            })
            .collect()
    }
}
pub(crate) struct Artifact {
    pub path: String,
    pub hash: String,
    pub bytes: Arc<AssetData>,
    pub immutable: bool,
}
pub(crate) fn prepare(
    root: &Path,
    config: &CssConfig,
    previous: &Graph,
    catalog: &AssetCatalog,
    images: &ImageCatalog,
    full: bool,
) -> Result<(Graph, Vec<Artifact>, usize)> {
    if !config.enabled {
        return Ok((Graph::default(), Vec::new(), 0));
    }
    #[cfg(not(feature = "css"))]
    {
        let _ = (root, previous, catalog, images, full);
        anyhow::bail!("css.enabled requires the optional Cargo feature css");
    }
    #[cfg(feature = "css")]
    native::prepare(root, config, previous, catalog, images, full)
}

#[cfg(feature = "css")]
mod native {
    use super::*;
    use crate::build::digest;
    use anyhow::Context;
    use lightningcss::{
        bundler::{Bundler, ResolveResult, SourceProvider},
        dependencies::{Dependency, DependencyOptions, Location},
        properties::custom::{Token, TokenOrValue},
        stylesheet::{MinifyOptions, ParserOptions, PrinterOptions, StyleSheet},
        targets::{Browsers, Targets},
        visitor::{Visit, VisitTypes, Visitor},
    };
    use std::{
        collections::BTreeSet,
        fs, io,
        path::{Component, PathBuf},
        sync::{Mutex, OnceLock},
    };
    use url::Url;
    use walkdir::WalkDir;

    struct Source {
        raw: String,
        hash: String,
        processed: OnceLock<std::result::Result<ProcessedSource, String>>,
    }
    struct ProcessedSource {
        code: String,
        assets: AssetDeps,
        image_previews: AssetDeps,
    }
    type Sources = BTreeMap<String, Source>;
    fn io_error(message: impl Into<String>) -> io::Error {
        io::Error::other(message.into())
    }

    // Stylesheets are addressed in a virtual public root. Rebase resource URLs
    // before combining/minifying rules so equal relative strings in two source
    // directories cannot accidentally be deduplicated as equal resources.
    fn public_resource(file: &str, raw: &str) -> Result<String> {
        if raw.is_empty() || raw.starts_with(['/', '#']) || Url::parse(raw).is_ok() {
            return Ok(raw.to_owned());
        }
        let mut base = Url::parse("https://next-rust.invalid/").expect("internal URL");
        base.path_segments_mut()
            .expect("hierarchical URL")
            .clear()
            .extend(file.split('/'));
        let result = base.join(raw)?;
        ensure!(
            result.origin() == base.origin(),
            "ambiguous CSS resource URL in {file}"
        );
        let mut out = result.path().to_owned();
        if let Some(query) = result.query() {
            out.push('?');
            out.push_str(query);
        }
        if let Some(fragment) = result.fragment() {
            out.push('#');
            out.push_str(fragment);
        }
        Ok(out)
    }
    // CSS string serialization, not HTML/JSON escaping (CSS has different escapes).
    fn quote(value: &str) -> String {
        let mut out = String::from("\"");
        for c in value.chars() {
            match c {
                '"' | '\\' => {
                    out.push('\\');
                    out.push(c);
                }
                c if c.is_control() => out.push_str(&format!("\\{:x} ", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }
    fn preview_path<'a>(images: &'a ImageCatalog, path: &str) -> Option<&'a String> {
        images.get(path)?.placeholder.as_ref().map(|v| &v.path)
    }

    // Expand an explicit image-valued function within the parsed declaration
    // tokens. Strings/comments are not code; unrelated backgrounds and their
    // layer lists stay authored. The second compile pass parses the resulting
    // ordinary CSS before targets/minification.
    struct PreviewVisitor<'a> {
        file: &'a str,
        images: &'a ImageCatalog,
        used: AssetDeps,
    }
    impl<'i> Visitor<'i> for PreviewVisitor<'_> {
        type Error = anyhow::Error;
        fn visit_types(&self) -> VisitTypes {
            VisitTypes::TOKENS
        }
        fn visit_token(&mut self, token: &mut TokenOrValue<'i>) -> Result<()> {
            let TokenOrValue::Function(function) = token else {
                return token.visit_children(self);
            };
            if function.name.0.as_ref() != "tiss-placeholder" {
                return token.visit_children(self);
            }
            let mut args = function.arguments.0.iter().filter(|t| !t.is_whitespace());
            let Some(TokenOrValue::Token(Token::String(raw))) = args.next() else {
                anyhow::bail!("tiss-placeholder() requires one quoted local image path");
            };
            ensure!(
                args.next().is_none()
                    && !raw.is_empty()
                    && !raw.starts_with("//")
                    && !raw.contains(['?', '#', '\\'])
                    && !raw.chars().any(char::is_control)
                    && Url::parse(raw).is_err(),
                "tiss-placeholder() requires one quoted local image path"
            );
            let resource = public_resource(self.file, raw)?;
            let path = crate::assets::original_public_path(&resource)
                .context("tiss-placeholder() requires a local public image path")?;
            let preview = preview_path(self.images, &path);
            self.used.insert(path.into_owned(), preview.cloned());
            *token = match preview {
                Some(path) => TokenOrValue::Url(lightningcss::values::url::Url {
                    url: format!("/{path}").into(),
                    loc: Location { line: 1, column: 1 },
                }),
                None => TokenOrValue::Token(Token::Ident("none".into())),
            };
            Ok(())
        }
    }

    fn rebase(
        file: &str,
        raw: &str,
        catalog: &AssetCatalog,
        images: &ImageCatalog,
    ) -> Result<ProcessedSource> {
        let mut sheet = StyleSheet::parse(
            raw,
            ParserOptions {
                filename: file.to_owned(),
                ..Default::default()
            },
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut previews = PreviewVisitor {
            file,
            images,
            used: AssetDeps::new(),
        };
        previews.visit_stylesheet(&mut sheet)?;
        // Lightning CSS detects ambiguous relative URLs in custom properties.
        // Preserve import conditions; the subsequent native bundler resolves imports.
        let printed = sheet
            .to_css(PrinterOptions {
                analyze_dependencies: Some(DependencyOptions {
                    remove_imports: false,
                }),
                ..Default::default()
            })
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut tokens: BTreeMap<String, (String, usize)> = BTreeMap::new();
        let base = Url::parse("https://next-rust.invalid/").expect("internal URL");
        let mut assets = AssetDeps::new();
        for dep in printed.dependencies.unwrap_or_default() {
            let (token, replacement) = match dep {
                Dependency::Url(dep) => {
                    let resource = public_resource(file, &dep.url)?;
                    let version = crate::assets::resolve_resource(
                        &resource,
                        &base,
                        &base,
                        false,
                        catalog,
                        &mut assets,
                    );
                    (
                        dep.placeholder,
                        quote(version.as_deref().unwrap_or(&resource)),
                    )
                }
                Dependency::Import(dep) => (dep.placeholder, quote(&dep.url)),
            };
            let found = tokens.entry(token).or_insert((replacement.clone(), 0));
            ensure!(
                found.0 == replacement,
                "CSS dependency placeholder collision in {file}"
            );
            found.1 += 1;
        }
        // Only replace the generated dependency tokens, exactly as many as the
        // parser recorded; reject accidental authored-text collisions.
        // The printer may use a quoted string rather than url() inside image-set.
        // Look at adjacent quote spans in one pass and require exact counts.
        let mut counts = BTreeMap::new();
        let mut output = String::with_capacity(printed.code.len());
        let mut cursor = 0;
        let mut previous = None;
        for (end, _) in printed.code.match_indices('"') {
            if let Some(start) = previous
                && let Some((replacement, _)) = tokens.get(&printed.code[start + 1..end])
            {
                ensure!(
                    start >= cursor,
                    "overlapping CSS dependency placeholders in {file}"
                );
                let token = &printed.code[start + 1..end];
                *counts.entry(token).or_insert(0usize) += 1;
                output.push_str(&printed.code[cursor..start]);
                output.push_str(replacement);
                cursor = end + 1;
            }
            previous = Some(end);
        }
        ensure!(
            tokens
                .iter()
                .all(|(token, (_, count))| counts.get(token.as_str()) == Some(count)),
            "ambiguous CSS dependency placeholder in {file}"
        );
        output.push_str(&printed.code[cursor..]);
        Ok(ProcessedSource {
            code: output,
            assets,
            image_previews: previews.used,
        })
    }

    struct Provider<'a> {
        files: &'a Sources,
        catalog: &'a AssetCatalog,
        images: &'a ImageCatalog,
        entry: &'a str,
        used: Mutex<BTreeSet<String>>,
        imported: Mutex<BTreeSet<String>>,
    }
    impl SourceProvider for Provider<'_> {
        type Error = io::Error;
        fn read<'a>(&'a self, file: &Path) -> std::result::Result<&'a str, Self::Error> {
            let name = file
                .to_str()
                .ok_or_else(|| io_error("non-UTF-8 CSS import"))?;
            let source = self.files.get(name).ok_or_else(|| {
                io_error(format!(
                    "CSS import is missing or outside source directory: {name}"
                ))
            })?;
            self.used
                .lock()
                .expect("CSS dependencies")
                .insert(name.to_owned());
            source
                .processed
                .get_or_init(|| {
                    rebase(name, &source.raw, self.catalog, self.images)
                        .map_err(|e| format!("{name}: {e:#}"))
                })
                .as_ref()
                .map(|processed| processed.code.as_str())
                .map_err(|e| io_error(e.clone()))
        }
        fn resolve(
            &self,
            specifier: &str,
            originating_file: &Path,
        ) -> std::result::Result<ResolveResult, Self::Error> {
            // External styles are never fetched by the build; preserve their import.
            if specifier.starts_with("//")
                || Url::parse(specifier)
                    .is_ok_and(|u| matches!(u.scheme(), "https" | "http" | "data"))
            {
                if originating_file != Path::new(self.entry) {
                    return Err(io_error(
                        "external CSS imports must appear in the entry stylesheet before local imports",
                    ));
                }
                return Ok(ResolveResult::External(specifier.to_owned()));
            }
            if specifier.contains(['?', '#', '\\', ':']) || specifier.chars().any(char::is_control)
            {
                return Err(io_error("unsupported local CSS import URL"));
            }
            let decoded = percent_encoding::percent_decode_str(specifier)
                .decode_utf8()
                .map_err(|_| io_error("invalid UTF-8 CSS import"))?;
            if decoded.contains(['?', '#', '\\', ':', '\0'])
                || decoded.chars().any(char::is_control)
            {
                return Err(io_error("invalid local CSS import URL"));
            }
            let joined = if decoded.starts_with('/') {
                PathBuf::from(decoded.trim_start_matches('/'))
            } else {
                originating_file
                    .parent()
                    .unwrap_or(Path::new(""))
                    .join(decoded.as_ref())
            };
            let mut parts = Vec::new();
            for part in joined.components() {
                match part {
                    Component::Normal(x) => {
                        parts.push(x.to_str().ok_or_else(|| io_error("non-UTF-8 CSS import"))?)
                    }
                    Component::CurDir => {}
                    Component::ParentDir if !parts.is_empty() => {
                        parts.pop();
                    }
                    _ => return Err(io_error("CSS import escapes source directory")),
                }
            }
            let name = parts.join("/");
            if !css_path(&name) || !self.files.contains_key(&name) {
                return Err(io_error(format!(
                    "CSS import is missing or outside source directory: {name}"
                )));
            }
            // Lightning CSS merges repeated local imports across conditions and
            // may move them in the cascade. Reject ambiguous/cyclic graphs rather
            // than silently change their authored meaning.
            if !self
                .imported
                .lock()
                .expect("CSS import graph")
                .insert(name.clone())
            {
                return Err(io_error(format!(
                    "repeated or cyclic local CSS import: {name}"
                )));
            }
            Ok(ResolveResult::File(PathBuf::from(name)))
        }
    }
    fn read_sources(root: &Path, config: &CssConfig) -> Result<Sources> {
        let source = root.join(&config.source_dir);
        ensure!(
            source.is_dir() && source.canonicalize()? == source,
            "configured CSS source must be an existing real directory"
        );
        let mut files = Sources::new();
        let mut total = 0u64;
        // Skip private/hidden entries and symlinks, including symlink directories.
        for item in WalkDir::new(&source).into_iter().filter_entry(|entry| {
            entry.depth() == 0
                || (!entry.file_name().to_string_lossy().starts_with('.')
                    && !entry.file_type().is_symlink())
        }) {
            let item = item?;
            if !item.file_type().is_file() || item.path().extension().is_none_or(|e| e != "css") {
                continue;
            }
            let name = item
                .path()
                .strip_prefix(&source)?
                .to_str()
                .context("non-UTF-8 CSS source path")?
                .replace(std::path::MAIN_SEPARATOR, "/");
            if !css_path(&name) {
                continue;
            }
            ensure!(
                item.path().canonicalize()? == item.path(),
                "CSS sources may not use symlinks"
            );
            let size = item.metadata()?.len();
            total = total.saturating_add(size);
            ensure!(
                size <= 16 * 1024 * 1024 && total <= 64 * 1024 * 1024,
                "CSS source inventory exceeds build limits (16 MiB/file, 64 MiB total)"
            );
            let raw = fs::read_to_string(item.path())
                .with_context(|| format!("read CSS source {name}"))?;
            ensure!(
                raw.len() as u64 == size,
                "CSS source changed during build: {name}"
            );
            files.insert(
                name,
                Source {
                    hash: digest(raw.as_bytes()),
                    raw,
                    processed: OnceLock::new(),
                },
            );
        }
        Ok(files)
    }
    fn targets(config: &CssConfig) -> Targets {
        if config.targets.is_empty() {
            return Targets::default();
        }
        let get = |name: &str| config.targets.get(name).and_then(|s| version(s));
        Browsers {
            android: get("android"),
            chrome: get("chrome"),
            edge: get("edge"),
            firefox: get("firefox"),
            ie: get("ie"),
            ios_saf: get("ios_saf"),
            opera: get("opera"),
            safari: get("safari"),
            samsung: get("samsung"),
        }
        .into()
    }
    fn artifacts(root: &Path, logical: &str, entry: &Entry) -> Option<Vec<Artifact>> {
        if entry.hash.len() != 64 || !entry.hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        [
            (logical.to_owned(), false),
            (output_path(logical, &entry.hash), true),
        ]
        .into_iter()
        .map(|(path, immutable)| {
            let (bytes, fingerprint, _) = crate::file_index::discover(
                &root.join("dist").join(&path),
                &path,
                None,
                None,
                false,
            )
            .ok()?;
            (fingerprint.hash == entry.hash).then(|| Artifact {
                path,
                hash: entry.hash.clone(),
                bytes,
                immutable,
            })
        })
        .collect()
    }
    pub(super) fn prepare(
        root: &Path,
        config: &CssConfig,
        previous: &Graph,
        catalog: &AssetCatalog,
        images: &ImageCatalog,
        full: bool,
    ) -> Result<(Graph, Vec<Artifact>, usize)> {
        let sources = read_sources(root, config)?;
        let targets = targets(config);
        let revision = digest(
            &[
                include_bytes!("css.rs").as_slice(),
                include_bytes!("../Cargo.lock").as_slice(),
                crate::build::application_lock(root)?.as_bytes(),
            ]
            .concat(),
        );
        let mut graph = Graph::default();
        let mut result = Vec::new();
        let mut compiled = 0;
        for (logical, source) in &config.entries {
            ensure!(
                sources.contains_key(source),
                "CSS entry source is missing or outside the source directory: {source}"
            );
            let key = digest(&serde_json::to_vec(&(
                &revision,
                &config.source_dir,
                source,
                config.minify,
                &config.targets,
            ))?);
            if !full
                && let Some(old) = previous.entries.get(logical)
                && old.key == key
                && old.files.contains_key(source)
                && old.files.iter().all(|(name, hash)| {
                    sources.get(name).is_some_and(|source| &source.hash == hash)
                })
                && old
                    .assets
                    .iter()
                    .all(|(name, hash)| catalog.get(name).map(|asset| &asset.hash) == hash.as_ref())
                && old
                    .image_previews
                    .iter()
                    .all(|(name, path)| preview_path(images, name) == path.as_ref())
                && let Some(existing) = artifacts(root, logical, old)
            {
                graph.entries.insert(logical.clone(), old.clone());
                result.extend(existing);
                continue;
            }
            let provider = Provider {
                files: &sources,
                catalog,
                images,
                entry: source,
                used: Mutex::new(BTreeSet::new()),
                imported: Mutex::new(BTreeSet::from([source.clone()])),
            };
            // No source maps or serialized map archives are consumed here.
            // Reassess the dependency advisory policy before changing this.
            let mut bundler = Bundler::new(&provider, None, ParserOptions::default());
            let mut sheet = bundler
                .bundle(Path::new(source))
                .map_err(|e| anyhow::anyhow!("compile CSS {logical}: {e}"))?;
            if config.minify || !config.targets.is_empty() {
                sheet
                    .minify(MinifyOptions {
                        targets,
                        ..Default::default()
                    })
                    .map_err(|e| anyhow::anyhow!("optimize CSS {logical}: {e}"))?;
            }
            let output = sheet
                .to_css(PrinterOptions {
                    minify: config.minify,
                    targets,
                    ..Default::default()
                })
                .map_err(|e| anyhow::anyhow!("print CSS {logical}: {e}"))?;
            let bytes = output.code.into_bytes();
            let hash = digest(&bytes);
            let used = provider.used.lock().expect("CSS dependencies");
            let files = used
                .iter()
                .map(|name| (name.clone(), sources[name].hash.clone()))
                .collect();
            let assets = used
                .iter()
                .flat_map(|name| {
                    sources[name]
                        .processed
                        .get()
                        .expect("read CSS source")
                        .as_ref()
                        .expect("processed CSS source")
                        .assets
                        .iter()
                })
                .map(|(name, hash)| (name.clone(), hash.clone()))
                .collect();
            let image_previews = used
                .iter()
                .flat_map(|name| {
                    sources[name]
                        .processed
                        .get()
                        .expect("read CSS source")
                        .as_ref()
                        .expect("processed CSS source")
                        .image_previews
                        .iter()
                })
                .map(|(name, path)| (name.clone(), path.clone()))
                .collect();
            let bytes = AssetData::memory(bytes);
            for (path, immutable) in [
                (logical.clone(), false),
                (output_path(logical, &hash), true),
            ] {
                result.push(Artifact {
                    path,
                    hash: hash.clone(),
                    bytes: Arc::clone(&bytes),
                    immutable,
                });
            }
            graph.entries.insert(
                logical.clone(),
                Entry {
                    key,
                    files,
                    assets,
                    image_previews,
                    hash,
                },
            );
            compiled += 1;
        }
        Ok((graph, result, compiled))
    }
}
