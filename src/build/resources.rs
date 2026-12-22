//! Per-build CPU and memory budgeting. Filesystem cache is reclaimable; tight
//! container limits and memory used by other processes are considered as well.
use anyhow::{Result, ensure};
use rayon::prelude::*;
use std::{
    fmt, fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use sysinfo::{MemoryRefreshKind, ProcessRefreshKind, ProcessesToUpdate, System};

pub(super) const MIB: u64 = 1024 * 1024;
const UNKNOWN_MEMORY: u64 = 512 * MIB;
// A sync worker has a 2 MiB stack and conservative additional allowance for
// its filesystem operation and Rayon bookkeeping. A small I/O pool can keep
// storage busy while the CPU workers wait at publication's durability barrier.
pub(super) const SYNC_WORKER_STACK: usize = 2 * MIB as usize;
const SYNC_WORKER_MEMORY: u64 = 4 * MIB;
const MAX_SYNC_WORKERS: usize = 8;

/// Resource budget shared by framework phases and application build hooks.
/// The memory limit is an upper bound for scheduling estimates. The operating
/// system and third-party providers can allocate memory independently.
#[derive(Clone)]
pub struct BuildResources {
    workers: usize,
    requested_limit: Option<u64>,
    sampler: Arc<Mutex<Sampler>>,
}

#[derive(Clone, Debug, Default)]
pub struct ResourceUsage {
    pub workers: usize,
    pub memory_limit_bytes: u64,
    pub peak_observed_rss_bytes: u64,
    pub peak_batch_bytes: u64,
}

impl fmt::Debug for BuildResources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BuildResources")
            .field("workers", &self.workers)
            .field("requested_limit", &self.requested_limit)
            .finish_non_exhaustive()
    }
}

impl BuildResources {
    pub(super) fn detect(requested_limit: Option<u64>) -> Result<Self> {
        ensure!(
            requested_limit != Some(0),
            "build memory limit must be positive"
        );
        let mut sampler = Sampler::new();
        let memory = sampler.sample(requested_limit);
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        let configured = std::env::var("RAYON_NUM_THREADS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(cpus);
        let memory_workers = usize::try_from(memory.headroom / (16 * MIB))
            .unwrap_or(usize::MAX)
            .max(1);
        Ok(Self {
            workers: cpus.min(configured).min(memory_workers).max(1),
            requested_limit,
            sampler: Arc::new(Mutex::new(sampler)),
        })
    }

    /// The maximum number of framework Rayon workers scheduled for this build.
    pub fn workers(&self) -> usize {
        self.workers
    }

    /// Effective memory ceiling, including the caller's optional override.
    pub fn memory_limit_bytes(&self) -> u64 {
        self.sample().limit
    }

    /// Estimated additional memory available now, after a safety reserve.
    pub fn available_memory_bytes(&self) -> u64 {
        self.sample().headroom
    }

    /// Reject an estimated allocation that cannot fit the current budget.
    pub fn require_memory(&self, bytes: u64, operation: &str) -> Result<()> {
        self.sample().require(bytes, operation)
    }

    pub(super) fn batch_capacity(&self, bytes: u64, operation: &str) -> Result<usize> {
        self.sample().batch_capacity(bytes, operation)
    }

    /// Admit dedicated blocking I/O workers using the same current headroom
    /// as render and compression batches. One means use the calling worker,
    /// with no extra thread allocation.
    pub(super) fn publication_sync_workers(&self) -> usize {
        let mut sampler = self.sampler.lock().expect("resource sampler lock");
        let memory = sampler.sample(self.requested_limit);
        let workers = memory.sync_workers(self.workers);
        if workers > 1 {
            sampler.peak_batch = sampler.peak_batch.max(workers as u64 * SYNC_WORKER_MEMORY);
        }
        workers
    }

    fn sample(&self) -> Memory {
        self.sampler
            .lock()
            .expect("resource sampler lock")
            .sample(self.requested_limit)
    }

    pub(super) fn usage(&self) -> ResourceUsage {
        let mut sampler = self.sampler.lock().expect("resource sampler lock");
        let memory = sampler.sample(self.requested_limit);
        ResourceUsage {
            workers: self.workers,
            memory_limit_bytes: memory.limit,
            peak_observed_rss_bytes: sampler.peak_rss,
            peak_batch_bytes: sampler.peak_batch,
        }
    }

    /// Admit a bounded wave before running work. No worker waits for a permit
    /// while holding another permit, so nested Rayon operations can finish.
    /// Results retain input order, and cheap work can be grouped into one wave.
    pub(super) fn map<T: Send, U: Send>(
        &self,
        pool: &rayon::ThreadPool,
        jobs: impl IntoIterator<Item = (T, u64)>,
        operation: &str,
        work: impl Fn(T) -> Result<U> + Sync + Send,
    ) -> Result<Vec<U>> {
        let mut jobs = jobs.into_iter().peekable();
        let mut results = Vec::new();
        while jobs.peek().is_some() {
            let memory = self.sample();
            let mut batch = Vec::new();
            let mut reserved = 0u64;
            while let Some((_, bytes)) = jobs.peek() {
                if batch.len() >= self.workers.saturating_mul(64)
                    || reserved.saturating_add(*bytes) > memory.headroom
                {
                    break;
                }
                let (job, bytes) = jobs.next().expect("peeked job");
                reserved = reserved.saturating_add(bytes);
                batch.push(job);
            }
            if batch.is_empty() {
                let (_, bytes) = jobs.peek().expect("pending job");
                memory.require(*bytes, operation)?;
                unreachable!("nonempty affordable batch");
            }
            {
                let mut sampler = self.sampler.lock().expect("resource sampler lock");
                sampler.peak_batch = sampler.peak_batch.max(reserved);
            }
            let completed =
                pool.install(|| batch.into_par_iter().map(&work).collect::<Result<Vec<_>>>())?;
            results.extend(completed);
        }
        Ok(results)
    }
}

struct Memory {
    limit: u64,
    headroom: u64,
}
impl Memory {
    fn sync_workers(&self, cpu_workers: usize) -> usize {
        let desired = cpu_workers.saturating_mul(4).min(MAX_SYNC_WORKERS);
        let affordable = usize::try_from(self.headroom / SYNC_WORKER_MEMORY).unwrap_or(usize::MAX);
        desired.min(affordable).max(1)
    }

