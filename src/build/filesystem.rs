//! Filesystem identity, hashing and atomic artifact helpers.
use super::manifest::Entry;
use crate::{file_index::Stamp, htmx};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs,
    io::{BufReader, BufWriter, ErrorKind, Read, Write},
    path::{Component, Path, PathBuf},
};
use tempfile::NamedTempFile;

pub(crate) fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

// A new renderer implementation or dependency lock must not reuse stale HTML.
pub(crate) fn application_lock(root: &Path) -> Result<String> {
    match fs::read(root.join("Cargo.lock")) {
        Ok(bytes) => Ok(digest(&bytes)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).context("read application Cargo.lock"),
    }
}
// Reuse a capped serialization buffer rather than allocating each large row
// or feeding BLAKE3 thousands of tiny serializer writes.
thread_local! {
    static PLAN_KEY_BUFFER: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}
pub(super) fn hash_json<T: Serialize>(value: &T) -> Result<String> {
    PLAN_KEY_BUFFER.with(|scratch| {
        let mut bytes = scratch.borrow_mut();
        bytes.clear();
        serde_json::to_writer(&mut *bytes, value)?;
        let key = digest(&bytes);
        if bytes.capacity() > 8 * 1024 * 1024 {
            *bytes = Vec::new();
        }
        Ok(key)
    })
}
pub(super) fn engine_revision(root: &Path, revision: Option<&str>) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    for source in include!(concat!(env!("OUT_DIR"), "/renderer_sources.rs")) {
        hasher.update(source);
    }
    hasher.update(tisser_codegen::routing::SOURCE);
    hasher.update(tisser_codegen::guards::SOURCE);
    hasher.update(htmx::SCRIPT);
    hasher.update(include_bytes!("../../Cargo.lock"));
    hasher.update(b"\0application-lock\0");
    hasher.update(application_lock(root)?.as_bytes());
    if let Some(revision) = revision {
        hasher.update(b"\0application-revision\0");
        hasher.update(revision.as_bytes());
    }
    Ok(hasher.finalize().to_hex().to_string())
}

pub(crate) fn safe_relative(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', ':', '\0'])
        && name
            .split('/')
            .all(|s| !s.is_empty() && s != "." && s != "..")
        && Path::new(name)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

pub(crate) fn relative_name(base: &Path, path: &Path) -> Result<String> {
    let name = path
        .strip_prefix(base)?
        .components()
        .map(|c| c.as_os_str().to_str().context("non-UTF-8 filename"))
        .collect::<Result<Vec<_>>>()?
        .join("/");
    ensure!(safe_relative(&name), "unsupported filename: {name}");
    Ok(name)
}

pub(super) fn prune_derived_cache(root: &Path, directory: &str, extensions: &[&str]) -> Result<()> {
    let path = root.join(".next-rust").join(directory);
    if !path.exists() {
        return Ok(());
    }
    ensure_directory(&path, false)?;
    let mut groups = BTreeMap::<String, (u64, std::time::SystemTime, Vec<PathBuf>)>::new();
    for item in fs::read_dir(&path)? {
        let item = item?;
        let metadata = fs::symlink_metadata(item.path())?;
        let Some(name) = item.file_name().into_string().ok() else {
            continue;
        };
        let Some((key, ext)) = name.rsplit_once('.') else {
            continue;
        };
        if !metadata.is_file()
            || key.len() != 64
            || !key.bytes().all(|b| b.is_ascii_hexdigit())
            || !extensions.contains(&ext)
        {
            continue;
        }
        let group = groups
            .entry(key.to_owned())
            .or_insert((0, std::time::UNIX_EPOCH, Vec::new()));
        group.0 = group.0.saturating_add(metadata.len());
        group.1 = group.1.max(metadata.modified()?);
        group.2.push(item.path());
    }
    let mut groups: Vec<_> = groups.into_values().collect();
    groups.sort_by_key(|group| group.1);
    let mut bytes = groups.iter().map(|group| group.0).sum::<u64>();
    let count = groups.len();
    for (index, (size, _, paths)) in groups.into_iter().enumerate() {
        if bytes <= 512 * 1024 * 1024 && count - index <= 4096 {
            break;
        }
        for path in paths {
            fs::remove_file(path)?;
        }
        bytes = bytes.saturating_sub(size);
    }
    Ok(())
}

pub(super) fn reject_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => ensure!(
            !metadata.file_type().is_symlink(),
            "symlink not supported: {}",
            path.display()
        ),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("inspect {}", path.display())),
    }
    Ok(())
}

pub(super) fn ensure_directory(path: &Path, create: bool) -> Result<()> {
    reject_symlink(path)?;
    if create {
        fs::create_dir_all(path)?;
    }
    ensure!(path.is_dir(), "not a directory: {}", path.display());
    Ok(())
}

