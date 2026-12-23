//! Persistent file identity index and lazily materialized asset bytes.
//!
//! Strong Unix stamps are an opt-in optimization, not the content-addressed asset key.
//! Files without usable identities fall back to content hashing. Users must use
//! strict mode on uncertain/coarse filesystems; stat equality is a heuristic.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Stamp {
    pub size: u64,
    device: u64,
    inode: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}
impl Stamp {
    pub fn read(path: &Path) -> Option<Self> {
        Self::from_metadata(&fs::symlink_metadata(path).ok()?)
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn matches_snapshot(self, other: Self) -> bool {
        // Btrfs gives the snapshot a new device identity but preserves the
        // file inode, timestamps and size. Use only after a verified snapshot.
        Self {
            device: other.device,
            ..self
        } == other
    }
    #[cfg(unix)]
    pub fn from_metadata(m: &fs::Metadata) -> Option<Self> {
        if !m.file_type().is_file() {
            return None;
        }
        Self::identity(m)
    }
    #[cfg(unix)]
    fn identity(m: &fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        if m.ctime_nsec() == 0 {
            return None;
        }
        Some(Self {
            size: m.len(),
            device: m.dev(),
            inode: m.ino(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        })
    }
    #[cfg(unix)]
    fn directory(path: &Path) -> Option<Self> {
        let metadata = fs::symlink_metadata(path).ok()?;
        if !metadata.is_dir() {
            return None;
        }
        Self::identity(&metadata)
    }
    #[cfg(not(unix))]
    fn directory(_path: &Path) -> Option<Self> {
        None
    }

    #[cfg(not(unix))]
    pub fn from_metadata(_m: &fs::Metadata) -> Option<Self> {
        None
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Fingerprint {
    pub hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stamp: Option<Stamp>,
}
pub(crate) type InputIndex = BTreeMap<String, Fingerprint>;

struct LazySource {
    path: PathBuf,
    label: String,
    fingerprint: Fingerprint,
    limit: Option<u64>,
}
enum AssetSource {
    Memory(Arc<[u8]>),
    File(LazySource),
}

pub(crate) struct AssetData {
    size: u64,
    source: AssetSource,
}
impl AssetData {
    pub fn memory(bytes: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            size: bytes.len() as u64,
            source: AssetSource::Memory(Arc::from(bytes)),
        })
    }
    pub fn len(&self) -> u64 {
        self.size
    }
    pub fn bytes(&self) -> Result<Arc<[u8]>> {
        let source = match &self.source {
            AssetSource::Memory(bytes) => return Ok(Arc::clone(bytes)),
            AssetSource::File(source) => source,
        };
        ensure!(
            Stamp::read(&source.path) == source.fingerprint.stamp,
            "asset changed during build: {}",
            source.path.display()
        );
        let bytes = read_file(
            &source.path,
            &source.label,
            Some(self.size.min(source.limit.unwrap_or(self.size))),
        )?;
        ensure!(
            Stamp::read(&source.path) == source.fingerprint.stamp
                && bytes.len() as u64 == self.size
                && crate::build::digest(&bytes) == source.fingerprint.hash,
            "asset changed during build: {}",
            source.path.display()
        );
        // File-backed assets may include hundreds of large image sources.
        // Each transformation owns its verified bytes only until it finishes.
        Ok(Arc::from(bytes))
    }
    /// Materialize a passthrough asset directly into a temporary output file.
    /// Only transformations that need the entire source call bytes().
    pub fn write_to(&self, mut writer: impl Write) -> Result<String> {
        let source = match &self.source {
            AssetSource::Memory(bytes) => {
                writer.write_all(bytes)?;
                return Ok(crate::build::digest(bytes));
            }
            AssetSource::File(source) => source,
        };
        ensure!(
            Stamp::read(&source.path) == source.fingerprint.stamp,
            "asset changed during build: {}",
            source.label
        );
        let hash = stream_file(&source.path, self.size, &mut writer)?;
        ensure!(
            hash == source.fingerprint.hash
                && Stamp::read(&source.path) == source.fingerprint.stamp,
            "asset changed during build: {}",
            source.label
        );
        Ok(hash)
    }
}
fn read_file(path: &Path, label: &str, limit: Option<u64>) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.file_type().is_file(),
        "not a regular asset: {}",
        path.display()
    );
    if let Some(limit) = limit {
        ensure!(
            metadata.len() <= limit,
            "image exceeds max_source_bytes: {label}"
        );
        let mut bytes = Vec::new();
        fs::File::open(path)?
            .take(limit + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= limit,
            "image exceeds max_source_bytes: {label}"
        );
        Ok(bytes)
    } else {
        fs::read(path).with_context(|| format!("read asset {}", path.display()))
    }
}
/// Hash an ordinary regular file without buffering its entire contents.
pub(crate) fn digest_file(path: &Path) -> io::Result<String> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        return Err(io::Error::from(io::ErrorKind::IsADirectory));
    }
    if !metadata.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(fs::File::open(path)?)?;
    Ok(hasher.finalize().to_hex().to_string())
}

/// Check the known byte length while hashing and copying in bounded chunks.
fn stream_file(path: &Path, size: u64, mut writer: impl Write) -> Result<String> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.file_type().is_file() && metadata.len() == size,
        "asset changed during build: {}",
        path.display()
    );
    let mut file = fs::File::open(path)?.take(size.saturating_add(1));
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        ensure!(
            total <= size,
            "asset changed during build: {}",
            path.display()
        );
        hasher.update(&buffer[..n]);
        writer.write_all(&buffer[..n])?;
    }
    ensure!(
        total == size,
        "asset changed during build: {}",
        path.display()
    );
    Ok(hasher.finalize().to_hex().to_string())
}