    fn batch_capacity(&self, bytes: u64, operation: &str) -> Result<usize> {
        self.require(bytes, operation)?;
        Ok(usize::try_from(self.headroom / bytes.max(1))
            .unwrap_or(usize::MAX)
            .max(1))
    }
    fn require(&self, bytes: u64, operation: &str) -> Result<()> {
        ensure!(
            bytes <= self.headroom,
            "build memory budget: {operation} needs about {} MiB, only {} MiB available ({} MiB limit); free memory or increase the build limit",
            bytes.div_ceil(MIB),
            self.headroom / MIB,
            self.limit / MIB
        );
        Ok(())
    }
}

struct Sampler {
    system: Option<System>,
    groups: Vec<MemoryGroup>,
    peak_rss: u64,
    peak_batch: u64,
}

impl Sampler {
    fn new() -> Self {
        Self {
            system: System::new().ok(),
            groups: memory_groups(),
            peak_rss: 0,
            peak_batch: 0,
        }
    }

    fn sample(&mut self, requested: Option<u64>) -> Memory {
        let (host_total, host_free, rss) = if let Some(system) = &mut self.system {
            system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
            (
                system.total_memory(),
                system.available_memory(),
                process_rss(system),
            )
        } else {
            (0, 0, linux_rss().unwrap_or(0))
        };
        self.peak_rss = self.peak_rss.max(rss);
        let mut limit = if host_total > 0 {
            host_total
        } else {
            UNKNOWN_MEMORY
        };
        let mut free = if host_total > 0 {
            host_free
        } else {
            UNKNOWN_MEMORY.saturating_sub(rss)
        };
        for group in &self.groups {
            if let Some((group_limit, group_free)) = group.headroom() {
                limit = limit.min(group_limit);
                free = free.min(group_free);
            }
        }
        if let Some(requested) = requested {
            limit = limit.min(requested);
        }
        // Keep a safety margin for allocator overhead, resident state and other
        // work. Scale the reserve on small containers and cap it on large hosts.
        let reserve = (limit / 10).clamp(16 * MIB, 256 * MIB).min(limit / 2);
        let headroom = free.min(limit.saturating_sub(rss)).saturating_sub(reserve);
        Memory { limit, headroom }
    }
}

fn linux_rss() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    line.split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

fn process_rss(system: &mut System) -> u64 {
    if let Some(rss) = linux_rss() {
        return rss;
    }
    if let Ok(pid) = sysinfo::get_current_pid() {
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            false,
            ProcessRefreshKind::nothing().with_memory(),
        );
        return system.process(pid).map_or(0, |process| process.memory());
    }
    0
}

#[derive(Debug)]
struct MemoryGroup {
    path: PathBuf,
    v2: bool,
}

impl MemoryGroup {
    fn headroom(&self) -> Option<(u64, u64)> {
        let (limit_file, current_file) = if self.v2 {
            ("memory.max", "memory.current")
        } else {
            ("memory.limit_in_bytes", "memory.usage_in_bytes")
        };
        let limit = read_number(&self.path.join(limit_file))?;
        // cgroup v1 represents unlimited memory as a very large integer.
        if limit >= (1u64 << 60) {
            return None;
        }
        let current = read_number(&self.path.join(current_file))?;
        let stats = fs::read_to_string(self.path.join("memory.stat")).unwrap_or_default();
        let stat = |name: &str| {
            stats
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(' ')?;
                    (key == name)
                        .then(|| value.trim().parse::<u64>().ok())
                        .flatten()
                })
                .unwrap_or(0)
        };
        let reclaimable = if self.v2 {
            stat("inactive_file")
                .saturating_sub(stat("file_dirty"))
                .saturating_sub(stat("file_writeback"))
        } else {
            stat("total_inactive_file")
                .saturating_sub(stat("total_dirty"))
                .saturating_sub(stat("total_writeback"))
        }
        .min(current);
        Some((
            limit,
            limit.saturating_sub(current.saturating_sub(reclaimable)),
        ))
    }
}

