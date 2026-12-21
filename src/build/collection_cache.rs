//! The generation manifest is the commit record. Payload blobs are immutable,
//! content-addressed private data; speculative writes are unreferenced until
//! the corresponding site generation becomes active.
use super::{
    MANIFEST_NAME, MANIFEST_VERSION,
    filesystem::{digest, ensure_directory, reject_symlink, safe_relative, write_atomic},
    manifest::StaticRow,
    publication,
    reports::{BuildMode, CollectionCounts},
};
use crate::{collections::StaticCollection, file_index::Stamp, routing::RoutePattern};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::BufReader,
    path::{Path, PathBuf},
    sync::Arc,
};

const DIRECTORY: &str = "collection-data";
const CACHE_VERSION: u32 = 1;
const ATTEMPTS: usize = 3;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Checkpoint {
    version: u32,
    source_revision: String,
    rows: BTreeMap<String, CachedRow>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedRow {
    params: Value,
    revision: String,
    payload: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stamp: Option<Stamp>,
}

#[derive(Clone, Debug)]
pub(super) struct StoredRow {
    directory: Arc<PathBuf>,
    cached: CachedRow,
}
impl StoredRow {
    pub(super) fn params(&self) -> &Value {
        &self.cached.params
    }
    pub(super) fn payload_hash(&self) -> &str {
        &self.cached.payload
    }

    pub(super) fn estimated_bytes(&self) -> u64 {
        self.cached
            .stamp
            .map(|stamp| stamp.size)
            .or_else(|| {
                fs::metadata(self.directory.join(format!("{}.json", self.cached.payload)))
                    .ok()
                    .map(|m| m.len())
            })
            .unwrap_or(super::resources::MIB)
    }

    pub(super) fn data(&self) -> Result<Arc<Value>> {
        let (data, _) = read_payload(&self.directory, &self.cached.payload)
            .context("collection payload disappeared or changed during the build")?;
        Ok(Arc::new(combine(data, &self.cached.params)?))
    }
}

pub(super) type Checkpoints = BTreeMap<String, Checkpoint>;

pub(super) fn deserialize_checkpoints<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Checkpoints, D::Error> {
    let value = Value::deserialize(deserializer)?;
    // A collection checkpoint is disposable. Preserve the authoritative
    // output manifest when a cache schema is incompatible or malformed.
    let Value::Object(map) = value else {
        return Ok(Checkpoints::new());
    };
    Ok(map
        .into_iter()
        .filter_map(|(name, value)| {
            serde_json::from_value::<Checkpoint>(value)
                .ok()
                .map(|value| (name, value))
        })
        .collect())
}

pub(super) struct BuildCollections<'a> {
    directory: PathBuf,
    previous: &'a Checkpoints,
    mode: BuildMode,
    fast_index: bool,
    resources: &'a super::BuildResources,
    pub next: Checkpoints,
    pub stats: CollectionCounts,
}
struct IndexRow {
    params: Value,
    revision: String,
}

impl<'a> BuildCollections<'a> {
    pub(super) fn new(
        cache: &Path,
        previous: &'a Checkpoints,
        mode: BuildMode,
        fast_index: bool,
        resources: &'a super::BuildResources,
    ) -> Self {
        Self {
            directory: cache.join(DIRECTORY),
            previous,
            mode,
            fast_index,
            resources,
            next: Checkpoints::new(),
            stats: CollectionCounts::default(),
        }
    }

    pub(super) fn cached_rows(
        &self,
        pattern: &RoutePattern,
        source: &StaticCollection,
    ) -> Result<Option<Vec<StaticRow>>> {
        let Some(checkpoint) = self.previous.get(pattern.name()).filter(|checkpoint| {
            checkpoint.version == CACHE_VERSION && checkpoint.source_revision == source.revision
        }) else {
            return Ok(None);
        };
        ensure_directory(&self.directory, false)?;
        let directory = Arc::new(self.directory.clone());
        let mut rows = Vec::with_capacity(checkpoint.rows.len());
        for cached in checkpoint.rows.values() {
            let stored = StoredRow {
                directory: Arc::clone(&directory),
                cached: cached.clone(),
            };
            stored.data().context(
                "collection fixture cache is missing or damaged; provide test-render.json",
            )?;
            rows.push(StaticRow::Stored(stored));
        }
        Ok(Some(rows))
    }

