//! Bounded persistent cache for deferred, build-registered local image variants.
use crate::{
    build::{digest, safe_relative},
    config::{CacheConfig, ImageConfig, ImageFormat},
    images::{
        Generation, ImageCatalog, ImageVariant, VariantInfo, configuration_key, encoder_revision,
    },
};
use anyhow::{Context, Result, ensure};
use axum::body::Bytes;
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};
use tokio::sync::{Semaphore, watch};

const DIRECTORY: &str = "runtime-images";
const PREFIX: &str = "/_next-rust/images/";

#[derive(Clone)]
struct Job {
    source: PathBuf,
    source_hash: String,
    url: String,
    variant: VariantInfo,
    generation: Generation,
}
impl Job {
    fn encode(&self, max_entry: usize) -> Result<Payload> {
        // Only bytes from the published original may produce its versioned URL.
        // No user-supplied source paths, arbitrary widths or remote requests.
        ensure!(
            self.source.canonicalize()? == self.source,
            "image source is not a real local file"
        );
        let bytes = read_bounded(&self.source, self.generation.max_source_bytes)?;
        ensure!(
            digest(&bytes) == self.source_hash,
            "published image source changed"
        );
        let variant = ImageVariant::runtime(
            self.source.to_string_lossy().into_owned(),
            bytes,
            self.variant.clone(),
            self.generation.clone(),
        );
        let bytes = variant.encode(&mut None)?;
        ensure!(
            bytes.len() <= max_entry,
            "optimized image exceeds runtime response limit"
        );
        Ok(Payload {
            hash: digest(&bytes),
            bytes: Bytes::from(bytes),
            format: self.variant.format,
        })
    }
}
#[derive(Clone)]
pub(crate) struct Payload {
    pub bytes: Bytes,
    pub hash: String,
    pub format: ImageFormat,
}
#[derive(Clone)]
pub(crate) enum Delivery {
    Ready(Payload, bool, Option<u64>),
    Original(String),
    Missing,
}
#[derive(Clone)]
struct DiskEntry {
    name: String,
    hash: String,
    size: u64,
    used: u64,
}
struct Flight {
    result: watch::Sender<Option<Delivery>>,
}
impl Flight {
    async fn wait(&self) -> Delivery {
        let mut rx = self.result.subscribe();
        loop {
            if let Some(result) = rx.borrow().clone() {
                return result;
            }
            if rx.changed().await.is_err() {
                return Delivery::Missing;
            }
        }
    }
}
/// The inventory belongs to one published generation. Requests keep using
/// its registered source paths and response policy while the active disk
/// cache can retire obsolete keys independently.
#[derive(Default)]
pub(crate) struct Inventory {
    jobs: Arc<BTreeMap<String, Job>>,
    max_entry: usize,
    max_concurrent: usize,
    max_age: Option<u64>,
}