fn read_number(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn memory_groups() -> Vec<MemoryGroup> {
    let Ok(cgroups) = fs::read_to_string("/proc/self/cgroup") else {
        return Vec::new();
    };
    let Ok(mounts) = fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    parse_memory_groups(&cgroups, &mounts)
}

fn decode_mount(value: &str) -> PathBuf {
    PathBuf::from(
        value
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\"),
    )
}

fn parse_memory_groups(cgroups: &str, mounts: &str) -> Vec<MemoryGroup> {
    let mut groups = Vec::new();
    for line in cgroups.lines() {
        let mut fields = line.splitn(3, ':');
        let Some(hierarchy) = fields.next() else {
            continue;
        };
        let Some(controllers) = fields.next() else {
            continue;
        };
        let Some(path) = fields.next() else {
            continue;
        };
        let v2 = hierarchy == "0" && controllers.is_empty();
        if !v2
            && !controllers
                .split(',')
                .any(|controller| controller == "memory")
        {
            continue;
        }
        let path = Path::new(path);
        for mount in mounts.lines() {
            let Some((left, right)) = mount.split_once(" - ") else {
                continue;
            };
            let left: Vec<_> = left.split_whitespace().collect();
            let right: Vec<_> = right.split_whitespace().collect();
            if left.len() < 5 || right.len() < 3 {
                continue;
            }
            if (v2 && right[0] != "cgroup2")
                || (!v2 && (right[0] != "cgroup" || !right[2].split(',').any(|c| c == "memory")))
            {
                continue;
            }
            let root = decode_mount(left[3]);
            let mount_point = decode_mount(left[4]);
            // Inside a cgroup namespace paths are relative to the namespace root.
            let Some(relative) = path
                .strip_prefix(&root)
                .ok()
                .or_else(|| path.strip_prefix("/").ok())
            else {
                continue;
            };
            let current = mount_point.join(relative);
            for ancestor in current
                .ancestors()
                .take_while(|p| p.starts_with(&mount_point))
            {
                groups.push(MemoryGroup {
                    path: ancestor.to_owned(),
                    v2,
                });
            }
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_bounds_jobs_and_rejects_single_oversized_work() {
        let resources = BuildResources::detect(Some(512 * MIB)).unwrap();
        assert!(resources.memory_limit_bytes() <= 512 * MIB);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(resources.workers())
            .build()
            .unwrap();
        let result = resources
            .map(&pool, (0..12).map(|n| (n, MIB)), "test work", |n| Ok(n * 2))
            .unwrap();
        assert_eq!(result, (0..12).map(|n| n * 2).collect::<Vec<_>>());
        assert!(
            resources
                .map(
                    &pool,
                    [((), u64::MAX)],
                    "oversized test",
                    |_| -> Result<()> { panic!("work admitted") }
                )
                .is_err()
        );
        assert!(resources.usage().peak_batch_bytes <= resources.memory_limit_bytes());
        // Deterministic constrained headroom, independent of CI host memory.
        let memory = Memory {
            limit: 512 * MIB,
            headroom: 400 * MIB,
        };
        assert_eq!(memory.batch_capacity(260 * MIB, "large job").unwrap(), 1);
        assert_eq!(memory.batch_capacity(64 * MIB, "small jobs").unwrap(), 6);
        assert!(memory.batch_capacity(401 * MIB, "oversized job").is_err());
    }

    #[test]
    fn publication_io_workers_respect_memory_headroom() {
        let workers = |headroom, cpu_workers| {
            Memory {
                limit: 256 * MIB,
                headroom,
            }
            .sync_workers(cpu_workers)
        };
        assert_eq!(workers(0, 2), 1);
        assert_eq!(workers(4 * MIB, 2), 1);
        assert_eq!(workers(8 * MIB, 2), 2);
        assert_eq!(workers(15 * MIB, 2), 3);
        assert_eq!(workers(32 * MIB, 2), 8);
        assert_eq!(workers(256 * MIB, 64), 8);
        assert_eq!(workers(256 * MIB, 1), 4);
    }

    #[test]
    fn nested_cgroup_limits_include_visible_ancestors() {
        let groups = parse_memory_groups(
            "0::/parent/child\n",
            "29 23 0:26 / /sys/fs/cgroup rw - cgroup2 cgroup rw\n",
        );
        assert_eq!(
            groups.iter().map(|g| g.path.as_path()).collect::<Vec<_>>(),
            [
                Path::new("/sys/fs/cgroup/parent/child"),
                Path::new("/sys/fs/cgroup/parent"),
                Path::new("/sys/fs/cgroup")
            ]
        );
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("memory.max"), "1000").unwrap();
        fs::write(temp.path().join("memory.current"), "900").unwrap();
        fs::write(
            temp.path().join("memory.stat"),
            "inactive_file 200\nfile_dirty 30\nfile_writeback 10\n",
        )
        .unwrap();
        assert_eq!(
            MemoryGroup {
                path: temp.path().to_owned(),
                v2: true
            }
            .headroom(),
            Some((1000, 260))
        );
    }
}
