//! The public dist link is the commit point for a complete generation.
//! Its sibling manifest belongs to the same generation and is never served.
use super::{
    BuildResources, MANIFEST_NAME,
    filesystem::{
        ensure_directory, reject_symlink, relative_name, write_atomic, write_json_atomic,
    },
    manifest::{Entry, Manifest},
    resources::SYNC_WORKER_STACK,
};
use crate::file_index::Stamp;
use anyhow::{Context, Result, ensure};
use rayon::prelude::*;
use std::fs::{File, FileTimes};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    time::Instant,
};
use tempfile::TempDir;
use walkdir::WalkDir;

const GENERATIONS: &str = "generations";
const PREVIOUS: &str = "previous";
const LEASE: &str = "lease";

fn generations(root: &Path) -> PathBuf {
    root.join(".next-rust").join(GENERATIONS)
}

pub(super) fn render_spool(cache: &Path) -> Result<TempDir> {
    // The caller holds the site build lock. A prior interrupted evaluation
    // cannot own one of these workspaces anymore.
    for item in fs::read_dir(cache)? {
        let item = item?;
        if item.file_type()?.is_dir()
            && item.file_name().to_str().is_some_and(|name| {
                name.strip_prefix("render-").is_some_and(|suffix| {
                    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
                })
            })
        {
            fs::remove_dir_all(item.path())?;
        }
    }
    Ok(tempfile::Builder::new()
        .prefix("render-")
        .tempdir_in(cache)?)
}

pub(super) fn generation_name(name: &str) -> bool {
    name.strip_prefix("gen-").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// Resolve only framework-owned dist links. Arbitrary output symlinks remain
/// invalid, including links into a generation through a symlinked parent.
pub(crate) fn resolve_output(output: &Path) -> Result<PathBuf> {
    let metadata = match fs::symlink_metadata(output) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(output.to_owned()),
        Err(e) => return Err(e.into()),
    };
    if !metadata.file_type().is_symlink() {
        ensure!(
            metadata.is_dir(),
            "not an output directory: {}",
            output.display()
        );
        return Ok(output.to_owned());
    }
    let root = output.parent().context("output has no site root")?;
    let target = fs::read_link(output)?;
    let mut components = target.components();
    ensure!(
        output.file_name().is_some_and(|name| name == "dist")
            && components.next() == Some(Component::Normal(".next-rust".as_ref()))
            && components.next() == Some(Component::Normal(GENERATIONS.as_ref())),
        "unrecognized output symlink: {}",
        output.display()
    );
    let Some(Component::Normal(name)) = components.next() else {
        anyhow::bail!("invalid publication generation");
    };
    ensure!(
        name.to_str().is_some_and(generation_name)
            && components.next() == Some(Component::Normal("dist".as_ref()))
            && components.next().is_none(),
        "invalid publication generation"
    );
    ensure_directory(&root.join(".next-rust"), false)?;
    ensure_directory(&generations(root), false)?;
    ensure_directory(&generations(root).join(name), false)?;
    let resolved = root.join(target);
    ensure_directory(&resolved, false)?;
    Ok(resolved)
}

fn generation_dir(output: &Path) -> Option<&Path> {
    let parent = output.parent()?;
    (output.file_name()? == "dist"
        && parent.file_name()?.to_str().is_some_and(generation_name)
        && parent.parent()?.file_name()? == GENERATIONS
        && parent.parent()?.parent()?.file_name()? == ".next-rust")
        .then_some(parent)
}

// Protected artifacts are siblings of public dist, never children of it.
pub(super) fn private_output(output: &Path) -> Option<PathBuf> {
    generation_dir(output).map(|generation| generation.join("private"))
}

pub(super) fn manifest_path(root: &Path, output: &Path) -> Result<Option<PathBuf>> {
    let path = if let Some(generation) = generation_dir(output) {
        let path = generation.join(MANIFEST_NAME);
        ensure!(
            path.is_file(),
            "active publication has no manifest; restore the previous complete generation"
        );
        path
    } else {
        let legacy = root.join(".next-rust").join(MANIFEST_NAME);
        if fs::symlink_metadata(&legacy).is_ok_and(|m| m.file_type().is_symlink()) {
            ensure!(
                fs::read_link(&legacy)? == Path::new("../dist/../manifest.json"),
                "unrecognized manifest symlink"
            );
            return Ok(None);
        }
        legacy
    };
    reject_symlink(&path)?;
    Ok(path.is_file().then_some(path))
}