#[derive(Default)]
struct State {
    directory: PathBuf,
    jobs: Arc<BTreeMap<String, Job>>,
    entries: BTreeMap<String, DiskEntry>,
    flights: BTreeMap<String, Arc<Flight>>,
    bytes: u64,
    sequence: u64,
    max_bytes: u64,
    max_entries: usize,
    max_entry: usize,
    max_concurrent: usize,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageCacheStats {
    pub deferred: usize,
    pub entries: usize,
    pub bytes: u64,
    pub in_flight: usize,
}

pub(crate) struct RuntimeCache {
    state: Mutex<State>,
    readers: Arc<Semaphore>,
}
impl Default for RuntimeCache {
    fn default() -> Self {
        Self {
            state: Mutex::new(State::default()),
            readers: Arc::new(Semaphore::new(8)),
        }
    }
}
fn hash_name(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn variant_name(value: &str) -> bool {
    value.rsplit_once('.').is_some_and(|(hash, ext)| {
        hash_name(hash) && matches!(ext, "webp" | "avif" | "jpg" | "png")
    })
}
fn parse_cache_name(name: &str) -> Option<(&str, &str)> {
    let (key, hash) = name.rsplit_once("--")?;
    (variant_name(key) && hash_name(hash)).then_some((key, hash))
}
fn real_dir(path: &Path, create: bool) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            ensure!(
                m.is_dir() && !m.file_type().is_symlink(),
                "invalid runtime image cache directory"
            );
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            fs::create_dir(path)?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}
fn read_bounded(path: &Path, max: usize) -> Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.file_type().is_file() && meta.len() <= max as u64,
        "invalid runtime image file"
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    fs::File::open(path)?
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= max, "runtime image file exceeds limit");
    Ok(bytes)
}
fn original_url(path: &str) -> String {
    let mut url = url::Url::parse("https://next-rust.invalid/").expect("internal URL");
    url.path_segments_mut()
        .expect("hierarchical URL")
        .clear()
        .extend(path.split('/'));
    url.path().to_owned()
}
fn remove_entry(s: &mut State, key: &str) -> Result<()> {
    if let Some(entry) = s.entries.get(key) {
        match fs::remove_file(s.directory.join(&entry.name)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("remove cached image"),
        }
        s.bytes = s.bytes.saturating_sub(entry.size);
        s.entries.remove(key);
    }
    Ok(())
}
fn trim(s: &mut State, incoming: u64, count: usize) -> Result<()> {
    let over = |s: &State| {
        s.bytes.saturating_add(incoming) > s.max_bytes
            || s.entries.len().saturating_add(count) > s.max_entries
    };
    if !over(s) {
        return Ok(());
    }
    // Bulk reductions must not repeatedly scan the entire cache.
    let mut victims: Vec<_> = s.entries.iter().map(|(k, e)| (e.used, k.clone())).collect();
    victims.sort_unstable();
    for (_, key) in victims {
        if !over(s) {
            break;
        }
        remove_entry(s, &key)?;
    }
    Ok(())
}
impl RuntimeCache {
    pub(crate) fn disable(&self) {
        self.state.lock().expect("runtime image cache").jobs = Arc::default();
    }
    pub(crate) fn stats(&self) -> ImageCacheStats {
        let s = self.state.lock().expect("runtime image cache");
        ImageCacheStats {
            deferred: s.jobs.len(),
            entries: s.entries.len(),
            bytes: s.bytes,
            in_flight: s.flights.len(),
        }
    }
    /// Publish the exact deferred inventory and prune obsolete cache artifacts.
    /// In-flight work stays bounded and cannot republish a removed key.
    pub(crate) fn configure(
        &self,
        root: &Path,
        output: &Path,
        config: &ImageConfig,
        http: &CacheConfig,
        catalog: &ImageCatalog,
        app_lock: &str,
    ) -> Result<(usize, Arc<Inventory>)> {
        let encoder = encoder_revision(app_lock);
        let mut jobs = BTreeMap::new();
        let mut lossy_version = None;
        for (source, info) in catalog {
            if !info.variants.iter().any(|v| v.deferred) {
                continue;
            }
            ensure!(
                safe_relative(source) && !crate::env::protected_path(source),
                "invalid deferred image source"
            );
            let generation = info
                .generation
                .as_ref()
                .context("deferred image lacks encoder configuration; rebuild site")?;
            let effective = config
                .effective(source)
                .context("deferred image configuration changed; rebuild site")?;
            ensure!(
                generation.encoder == encoder
                    && generation.configuration == configuration_key(&effective)
                    && effective.mode != crate::config::ImageMode::BuildTime
                    && hash_name(&info.source_hash)
                    && generation.max_pixels <= effective.max_pixels
                    && generation.max_source_bytes <= effective.max_source_bytes,
                "deferred image configuration or encoder changed; rebuild site before serving"
            );
            if let Some(expected) = &generation.webp_encoder
                && info
                    .variants
                    .iter()
                    .any(|variant| variant.deferred && variant.format == ImageFormat::Webp)
            {
                if lossy_version.is_none() {
                    lossy_version = Some(crate::images::lossy_webp_version()?);
                }
                ensure!(
                    lossy_version.as_ref() == Some(expected),
                    "lossy WebP encoder changed; rebuild site before serving"
                );
            }
            for variant in &info.variants {
                if !variant.deferred {
                    continue;
                }
                let Some(key) = variant.path.strip_prefix("_next-rust/images/") else {
                    continue;
                };
                if !variant_name(key)
                    || !key.ends_with(&format!(".{}", variant.format.extension()))
                    || variant.width == 0
                    || variant.height == 0
                    || u64::from(variant.width) * u64::from(variant.height) > generation.max_pixels
                    || !crate::images::valid_variant_key(&info.source_hash, variant, generation)
                {
                    continue;
                }
                jobs.entry(key.to_owned()).or_insert_with(|| Job {
                    source: output.join(source),
                    source_hash: info.source_hash.clone(),
                    url: original_url(source),
                    variant: variant.clone(),
                    generation: generation.clone(),
                });
            }
        }
        let base = root.join(".next-rust");
        let dir = base.join(DIRECTORY);
        let mut state = self.state.lock().expect("runtime image cache");
        let create = !jobs.is_empty() && config.cache_max_bytes > 0 && config.cache_max_entries > 0;
        let exists = real_dir(&base, create)? && real_dir(&dir, create)?;
        let mut found = Vec::new();
        let mut removed = 0;
        if exists {
            for file in fs::read_dir(&dir)? {
                let file = file?;
                let Some(name) = file.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if name.starts_with(".nr-image-") && file.file_type()?.is_file() {
                    fs::remove_file(file.path())?;
                    continue;
                }
                let Some((key, hash)) = parse_cache_name(&name) else {
                    continue;
                };
                let meta = fs::symlink_metadata(file.path())?;
                if !jobs.contains_key(key)
                    || !meta.file_type().is_file()
                    || meta.len() > config.runtime_max_entry_bytes as u64
                    || config.cache_max_bytes == 0
                    || config.cache_max_entries == 0
                {
                    // Only framework-owned file names in the private cache.
                    if !meta.is_dir() {
                        fs::remove_file(file.path())?;
                        removed += 1;
                    }
                    continue;
                }
                found.push((
                    meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    key.to_owned(),
                    hash.to_owned(),
                    name,
                    meta.len(),
                ));
            }
        }
        found.sort_by_key(|e| e.0);
        state.directory = dir;
        state.jobs = Arc::new(jobs);
        state.entries.clear();
        state.bytes = 0;
        state.max_bytes = config.cache_max_bytes;
        state.max_entries = config.cache_max_entries;
        state.max_entry = config.runtime_max_entry_bytes;
        state.max_concurrent = config.runtime_max_concurrent;
        for (_, key, hash, name, size) in found {
            if state.entries.contains_key(&key) {
                removed += 1;
            }
            remove_entry(&mut state, &key)?;
            state.sequence = state.sequence.saturating_add(1);
            let used = state.sequence;
            state.bytes += size;
            state.entries.insert(
                key,
                DiskEntry {
                    name,
                    hash,
                    size,
                    used,
                },
            );
        }
        let before = state.entries.len();
        trim(&mut state, 0, 0)?;
        removed += before - state.entries.len();
        let inventory = Arc::new(Inventory {
            jobs: state.jobs.clone(),
            max_entry: config.runtime_max_entry_bytes,
            max_concurrent: config.runtime_max_concurrent,
            max_age: http.enabled.then_some(http.immutable_max_age),
        });
        Ok((removed, inventory))
    }