pub(crate) fn discover(
    path: &Path,
    label: &str,
    limit: Option<u64>,
    old: Option<&Fingerprint>,
    fast: bool,
) -> Result<(Arc<AssetData>, Fingerprint, bool)> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.file_type().is_file(),
        "not a regular asset: {}",
        path.display()
    );
    if let Some(limit) = limit {
        ensure!(
            metadata.len() <= limit,
            "image exceeds max_source_bytes: {label}"
        );
    }
    let stamp = Stamp::from_metadata(&metadata);
    if fast
        && stamp.is_some()
        && let Some(old) = old.filter(|old| old.stamp == stamp)
    {
        let size = stamp.expect("strong stamp").size;
        if let Some(limit) = limit {
            ensure!(size <= limit, "image exceeds max_source_bytes: {label}");
        }
        let data = Arc::new(AssetData {
            size,
            source: AssetSource::File(LazySource {
                path: path.to_owned(),
                label: label.to_owned(),
                fingerprint: old.clone(),
                limit,
            }),
        });
        return Ok((data, old.clone(), true));
    }
    let size = metadata.len();
    let hash = stream_file(path, size, io::sink())?;
    let after = Stamp::read(path);
    if stamp.is_some() {
        ensure!(
            stamp == after,
            "asset changed during build: {}",
            path.display()
        );
    }
    let fp = Fingerprint {
        hash,
        stamp: after.filter(|_| stamp == after),
    };
    let data = Arc::new(AssetData {
        size,
        source: AssetSource::File(LazySource {
            path: path.to_owned(),
            label: label.to_owned(),
            fingerprint: fp.clone(),
            limit,
        }),
    });
    Ok((data, fp, false))
}

/// Reuse enumerated directory entries on trusted high-resolution local filesystems.
/// Regular file content is still independently checked by the caller.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Inventory {
    dirs: BTreeMap<String, Option<Stamp>>,
    pub files: Vec<String>,
}

impl Inventory {
    pub(crate) fn read(
        root: &Path,
        previous: Option<&Self>,
        protect_env: bool,
    ) -> Result<(Self, usize)> {
        let safe = |name: &str| {
            crate::build::safe_relative(name) && !(protect_env && crate::env::protected_path(name))
        };
        if let Some(old) = previous
            && old.dirs.contains_key("")
            && old.dirs.iter().all(|(name, stamp)| {
                (name.is_empty() || safe(name))
                    && stamp.is_some()
                    && Stamp::directory(&root.join(name)) == *stamp
            })
            && old.files.iter().all(|name| {
                safe(name)
                    && old
                        .dirs
                        .contains_key(name.rsplit_once('/').map_or("", |(p, _)| p))
            })
        {
            return Ok((old.clone(), old.dirs.len()));
        }
        let mut next = Self::default();
        match fs::symlink_metadata(root) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((next, 0)),
            Err(e) => return Err(e.into()),
            Ok(meta) => ensure!(meta.is_dir(), "not a real directory: {}", root.display()),
        }
        for item in walkdir::WalkDir::new(root).sort_by_file_name() {
            let item = item?;
            let name = if item.depth() == 0 {
                String::new()
            } else {
                crate::build::relative_name(root, item.path())?
            };
            ensure!(
                name.is_empty() || safe(&name),
                "unsupported or protected path in {}: {name}",
                root.display()
            );
            if item.file_type().is_dir() {
                next.dirs.insert(name, Stamp::directory(item.path()));
            } else {
                ensure!(
                    item.file_type().is_file(),
                    "symlink or unsupported file in {}: {name}",
                    root.display()
                );
                next.files.push(name);
            }
        }
        // A directory listing must correspond to the stamps stored alongside it.
        // Changes in directory entries during enumeration invalidate this attempt.
        for (name, stamp) in &next.dirs {
            if stamp.is_some() {
                ensure!(
                    Stamp::directory(&root.join(name)) == *stamp,
                    "directory changed during discovery: {}",
                    root.join(name).display()
                );
            }
        }
        Ok((next, 0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_passthrough_assets_are_lazy_and_stream_exact_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ordinary.bin");
        let original = vec![42u8; 128 * 1024];
        fs::write(&path, &original).unwrap();
        let (asset, hash, indexed) = discover(&path, "ordinary.bin", None, None, false).unwrap();
        assert!(!indexed);
        assert!(matches!(&asset.source, AssetSource::File(_)));
        let mut written = Vec::new();
        assert_eq!(asset.write_to(&mut written).unwrap(), hash.hash);
        assert_eq!(written, original);
        let inspected = asset.bytes().unwrap();
        assert_eq!(inspected.as_ref(), original);
        let weak = Arc::downgrade(&inspected);
        drop(inspected);
        assert!(
            weak.upgrade().is_none(),
            "file bytes retained by asset plan"
        );
        assert_eq!(asset.bytes().unwrap().as_ref(), original);
        fs::write(&path, vec![43u8; original.len()]).unwrap();
        assert!(asset.bytes().is_err());
        assert!(asset.write_to(io::sink()).is_err());
    }
}