pub(super) fn load_manifest(root: &Path, output: &Path) -> Result<Manifest> {
    match manifest_path(root, output)? {
        Some(path) => Manifest::load(&path),
        None => Ok(Manifest::empty()),
    }
}

/// Pin a generation while a native HTTP request is using its files.
pub(crate) fn lease(output: &Path) -> Result<Option<File>> {
    let Some(directory) = generation_dir(output) else {
        return Ok(None);
    };
    let path = directory.join(LEASE);
    reject_symlink(&path)?;
    let file = File::open(path)?;
    file.lock_shared()?;
    ensure!(output.is_dir(), "publication was retired");
    Ok(Some(file))
}

/// A concurrent build may retire a generation after reading dist's link but
/// before opening its lease. Resolve the current publication again on failure.
pub(crate) fn pin_output(public: &Path) -> Result<(PathBuf, Option<File>)> {
    let acquire = || {
        let output = resolve_output(public)?;
        let lease = lease(&output)?;
        Ok((output, lease))
    };
    acquire().or_else(|_| acquire()).or_else(|_| acquire())
}

fn new_generation(root: &Path) -> Result<TempDir> {
    let base = generations(root);
    ensure_directory(&base, true)?;
    let generation = tempfile::Builder::new().prefix("gen-").tempdir_in(base)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(generation.path(), fs::Permissions::from_mode(0o755))?;
    }
    File::create(generation.path().join(LEASE))?;
    Ok(generation)
}

pub(super) struct Stage {
    directory: TempDir,
    output: PathBuf,
    verified_copies: BTreeMap<String, Stamp>,
    snapshot_changes: Option<SnapshotChanges>,
}

struct SnapshotChanges {
    files: BTreeSet<PathBuf>,
    directories: BTreeSet<PathBuf>,
}

impl SnapshotChanges {
    fn new(output: &Path, replaced: &BTreeSet<&str>) -> Self {
        let files: BTreeSet<_> = replaced.iter().map(|name| output.join(name)).collect();
        let mut directories = BTreeSet::from([output.to_owned()]);
        for file in &files {
            directories.extend(
                file.ancestors()
                    .skip(1)
                    .take_while(|path| *path != output)
                    .map(Path::to_owned),
            );
        }
        Self { files, directories }
    }
}

#[cfg(target_os = "linux")]
fn btrfs_subvolume(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && meta.ino() == 256)
        && rustix::fs::statfs(path).is_ok_and(|stat| stat.f_type as u64 == 0x9123683e)
}