    pub(super) fn rows(
        &mut self,
        pattern: &RoutePattern,
        source: &StaticCollection,
        runtime: Option<&tokio::runtime::Handle>,
    ) -> Result<Vec<StaticRow>> {
        ensure!(pattern.is_dynamic(), "collections require a dynamic route");
        ensure!(
            (1..=4096).contains(&source.batch_size),
            "collection batch size must be 1..=4096"
        );
        ensure!(
            !source.revision.is_empty(),
            "collection source revision cannot be empty"
        );
        ensure_directory(&self.directory, true)?;
        let directory = Arc::new(self.directory.clone());
        let previous = self.previous.get(pattern.name()).filter(|checkpoint| {
            self.mode == BuildMode::Incremental
                && checkpoint.version == CACHE_VERSION
                && checkpoint.source_revision == source.revision
        });
        for attempt in 1..=ATTEMPTS {
            self.stats.index_queries += 1;
            let index = indexed_rows(pattern, source, runtime)?;
            let mut checkpoint = Checkpoint {
                version: CACHE_VERSION,
                source_revision: source.revision.clone(),
                rows: BTreeMap::new(),
            };
            let mut rows = BTreeMap::new();
            let mut missing = Vec::new();
            for (id, current) in &index {
                if let Some(cached) = previous.and_then(|p| p.rows.get(id))
                    && cached.revision == current.revision
                    && cached.params == current.params
                    && let Some(cached) =
                        validated_cached_row(&self.directory, cached, self.fast_index)
                {
                    rows.insert(
                        id.clone(),
                        StaticRow::Stored(StoredRow {
                            directory: Arc::clone(&directory),
                            cached: cached.clone(),
                        }),
                    );
                    checkpoint.rows.insert(id.clone(), cached);
                } else {
                    missing.push(id.clone());
                }
            }
            let reused = rows.len();
            let mut disagreement = None;
            let mut offset = 0;
            let mut estimated_row_bytes = super::resources::MIB;
            let mut calibrated = false;
            while offset < missing.len() {
                let allowed = self
                    .resources
                    .batch_capacity(estimated_row_bytes, "load one collection record")?;
                // Calibrate the first load conservatively, then grow to the
                // provider's explicit upper bound as observed payloads permit.
                let count =
                    allowed
                        .min(source.batch_size)
                        .min(if calibrated { usize::MAX } else { 8 });
                let end = offset.saturating_add(count).min(missing.len());
                let batch = &missing[offset..end];
                let mut largest = 64 * 1024;

                self.stats.load_batches += 1;
                self.stats.loaded += batch.len();
                let records = source
                    .load
                    .call(batch.to_vec(), runtime)
                    .with_context(|| format!("load collection {} IDs {batch:?}", pattern.name()))?;
                match validate_batch(batch, records, &index) {
                    Ok(records) => {
                        for (id, mut data) in records {
                            let current = &index[&id];
                            data.sort_all_objects();
                            let (payload, stamp, bytes) =
                                store_payload(&self.directory, &data, self.fast_index)?;
                            largest = largest.max(bytes.saturating_mul(8));
                            let cached = CachedRow {
                                params: current.params.clone(),
                                revision: current.revision.clone(),
                                payload,
                                stamp: if self.fast_index { stamp } else { None },
                            };
                            rows.insert(
                                id.clone(),
                                StaticRow::Stored(StoredRow {
                                    directory: Arc::clone(&directory),
                                    cached: cached.clone(),
                                }),
                            );
                            checkpoint.rows.insert(id, cached);
                        }
                        calibrated = true;
                        estimated_row_bytes = largest;
                        offset = end;
                    }
                    Err(error) => {
                        disagreement = Some(error);
                        break;
                    }
                }
            }
            if let Some(error) = disagreement {
                self.stats.retries += 1;
                if attempt == ATTEMPTS {
                    return Err(error).with_context(|| format!(
                        "collection {} changed or returned inconsistent records after {ATTEMPTS} attempts",
                        pattern.name()));
                }
                continue;
            }
            self.stats.indexed += index.len();
            self.stats.reused += reused;
            self.next.insert(pattern.name().to_owned(), checkpoint);
            publication::sync_directory(&self.directory)?;
            return Ok(rows.into_values().collect());
        }
        unreachable!("bounded collection retry loop")
    }
}

fn indexed_rows(
    pattern: &RoutePattern,
    source: &StaticCollection,
    runtime: Option<&tokio::runtime::Handle>,
) -> Result<BTreeMap<String, IndexRow>> {
    let raw = source
        .index
        .call((), runtime)
        .with_context(|| format!("index collection {}", pattern.name()))?;
    let mut index = BTreeMap::new();
    let mut paths = BTreeSet::new();
    for row in raw {
        ensure!(
            !row.revision.is_empty(),
            "collection {} ID {} has an empty revision",
            pattern.name(),
            row.id
        );
        let (path, mut params) = pattern
            .collection_params(&row.params)
            .with_context(|| format!("collection {} ID {}", pattern.name(), row.id))?;
        ensure!(
            path.split('/').next() != Some("_next-rust"),
            "collection path uses reserved framework namespace"
        );
        params.sort_all_objects();
        ensure!(
            paths.insert(path.clone()),
            "collection {} has duplicate path /{path}",
            pattern.name()
        );
        ensure!(
            index
                .insert(
                    row.id.clone(),
                    IndexRow {
                        params,
                        revision: row.revision
                    }
                )
                .is_none(),
            "collection {} has duplicate ID {}",
            pattern.name(),
            row.id
        );
    }
    Ok(index)
}