    pub(crate) async fn request(
        self: &Arc<Self>,
        inventory: &Inventory,
        uri_path: &str,
    ) -> Delivery {
        let Some(key) = uri_path
            .strip_prefix(PREFIX)
            .filter(|key| variant_name(key))
        else {
            return Delivery::Missing;
        };
        let key = key.to_owned();
        let Some(job) = inventory.jobs.get(&key).cloned() else {
            return Delivery::Missing;
        };
        // Disk hits do not consume the expensive encoder concurrency budget.
        let hit = {
            let mut s = self.state.lock().expect("runtime image cache");
            s.sequence = s.sequence.saturating_add(1);
            let used = s.sequence;
            s.entries
                .get_mut(&key)
                .map(|entry| {
                    entry.used = used;
                    entry.clone()
                })
                .map(|entry| (entry, s.directory.clone()))
        };
        if let Some((entry, directory)) = hit {
            let cap = inventory.max_entry;
            let Ok(permit) = self.readers.clone().try_acquire_owned() else {
                return Delivery::Original(job.url.clone());
            };
            let path = directory.join(&entry.name);
            let expected = entry.hash.clone();
            let read = tokio::task::spawn_blocking(move || -> Result<Bytes> {
                let _permit = permit;
                ensure!(path.canonicalize()? == path, "invalid cache path");
                let data = read_bounded(&path, cap)?;
                ensure!(digest(&data) == expected, "cached image content changed");
                // Best effort persistent LRU across process restarts.
                if let Ok(file) = fs::File::open(&path) {
                    let _ = file.set_modified(SystemTime::now());
                }
                Ok(Bytes::from(data))
            })
            .await;
            let mut s = self.state.lock().expect("runtime image cache");
            if let Ok(Ok(bytes)) = read
                && bytes.len() <= inventory.max_entry
            {
                return Delivery::Ready(
                    Payload {
                        bytes,
                        hash: entry.hash,
                        format: job.variant.format,
                    },
                    true,
                    inventory.max_age,
                );
            }
            if s.entries.get(&key).is_some_and(|e| e.name == entry.name) {
                let _ = remove_entry(&mut s, &key);
            }
        }
        let (flight, start) = {
            let mut s = self.state.lock().expect("runtime image cache");
            if let Some(flight) = s.flights.get(&key) {
                (flight.clone(), None)
            } else {
                if s.flights.len() >= s.max_concurrent.min(inventory.max_concurrent) {
                    return Delivery::Original(job.url.clone());
                }
                let flight = Arc::new(Flight {
                    result: watch::channel(None).0,
                });
                s.flights.insert(key.clone(), flight.clone());
                (flight, Some((job.clone(), inventory.max_entry)))
            }
        };
        if let Some((job, cap)) = start {
            let cache = self.clone();
            let finish = flight.clone();
            tokio::spawn(async move {
                let work = job.clone();
                let result = tokio::task::spawn_blocking(move || work.encode(cap)).await;
                // File IO and LRU eviction occur on the blocking pool.
                let cache2 = cache.clone();
                let key2 = key.clone();
                let finish2 = finish.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let mut s = cache2.state.lock().expect("runtime image cache");
                    s.flights.remove(&key2);
                    let delivery = if let Ok(Ok(payload)) = result {
                        // Retired work can satisfy its already pinned request,
                        // but cannot reinsert an obsolete key into the active cache.
                        if s.jobs.contains_key(&key2) && payload.bytes.len() <= s.max_entry {
                            let _ = store(&mut s, &key2, &payload);
                        }
                        Delivery::Ready(payload, false, None)
                    } else {
                        Delivery::Original(job.url)
                    };
                    finish2.result.send_replace(Some(delivery));
                })
                .await;
                if result.is_err() {
                    cache
                        .state
                        .lock()
                        .expect("runtime image cache")
                        .flights
                        .remove(&key);
                    finish.result.send_replace(Some(Delivery::Missing));
                }
            });
        }
        match flight.wait().await {
            Delivery::Ready(payload, cached, _) if payload.bytes.len() <= inventory.max_entry => {
                Delivery::Ready(payload, cached, inventory.max_age)
            }
            Delivery::Ready(..) | Delivery::Original(_) => Delivery::Original(job.url),
            Delivery::Missing => Delivery::Missing,
        }
    }
}
fn store(s: &mut State, key: &str, payload: &Payload) -> Result<()> {
    let size = payload.bytes.len() as u64;
    if s.max_entries == 0 || size > s.max_bytes || s.max_bytes == 0 {
        return Ok(());
    }
    ensure!(
        s.directory.canonicalize()? == s.directory,
        "invalid runtime image cache path"
    );
    remove_entry(s, key)?;
    trim(s, size, 1)?;
    let name = format!("{key}--{}", payload.hash);
    let mut file = tempfile::Builder::new()
        .prefix(".nr-image-")
        .tempfile_in(&s.directory)?;
    file.write_all(&payload.bytes)?;
    file.persist(s.directory.join(&name))
        .context("publish cached image")?;
    s.sequence = s.sequence.saturating_add(1);
    s.bytes += size;
    s.entries.insert(
        key.to_owned(),
        DiskEntry {
            name,
            hash: payload.hash.clone(),
            size,
            used: s.sequence,
        },
    );
    Ok(())
}