// A Btrfs snapshot does not recursively snapshot nested subvolumes or mount
// points. Use the portable file copy for these inventories.
#[cfg(target_os = "linux")]
fn snapshot_inventory(path: &Path) -> Result<bool> {
    use rustix::fs::{AtFlags, CWD, StatxFlags, statx};
    use std::os::unix::fs::MetadataExt;
    let mount = |path: &Path| {
        statx(CWD, path, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::MNT_ID)
            .ok()
            .filter(|stat| stat.stx_mask & StatxFlags::MNT_ID.bits() != 0)
            .map(|stat| stat.stx_mnt_id)
    };
    let Some(mount_id) = mount(path) else {
        return Ok(false);
    };
    let device = fs::metadata(path)?.dev();
    for item in WalkDir::new(path).min_depth(1) {
        let item = item?;
        let meta = fs::symlink_metadata(item.path())?;
        ensure!(meta.is_file() || meta.is_dir(), "invalid output file type");
        if meta.dev() != device
            || mount(item.path()) != Some(mount_id)
            || (meta.is_dir() && matches!(meta.ino(), 2 | 256))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(target_os = "linux")]
fn prepare_snapshot(previous: &Path, output: &Path) -> Result<bool> {
    use std::process::Command;
    let parent = output.parent().context("generation parent")?;
    if !rustix::fs::statfs(parent).is_ok_and(|stat| stat.f_type as u64 == 0x9123683e) {
        return Ok(false);
    }
    let snapshot = generation_dir(previous).is_some()
        && btrfs_subvolume(previous)
        && snapshot_inventory(previous)?;
    let mut command = Command::new("btrfs");
    command.arg("subvolume");
    if snapshot {
        command.arg("snapshot").arg(previous).arg(output);
    } else {
        command.arg("create").arg(output);
    }
    match command.output() {
        Ok(result) if result.status.success() => {
            ensure!(
                btrfs_subvolume(output),
                "expected Btrfs generation subvolume"
            );
            if snapshot && !snapshot_inventory(output)? {
                fs::remove_dir_all(output)?;
                return Ok(false);
            }
            Ok(snapshot)
        }
        result => {
            tracing::debug!(?result, "native generation snapshot unavailable");
            // A failed command may have created a partial destination.
            if output.exists() {
                fs::remove_dir_all(output)?;
            }
            Ok(false)
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn prepare_snapshot(_previous: &Path, _output: &Path) -> Result<bool> {
    Ok(false)
}

impl Stage {
    pub(super) fn new(
        root: &Path,
        previous: &Path,
        replaced: &BTreeSet<&str>,
        verified: Option<&BTreeMap<String, Entry>>,
        snapshots: bool,
    ) -> Result<Self> {
        let directory = new_generation(root)?;
        let output = directory.path().join("dist");
        let snapshot = snapshots && prepare_snapshot(previous, &output)?;
        #[cfg(target_os = "linux")]
        if snapshot {
            let mut verified_copies = BTreeMap::new();
            for item in WalkDir::new(&output).min_depth(1) {
                let item = item?;
                if !item.file_type().is_file() {
                    continue;
                }
                let name = relative_name(&output, item.path())?;
                if replaced.contains(name.as_str()) {
                    fs::remove_file(item.path())?;
                } else if let Some(expected) = verified
                    .and_then(|entries| entries.get(&name))
                    .and_then(|entry| entry.output_stamp)
                    && let Some(stamp) = Stamp::read(item.path())
                    && expected.matches_snapshot(stamp)
                {
                    verified_copies.insert(name, stamp);
                }
            }
            return Ok(Self {
                directory,
                snapshot_changes: Some(SnapshotChanges::new(&output, replaced)),
                output,
                verified_copies,
            });
        }
        #[cfg(not(target_os = "linux"))]
        let _ = snapshot;
        if !output.exists() {
            fs::create_dir(&output)?;
        }
        let mut reused = Vec::new();
        // Finish creating the directory tree before copying independent files.
        for item in WalkDir::new(previous).min_depth(1) {
            let item = item?;
            let name = relative_name(previous, item.path())?;
            if item.file_type().is_dir() {
                fs::create_dir(output.join(&name))?;
            } else {
                ensure!(item.file_type().is_file(), "invalid output file type");
                if !replaced.contains(name.as_str()) {
                    reused.push((name, item.into_path()));
                }
            }
        }
        // Only reuse a verified digest when the source stamp is unchanged
        // across the copy. Individual files in the two generations are separate.
        let verified_copies = reused
            .into_par_iter()
            .map(|(name, source)| -> Result<_> {
                let target = output.join(&name);
                let expected = verified
                    .and_then(|entries| entries.get(&name))
                    .and_then(|entry| entry.output_stamp);
                let before = expected.filter(|stamp| Stamp::read(&source) == Some(*stamp));
                let copied = copy_file(&source, &target)?;
                let stamp = before
                    .filter(|stamp| copied == stamp.size && Stamp::read(&source) == Some(*stamp))
                    .and_then(|_| Stamp::read(&target).filter(|stamp| stamp.size == copied));
                Ok(stamp.map(|stamp| (name, stamp)))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();
        Ok(Self {
            directory,
            output,
            verified_copies,
            snapshot_changes: None,
        })
    }

    pub(super) fn used_snapshot(&self) -> bool {
        self.snapshot_changes.is_some()
    }

    pub(super) fn output(&self) -> &Path {
        &self.output
    }

    pub(super) fn create_private_output(&self) -> Result<PathBuf> {
        let path = self.directory.path().join("private");
        fs::create_dir(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        }
        Ok(path)
    }

    pub(super) fn verified_copy(&self, path: &str) -> Option<Stamp> {
        self.verified_copies
            .get(path)
            .copied()
            .filter(|stamp| Stamp::read(&self.output.join(path)) == Some(*stamp))
    }

    /// Serialize all private build state before the single public switch.
    pub(super) fn commit(
        self,
        root: &Path,
        old_output: &Path,
        old: Manifest,
        next: &Manifest,
        timings: &mut super::reports::PublicationTimings,
        resources: &BuildResources,
    ) -> Result<PathBuf> {
        let started = Instant::now();
        let old_empty = old.entries.is_empty();
        let public = root.join("dist");
        let target = self.output.strip_prefix(root)?;
        let legacy = if generation_dir(old_output).is_none() {
            // Migrate an ordinary dist directory by atomically exchanging it
            // with the new link, preserving the original as the previous generation.
            let previous = new_generation(root)?;
            write_json_atomic(&previous.path().join(MANIFEST_NAME), &old, false)?;
            Some(previous)
        } else {
            None
        };
        // The previous managed generation already owns its manifest. Retire
        // the in-memory old entries before serializing the new generation.
        drop(old);
        write_json_atomic(&self.directory.path().join(MANIFEST_NAME), next, false)?;
        let previous = legacy
            .as_ref()
            .map(TempDir::path)
            .or_else(|| generation_dir(old_output))
            .context("previous generation")?;
        write_atomic(
            &self.directory.path().join(PREVIOUS),
            previous
                .file_name()
                .context("generation name")?
                .as_encoded_bytes(),
            false,
        )?;
        timings.manifest = started.elapsed();
        let started = Instant::now();
        let workers = resources.publication_sync_workers();
        // Fsync waits for storage, so a dedicated bounded pool can overlap
        // I/O independently of the render CPU pool. If the system cannot
        // allocate those threads, finish serially on the current worker.
        let sync_pool = (workers > 1)
            .then(|| {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(workers)
                    .stack_size(SYNC_WORKER_STACK)
                    .thread_name(|index| format!("tisser-sync-{index}"))
                    .build()
                    .ok()
            })
            .flatten();
        timings.sync_workers = sync_pool
            .as_ref()
            .map_or(1, |pool| pool.current_num_threads());
        sync_generation_filtered(
            self.directory.path(),
            sync_pool.as_ref(),
            self.snapshot_changes
                .as_ref()
                .map(|changes| (self.output.as_path(), changes)),
            sync_file,
            sync_directory,
        )?;
        if let Some(previous) = &legacy {
            sync_generation(previous.path(), sync_pool.as_ref())?;
        }
        sync_directory(&generations(root))?;
        drop(sync_pool);
        timings.sync = started.elapsed();
        if let Some(previous) = &legacy {
            let link = previous.path().join("dist");
            if old_empty && fs::read_dir(&public)?.next().is_none() {
                // An empty first-build directory has no published site to
                // exchange. This path also permits fresh builds on filesystems
                // that support link replacement but not directory exchange.
                fs::create_dir(&link)?;
                let publish_link = self.directory.path().join("publish-link");
                directory_link(target, &publish_link)?;
                fs::remove_dir(&public)?;
                if let Err(error) = fs::rename(&publish_link, &public) {
                    fs::create_dir(&public)?;
                    return Err(error).context("publish first generation");
                }
            } else {
                directory_link(target, &link)?;
                exchange(&link, &public)?;
            }
        } else {
            let link = self.directory.path().join("publish-link");
            directory_link(target, &link)?;
            fs::rename(&link, &public).context("atomically publish dist")?;
        }
        // No fallible operation between switching the public link and keeping
        // the directories it references.
        let _ = self.directory.keep();
        if let Some(previous) = legacy {
            let _ = previous.keep();
        }
        Ok(self.output)
    }
}

/// Flush only this generation before making it reachable through dist.
fn sync_generation(directory: &Path, pool: Option<&rayon::ThreadPool>) -> Result<()> {
    sync_generation_filtered(directory, pool, None, sync_file, sync_directory)
}

// A successful BTRFS_IOC_SNAP_CREATE_V2 commits the snapshot transaction.
// Inherited files are durable; only modified paths and their parents must
// join the ordinary generation metadata at the final durability barrier.
fn current_kind(path: &Path) -> Result<Option<fs::FileType>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.is_dir() || meta.is_file(),
                "invalid staged output type"
            );
            Ok(Some(meta.file_type()))
        }
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

fn sync_file(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

fn sync_generation_filtered(
    directory: &Path,
    pool: Option<&rayon::ThreadPool>,
    snapshot: Option<(&Path, &SnapshotChanges)>,
    file_sync: impl Fn(&Path) -> Result<()> + Sync,
    directory_sync: impl Fn(&Path) -> Result<()> + Sync,
) -> Result<()> {
    let excluded = snapshot.map(|(output, _)| output);
    let changes = snapshot.map(|(_, changes)| changes);
    let depth_of = |path: &Path| path.components().count() - directory.components().count();
    let mut deepest = changes
        .into_iter()
        .flat_map(|changes| &changes.directories)
        .map(|path| depth_of(path))
        .max()
        .unwrap_or(0);
    let dirty_files = changes
        .into_iter()
        .flat_map(|changes| &changes.files)
        .filter_map(|path| match current_kind(path) {
            Ok(Some(kind)) if kind.is_file() => Some(Ok(path.clone())),
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        });
    // Stream paths directly to the workers. par_bridge does not pre-buffer
    // the iterator, so each worker owns at most one outstanding file sync.
    let files = WalkDir::new(directory)
        .into_iter()
        .filter_entry(|item| Some(item.path()) != excluded)
        .filter_map(|item| match item {
            Ok(item) if item.file_type().is_file() => Some(Ok(item.into_path())),
            Ok(item) if item.file_type().is_dir() => {
                deepest = deepest.max(item.depth());
                None
            }
            Ok(_) => None,
            Err(error) => Some(Err(error.into())),
        });
    sync_paths(dirty_files.chain(files), pool, &file_sync)?;
    // No directory flush starts before all file flushes complete. Independent
    // siblings can run concurrently, but every child depth must finish before
    // its parents. Rewalk by depth so even directory paths are streamed rather
    // than retained in a generation-sized queue.
    for depth in (0..=deepest).rev() {
        let dirty_dirs = changes
            .into_iter()
            .flat_map(|changes| &changes.directories)
            .filter(|path| depth_of(path) == depth)
            .filter_map(|path| match current_kind(path) {
                Ok(Some(kind)) if kind.is_dir() => Some(Ok(path.clone())),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            });
        let directories = WalkDir::new(directory)
            .max_depth(depth)
            .into_iter()
            .filter_entry(|item| Some(item.path()) != excluded)
            .filter_map(|item| match item {
                Ok(item) if item.depth() == depth && item.file_type().is_dir() => {
                    Some(Ok(item.into_path()))
                }
                Ok(_) => None,
                Err(error) => Some(Err(error.into())),
            });
        sync_paths(dirty_dirs.chain(directories), pool, &directory_sync)?;
    }
    Ok(())
}

fn sync_paths(
    mut paths: impl Iterator<Item = Result<PathBuf>> + Send,
    pool: Option<&rayon::ThreadPool>,
    synchronize: impl Fn(&Path) -> Result<()> + Sync,
) -> Result<()> {
    let operation = |path: Result<PathBuf>| {
        let path = path?;
        synchronize(&path).with_context(|| format!("sync {}", path.display()))
    };
    if let Some(pool) = pool {
        pool.install(|| paths.par_bridge().try_for_each(operation))
    } else {
        paths.try_for_each(operation)
    }
}

#[cfg(unix)]
pub(super) fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn sync_directory(_path: &Path) -> Result<()> {
    Ok(())
}

pub(super) fn stage_file(source: &Path, target: &Path) -> Result<()> {
    match fs::rename(source, target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::CrossesDevices => {
            copy_file(source, target)?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn copy_file(source: &Path, target: &Path) -> Result<u64> {
    let metadata = fs::symlink_metadata(source)?;
    ensure!(
        metadata.is_file(),
        "not an ordinary output: {}",
        source.display()
    );
    #[cfg(all(
        target_os = "linux",
        not(any(target_arch = "sparc", target_arch = "sparc64"))
    ))]
    if let Some(copied) = reflink(source, target, &metadata)? {
        return Ok(copied);
    }
    let copied = fs::copy(source, target)?;
    File::open(target)?.set_times(FileTimes::new().set_modified(metadata.modified()?))?;
    Ok(copied)
}

#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "sparc", target_arch = "sparc64"))
))]
fn reflink(source: &Path, target: &Path, metadata: &fs::Metadata) -> Result<Option<u64>> {
    use rustix::{fs::ioctl_ficlone, io::Errno};
    let input = File::open(source)?;
    let output = File::create_new(target)?;
    match ioctl_ficlone(&output, &input) {
        Ok(()) => {
            output.set_permissions(metadata.permissions())?;
            output.set_times(FileTimes::new().set_modified(metadata.modified()?))?;
            Ok(Some(output.metadata()?.len()))
        }
        Err(Errno::OPNOTSUPP | Errno::XDEV | Errno::NOTTY | Errno::INVAL | Errno::NOSYS) => {
            drop(output);
            fs::remove_file(target)?;
            Ok(None)
        }
        Err(error) => Err(error).context("clone reused output"),
    }
}

#[cfg(unix)]
fn directory_link(target: &Path, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link)?;
    Ok(())
}
#[cfg(windows)]
fn directory_link(target: &Path, link: &Path) -> Result<()> {
    std::os::windows::fs::symlink_dir(target, link)?;
    Ok(())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn exchange(left: &Path, right: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, left, CWD, right, RenameFlags::EXCHANGE)
        .context("filesystem does not support atomic dist directory exchange")
}
#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn exchange(_left: &Path, _right: &Path) -> Result<()> {
    anyhow::bail!("atomic migration of an existing dist directory is unsupported on this platform")
}