fn validate_batch(
    batch: &[String],
    records: Vec<crate::collections::RawRecord>,
    index: &BTreeMap<String, IndexRow>,
) -> Result<BTreeMap<String, Value>> {
    let expected: BTreeSet<_> = batch.iter().collect();
    let mut result = BTreeMap::new();
    for record in records {
        ensure!(
            expected.contains(&record.id),
            "unexpected collection ID {}",
            record.id
        );
        let indexed = &index[&record.id];
        ensure!(
            indexed.revision == record.revision,
            "revision changed for collection ID {}",
            record.id
        );
        // Validate parameter consistency without retaining another copy of the payload.
        validate_data(&record.data, &indexed.params)
            .with_context(|| format!("collection ID {}", record.id))?;
        ensure!(
            result.insert(record.id.clone(), record.data).is_none(),
            "duplicate loaded collection ID {}",
            record.id
        );
    }
    for id in batch {
        ensure!(result.contains_key(id), "missing loaded collection ID {id}");
    }
    Ok(result)
}

fn validate_data(data: &Value, params: &Value) -> Result<()> {
    let data = data
        .as_object()
        .context("collection payload must be an object")?;
    for (name, value) in params
        .as_object()
        .context("collection parameters must be an object")?
    {
        ensure!(
            data.get(name).is_none_or(|field| field == value),
            "collection data field {name} conflicts with indexed route parameter"
        );
    }
    Ok(())
}
fn combine(mut data: Value, params: &Value) -> Result<Value> {
    validate_data(&data, params)?;
    data.as_object_mut()
        .expect("validated object")
        .extend(params.as_object().expect("validated params").clone());
    data.sort_all_objects();
    Ok(data)
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}
fn validated_cached_row(
    directory: &Path,
    cached: &CachedRow,
    fast_index: bool,
) -> Option<CachedRow> {
    if !valid_hash(&cached.payload) {
        return None;
    }
    let current = Stamp::read(&directory.join(format!("{}.json", cached.payload)));
    if fast_index && current.is_some() && current == cached.stamp {
        return Some(cached.clone());
    }
    let (data, stamp) = read_payload(directory, &cached.payload)?;
    validate_data(&data, &cached.params).ok()?;
    let mut cached = cached.clone();
    cached.stamp = if fast_index { stamp } else { None };
    Some(cached)
}

fn read_payload(directory: &Path, hash: &str) -> Option<(Value, Option<Stamp>)> {
    if !valid_hash(hash) {
        return None;
    }
    let path = directory.join(format!("{hash}.json"));
    if !fs::symlink_metadata(&path).ok()?.file_type().is_file() {
        return None;
    }
    let before = Stamp::read(&path);
    let bytes = fs::read(&path).ok()?;
    if digest(&bytes) != hash {
        return None;
    }
    let data: Value = serde_json::from_slice(&bytes).ok()?;
    let stamp = before.filter(|stamp| Stamp::read(&path) == Some(*stamp));
    data.is_object().then_some((data, stamp))
}

fn store_payload(
    directory: &Path,
    data: &Value,
    fast_index: bool,
) -> Result<(String, Option<Stamp>, u64)> {
    let bytes = serde_json::to_vec(data)?;
    let hash = digest(&bytes);
    let stamp = if let Some((_, stamp)) = read_payload(directory, &hash) {
        stamp
    } else {
        let path = directory.join(format!("{hash}.json"));
        write_atomic(&path, &bytes, false)?;
        fs::File::open(&path)?.sync_all()?;
        if fast_index {
            // Never attach the identity of an externally replaced or edited
            // file to the digest of the payload that we intended to write.
            let before = Stamp::read(&path);
            ensure!(
                crate::file_index::digest_file(&path)? == hash,
                "collection payload changed while storing"
            );
            before.filter(|stamp| Stamp::read(&path) == Some(*stamp))
        } else {
            None
        }
    };
    Ok((hash, stamp, bytes.len() as u64))
}

// Pruning only needs collection references. Reading the full manifest here
// duplicates all of its output entries, link facts and inventories while the
// published manifest is still in memory. Stream past those unrelated fields.
#[derive(Deserialize)]
struct CollectionReferences {
    version: u32,
    #[serde(rename = "entries", deserialize_with = "validate_output_index")]
    _entries: (),
    #[serde(
        default,
        rename = "private_entries",
        deserialize_with = "validate_output_index"
    )]
    _private_entries: (),
    #[serde(default)]
    collections: Checkpoints,
}