/// Return a verified current stamp and whether content IO was avoided.
pub(super) fn verify_existing(
    path: &Path,
    entry: &Entry,
    fast: bool,
) -> Result<Option<(Option<Stamp>, bool)>> {
    let before = Stamp::read(path);
    if fast && before.is_some() && before == entry.output_stamp {
        return Ok(Some((before, true)));
    }
    match crate::file_index::digest_file(path) {
        Ok(hash) if hash == entry.output_hash => {
            let after = Stamp::read(path);
            if before == after {
                Ok(Some((after, false)))
            } else {
                Ok(None)
            }
        }
        Ok(_) => Ok(None),
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::NotFound | ErrorKind::IsADirectory | ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e).context("read previous output"),
    }
}
pub(super) fn write_atomic(path: &Path, bytes: &[u8], public: bool) -> Result<()> {
    atomic_write(path, public, |file| {
        file.write_all(bytes)?;
        Ok(())
    })
}
pub(super) fn write_json_atomic(path: &Path, value: &impl Serialize, public: bool) -> Result<()> {
    atomic_write(path, public, |file| {
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        serde_json::to_writer(&mut writer, value)?;
        writer.flush()?;
        Ok(())
    })
}

pub(super) fn write_asset_atomic(
    path: &Path,
    asset: &crate::file_index::AssetData,
    public: bool,
) -> Result<String> {
    atomic_write(path, public, |file| asset.write_to(file))
}
/// Stream one verified input into its compressed spool artifact. Both the input
/// and encoded output are hashed as bytes pass through the respective streams.
pub(super) fn write_compressed_atomic(
    path: &Path,
    source: &Path,
    expected: &str,
    config: &crate::compression::CompressionConfig,
    encoding: &str,
) -> Result<String> {
    struct HashReader<R> {
        inner: R,
        hash: blake3::Hasher,
    }
    impl<R: Read> Read for HashReader<R> {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(bytes)?;
            self.hash.update(&bytes[..n]);
            Ok(n)
        }
    }
    struct HashWriter<W> {
        inner: W,
        hash: blake3::Hasher,
    }
    impl<W: Write> Write for HashWriter<W> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let n = self.inner.write(bytes)?;
            self.hash.update(&bytes[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }
    atomic_write(path, true, |file| {
        let mut reader = HashReader {
            inner: BufReader::new(fs::File::open(source)?),
            hash: blake3::Hasher::new(),
        };
        let mut writer = HashWriter {
            inner: BufWriter::with_capacity(64 * 1024, file),
            hash: blake3::Hasher::new(),
        };
        config.encode_to(&mut reader, &mut writer, encoding)?;
        writer.flush()?;
        ensure!(
            reader.hash.finalize().to_hex().as_str() == expected,
            "output changed during compression: {}",
            source.display()
        );
        Ok(writer.hash.finalize().to_hex().to_string())
    })
}

/// Copy a verified representation with bounded buffering and independent ownership.
pub(super) fn copy_verified_atomic(path: &Path, source: &Path, expected: &str) -> Result<()> {
    atomic_write(path, true, |file| {
        let mut reader = BufReader::new(fs::File::open(source)?);
        let mut hash = blake3::Hasher::new();
        let mut bytes = [0u8; 64 * 1024];
        loop {
            let count = reader.read(&mut bytes)?;
            if count == 0 {
                break;
            }
            hash.update(&bytes[..count]);
            file.write_all(&bytes[..count])?;
        }
        ensure!(
            hash.finalize().to_hex().as_str() == expected,
            "compressed output changed during reuse: {}",
            source.display()
        );
        Ok(())
    })
}

fn atomic_write<T>(
    path: &Path,
    public: bool,
    write: impl FnOnce(&mut NamedTempFile) -> Result<T>,
) -> Result<T> {
    let parent = path.parent().context("output has no parent directory")?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let mut file = NamedTempFile::new_in(parent)?;
    let result = write(&mut file)?;
    #[cfg(unix)]
    if public {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    #[cfg(not(unix))]
    let _ = public;
    file.persist(path)
        .with_context(|| format!("publish {}", path.display()))?;
    Ok(result)
}

pub(super) fn remove_output(dist: &Path, name: &str) -> Result<()> {
    ensure!(safe_relative(name), "invalid old output: {name}");
    let path = dist.join(name);
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) if matches!(e.kind(), ErrorKind::NotADirectory | ErrorKind::IsADirectory) => {
            return Ok(());
        }
        Err(e) => return Err(e).with_context(|| format!("remove old output {name}")),
    }
    let mut parent = path.parent();
    while let Some(dir) = parent.filter(|dir| *dir != dist) {
        match fs::remove_dir(dir) {
            Ok(()) => parent = dir.parent(),
            Err(e) if matches!(e.kind(), ErrorKind::DirectoryNotEmpty | ErrorKind::NotFound) => {
                break;
            }
            Err(e) => {
                return Err(e).with_context(|| format!("remove empty directory {}", dir.display()));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::ser::{Error, SerializeSeq};

    #[test]
    fn streamed_json_is_exact_and_serialization_failure_preserves_the_file() {
        struct Broken;
        impl Serialize for Broken {
            fn serialize<S: serde::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                let mut seq = serializer.serialize_seq(Some(2))?;
                seq.serialize_element(&"x".repeat(128 * 1024))?;
                Err(S::Error::custom("interrupted serialization"))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.json");
        let manifest = serde_json::json!({"entry": ["text", 123], "long": "x".repeat(128 * 1024)});
        write_json_atomic(&path, &manifest, false).unwrap();
        let expected = serde_json::to_vec(&manifest).unwrap();
        assert_eq!(fs::read(&path).unwrap(), expected);
        assert!(write_json_atomic(&path, &Broken, false).is_err());
        assert_eq!(fs::read(&path).unwrap(), expected);
    }
}