/// Keep the old public manifest location for existing tooling. The generation
/// manifest is authoritative even if the process stopped before creating this link.
pub(super) fn maintain(root: &Path, active: &Path) -> Result<()> {
    let Some(directory) = generation_dir(active) else {
        return Ok(());
    };
    let alias = root.join(".next-rust").join(MANIFEST_NAME);
    let target = Path::new("../dist/../manifest.json");
    if fs::read_link(&alias).ok().as_deref() != Some(target) {
        reject_symlink(&alias)?;
        let temporary = tempfile::tempdir_in(root.join(".next-rust"))?;
        let link = temporary.path().join(MANIFEST_NAME);
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, &link)?;
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(target, &link)?;
        fs::rename(link, alias)?;
    }
    let previous = fs::read_to_string(directory.join(PREVIOUS))?;
    ensure!(generation_name(&previous), "invalid previous generation");
    // Persist the rename before reclaiming anything from older publications.
    sync_directory(directory)?;
    sync_directory(&generations(root).join(&previous))?;
    sync_directory(root)?;
    sync_directory(&root.join(".next-rust"))?;
    for item in fs::read_dir(generations(root))? {
        let item = item?;
        let path = item.path();
        let name = item.file_name();
        if path == directory
            || name == previous.as_str()
            || !item.file_type()?.is_dir()
            || !name.to_str().is_some_and(generation_name)
        {
            continue;
        }
        let lock = path.join(LEASE);
        reject_symlink(&lock)?;
        // A crashed stage has no readers. A serving generation remains
        // available until every request has released its shared lease.
        if let Ok(file) = File::open(lock)
            && file.try_lock().is_ok()
        {
            fs::remove_dir_all(path)?;
        } else if fs::read_dir(&path)?.next().is_none() {
            fs::remove_dir(path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod sync_tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn snapshot_sync_flushes_only_modified_paths_and_generation_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dist = root.join("dist");
        for path in ["dist/changed", "dist/removed", "dist/stable", "private"] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        for path in [
            "dist/changed/new",
            "dist/stable/inherited",
            "private/secret",
            "manifest.json",
            "lease",
        ] {
            fs::write(root.join(path), "content").unwrap();
        }
        let changes = SnapshotChanges::new(&dist, &BTreeSet::from(["changed/new", "removed/old"]));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let events = Mutex::new(Vec::new());
        let record = |path: &Path, directory| {
            events
                .lock()
                .unwrap()
                .push((directory, path.strip_prefix(root).unwrap().to_owned()));
            Ok(())
        };
        sync_generation_filtered(
            root,
            Some(&pool),
            Some((&dist, &changes)),
            |path| record(path, false),
            |path| record(path, true),
        )
        .unwrap();
        let events = events.into_inner().unwrap();
        let files: BTreeSet<_> = events
            .iter()
            .filter(|(dir, _)| !dir)
            .map(|(_, path)| path.as_path())
            .collect();
        assert_eq!(
            files,
            BTreeSet::from([
                Path::new("dist/changed/new"),
                Path::new("private/secret"),
                Path::new("manifest.json"),
                Path::new("lease")
            ])
        );
        let dirs: BTreeSet<_> = events
            .iter()
            .filter(|(dir, _)| *dir)
            .map(|(_, path)| path.as_path())
            .collect();
        assert_eq!(
            dirs,
            BTreeSet::from([
                Path::new("dist/changed"),
                Path::new("dist/removed"),
                Path::new("dist"),
                Path::new("private"),
                Path::new("")
            ])
        );
        assert!(events[..files.len()].iter().all(|(dir, _)| !dir));
        assert_eq!(events.last().unwrap(), &(true, PathBuf::new()));
        let failed = sync_generation_filtered(
            root,
            Some(&pool),
            Some((&dist, &changes)),
            |path| {
                if path == dist.join("changed/new") {
                    anyhow::bail!("selective file failure")
                } else {
                    Ok(())
                }
            },
            |_| panic!("directory sync after failed snapshot file sync"),
        );
        assert!(format!("{:#}", failed.unwrap_err()).contains("selective file failure"));
        let failed = sync_generation_filtered(
            root,
            Some(&pool),
            Some((&dist, &changes)),
            |_| Ok(()),
            |path| {
                if path == dist.join("removed") {
                    anyhow::bail!("selective directory failure")
                } else if path == root || path == dist {
                    panic!("parent sync after failed snapshot directory sync")
                } else {
                    Ok(())
                }
            },
        );
        assert!(format!("{:#}", failed.unwrap_err()).contains("selective directory failure"));
    }

    #[test]
    fn all_files_finish_before_bottom_up_directory_sync_and_errors_stop_publication() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir(root.join("c")).unwrap();
        for path in ["a/b/one", "a/two", "c/three", "four"] {
            fs::write(root.join(path), "content").unwrap();
        }
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        for selected in [None, Some(&pool)] {
            let events = Mutex::new(Vec::new());
            let record = |path: &Path, is_directory: bool| {
                events.lock().unwrap().push((is_directory, path.to_owned()));
                Ok(())
            };
            sync_generation_filtered(
                root,
                selected,
                None,
                |path| record(path, false),
                |path| record(path, true),
            )
            .unwrap();
            let events = events.into_inner().unwrap();
            assert_eq!(events.iter().filter(|(dir, _)| !dir).count(), 4);
            assert_eq!(events.iter().filter(|(dir, _)| *dir).count(), 4);
            assert!(events[..4].iter().all(|(dir, _)| !dir));
            let depth: Vec<_> = events[4..]
                .iter()
                .map(|(_, path)| path.strip_prefix(root).unwrap().components().count())
                .collect();
            assert!(depth.windows(2).all(|pair| pair[0] >= pair[1]));
            assert_eq!(events.last().unwrap(), &(true, root.to_owned()));
            let failure = sync_generation_filtered(
                root,
                selected,
                None,
                |_| anyhow::bail!("injected file sync failure"),
                |_| panic!("directory synced after failed file flush"),
            );
            assert!(format!("{:#}", failure.unwrap_err()).contains("injected file sync failure"));
            let failure = sync_generation_filtered(
                root,
                selected,
                None,
                |_| Ok(()),
                |path| {
                    if path == root.join("a/b") {
                        anyhow::bail!("injected directory sync failure");
                    }
                    panic!("shallower directory synced after failed child flush")
                },
            );
            assert!(
                format!("{:#}", failure.unwrap_err()).contains("injected directory sync failure")
            );
        }
        sync_generation(root, Some(&pool)).unwrap();
    }
}