fn validate_output_index<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<(), D::Error> {
    struct OutputIndex;

    impl<'de> serde::de::Visitor<'de> for OutputIndex {
        type Value = ();

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an output manifest map")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> std::result::Result<(), M::Error> {
            while let Some(path) = map.next_key::<String>()? {
                if !safe_relative(&path) {
                    return Err(serde::de::Error::custom("invalid output in build manifest"));
                }
                map.next_value::<serde::de::IgnoredAny>()?;
            }
            Ok(())
        }
    }

    deserializer.deserialize_map(OutputIndex)
}

fn collection_references(path: &Path) -> Result<Checkpoints> {
    reject_symlink(path)?;
    let file = fs::File::open(path)
        .with_context(|| format!("open collection manifest {}", path.display()))?;
    let manifest: CollectionReferences = serde_json::from_reader(BufReader::new(file))
        .with_context(|| format!("read collection references from {}", path.display()))?;
    ensure!(
        manifest.version == MANIFEST_VERSION,
        "unsupported build manifest version"
    );
    // Refuse to prune if a retained generation has a malformed checkpoint.
    // Every retained reference must be accounted for before deleting blobs.
    for checkpoint in manifest.collections.values() {
        ensure!(
            checkpoint.rows.values().all(|row| valid_hash(&row.payload)),
            "invalid collection payload reference"
        );
    }
    Ok(manifest.collections)
}

/// Run after publication and generation reaping, preserving every payload
/// referenced by the current, previous or still-leased generation.
pub(super) fn prune(root: &Path) -> Result<()> {
    let cache = root.join(".next-rust");
    let directory = cache.join(DIRECTORY);
    if !directory.exists() {
        return Ok(());
    }
    ensure_directory(&directory, false)?;
    let mut keep = BTreeSet::new();
    for item in fs::read_dir(cache.join("generations"))? {
        let item = item?;
        if !item.file_type()?.is_dir()
            || !item
                .file_name()
                .to_str()
                .is_some_and(publication::generation_name)
        {
            continue;
        }
        let collections = collection_references(&item.path().join(MANIFEST_NAME))?;
        for checkpoint in collections.into_values() {
            keep.extend(checkpoint.rows.into_values().map(|row| row.payload));
        }
    }
    for item in fs::read_dir(directory)? {
        let item = item?;
        let name = item.file_name();
        let Some(hash) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|hash| valid_hash(hash))
        else {
            continue;
        };
        if !keep.contains(hash) && !item.file_type()?.is_dir() {
            fs::remove_file(item.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pruning_keeps_all_generation_references_and_reclaims_only_unused_payloads() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join(".next-rust");
        let directory = cache.join(DIRECTORY);
        fs::create_dir_all(&directory).unwrap();
        let hashes = ["a".repeat(64), "b".repeat(64), "c".repeat(64)];
        for hash in &hashes {
            fs::write(directory.join(format!("{hash}.json")), "{}").unwrap();
        }

        for (generation, hash) in [("gen-active", &hashes[0]), ("gen-leased", &hashes[1])] {
            let path = cache.join("generations").join(generation);
            fs::create_dir_all(&path).unwrap();
            let manifest = json!({
                "version": MANIFEST_VERSION,
                "entries": {},
                "collections": {
                    "items/[id]": {
                        "version": CACHE_VERSION,
                        "source_revision": "1",
                        "rows": {
                            "item": {"params": {"id": "item"}, "revision": "1", "payload": hash}
                        }
                    }
                }
            });
            fs::write(
                path.join(MANIFEST_NAME),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
        }

        let leased = cache.join("generations/gen-leased").join(MANIFEST_NAME);
        let original = fs::read(&leased).unwrap();
        for malformed in [
            b"{".to_vec(),
            serde_json::to_vec(&json!({"version": MANIFEST_VERSION, "entries": null})).unwrap(),
            serde_json::to_vec(&json!({"version": MANIFEST_VERSION, "entries": {"../bad": {}}}))
                .unwrap(),
            serde_json::to_vec(&json!({"version": MANIFEST_VERSION + 1, "entries": {}})).unwrap(),
            serde_json::to_vec(&json!({
                "version": MANIFEST_VERSION,
                "entries": {},
                "collections": {"invalid": {"version": CACHE_VERSION}}
            }))
            .unwrap(),
        ] {
            fs::write(&leased, malformed).unwrap();
            assert!(prune(root.path()).is_err());
            assert!(
                hashes
                    .iter()
                    .all(|hash| directory.join(format!("{hash}.json")).is_file())
            );
        }

        fs::write(&leased, original).unwrap();
        prune(root.path()).unwrap();
        assert!(
            hashes[..2]
                .iter()
                .all(|hash| directory.join(format!("{hash}.json")).is_file())
        );
        assert!(!directory.join(format!("{}.json", hashes[2])).exists());
    }
}
