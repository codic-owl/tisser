//! Public build reports, options and lifecycle context.
use super::manifest::Kind;
use std::{collections::BTreeMap, path::PathBuf, time::Duration};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BuildMode {
    #[default]
    Incremental,
    Full,
}

/// Build controls shared by the library and the CLI.
#[derive(Clone, Copy, Debug)]
pub struct BuildOptions {
    pub mode: BuildMode,
    pub check: bool,
    pub test_render: bool,
    pub publish: bool,
}
impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            mode: BuildMode::Incremental,
            check: true,
            test_render: false,
            publish: true,
        }
    }
}
impl From<BuildMode> for BuildOptions {
    fn from(mode: BuildMode) -> Self {
        Self {
            mode,
            ..Self::default()
        }
    }
}

/// Canonical paths and mode for an individual build lifecycle.
#[derive(Clone, Debug)]
pub struct BuildContext {
    pub root: PathBuf,
    pub output_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub mode: BuildMode,
    pub options: BuildOptions,
    pub resources: super::BuildResources,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub built: usize,
    pub reused: usize,
    pub removed: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RebuildReason {
    NewOutput,
    ChangedInput,
    ChangedDependency,
    MissingOrModifiedOutput,
    FullBuild,
}
impl RebuildReason {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::NewOutput => "new output",
            Self::ChangedInput => "input or route data changed",
            Self::ChangedDependency => "dependency or settings changed",
            Self::MissingOrModifiedOutput => "missing or modified output",
            Self::FullBuild => "full build",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct BuildTimings {
    pub prepare: Duration,
    pub render: Duration,
    pub publish: Duration,
    pub images: Duration,
    pub pages: Duration,
    pub checks: Duration,
    pub link_pages_validated: usize,
    pub compression: Duration,
    pub compression_encoded: usize,
    pub compression_shared: usize,
}

#[derive(Clone, Debug, Default)]
pub struct PublicationTimings {
    pub snapshot: bool,
    pub stage: Duration,
    pub verify: Duration,
    pub manifest: Duration,
    pub sync: Duration,
    pub sync_workers: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CollectionCounts {
    pub indexed: usize,
    pub loaded: usize,
    pub reused: usize,
    pub index_queries: usize,
    pub load_batches: usize,
    pub retries: usize,
}

#[derive(Clone, Debug, Default)]
pub struct BuildReport {
    pub pages: Counts,
    pub fragments: Counts,
    pub private_pages: Counts,
    pub private_fragments: Counts,
    pub assets: Counts,
    pub images: Counts,
    pub versioned_assets: Counts,
    pub retained_assets: usize,
    pub indexed_assets: usize,
    pub indexed_outputs: usize,
    pub indexed_directories: usize,
    pub generated: Counts,
    pub compressed: Counts,
    pub javascript_compiled: bool,
    pub css_compiled: usize,
    pub deferred_images: usize,
    pub runtime_images_removed: usize,
    pub elapsed: Duration,
    pub timings: BuildTimings,
    pub resources: super::ResourceUsage,
    pub template_loads: usize,
    pub publication: Option<PublicationTimings>,
    pub rebuild_reasons: BTreeMap<RebuildReason, usize>,
    pub collections: CollectionCounts,
    pub checked_pages: usize,
    pub test_rendered: usize,
    pub validation_only: bool,
    pub warnings: Vec<String>,
}

/// An after-build callback failed after the build was already published.
/// Inspect the successful build report with `anyhow::Error::downcast_ref`.
#[derive(Debug)]
pub struct PublishedBuildError {
    pub report: BuildReport,
    pub hook_index: usize,
    pub error: anyhow::Error,
}
impl std::fmt::Display for PublishedBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "after_build hook {} failed (build already published): {}",
            self.hook_index, self.error
        )
    }
}
impl std::error::Error for PublishedBuildError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}

impl BuildReport {
    pub(super) fn counts(&mut self, kind: Kind) -> &mut Counts {
        match kind {
            Kind::Page => &mut self.pages,
            Kind::Fragment => &mut self.fragments,
            Kind::Asset => &mut self.assets,
            Kind::Image => &mut self.images,
            Kind::Versioned => &mut self.versioned_assets,
            Kind::Generated | Kind::NotFound | Kind::Json => &mut self.generated,
            Kind::Compressed => &mut self.compressed,
        }
    }
}

impl std::fmt::Display for BuildReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (label, counts) in [
            ("Pages", &self.pages),
            ("Fragments", &self.fragments),
            ("Private pages", &self.private_pages),
            ("Private fragments", &self.private_fragments),
            ("Assets", &self.assets),
            ("Images", &self.images),
            ("Versioned", &self.versioned_assets),
            ("Generated", &self.generated),
            ("Compressed", &self.compressed),
        ] {
            if counts.built + counts.reused + counts.removed > 0 {
                writeln!(
                    f,
                    "{label:<10} {} built, {} reused, {} removed",
                    counts.built, counts.reused, counts.removed
                )?;
            }
        }
        if self.deferred_images > 0 || self.runtime_images_removed > 0 {
            writeln!(
                f,
                "Image runtime {} deferred, {} obsolete cached variants removed",
                self.deferred_images, self.runtime_images_removed
            )?;
        }
        if self.javascript_compiled {
            writeln!(f, "JavaScript compiled (native)")?;
        }
        if self.css_compiled > 0 {
            writeln!(
                f,
                "CSS        {} entries compiled (native)",
                self.css_compiled
            )?;
        }
        if self.retained_assets > 0 {
            writeln!(f, "Retained {} old immutable assets", self.retained_assets)?;
        }
        if self.indexed_assets + self.indexed_outputs + self.indexed_directories > 0 {
            writeln!(
                f,
                "Index      {} input assets, {} outputs, {} directory listings reused by file identity",
                self.indexed_assets, self.indexed_outputs, self.indexed_directories
            )?;
        }
        if self.checked_pages > 0 {
            writeln!(f, "Check      {} HTML documents", self.checked_pages)?;
        }
        if self.test_rendered > 0 {
            writeln!(
                f,
                "Test       {} request-time fixtures rendered",
                self.test_rendered
            )?;
        }
        if self.validation_only {
            writeln!(f, "Validation only (no publication)")?;
        }
        for warning in &self.warnings {
            writeln!(f, "Warning: {warning}")?;
        }
        if !self.rebuild_reasons.is_empty() {
            write!(f, "Rebuilt    ")?;
            for (index, (reason, count)) in self.rebuild_reasons.iter().enumerate() {
                if index > 0 {
                    write!(f, ", ")?;
                }
                write!(f, "{} ({count})", reason.label())?;
            }
            writeln!(f)?;
        }
        if self.collections.index_queries > 0 {
            writeln!(
                f,
                "Data       {} indexed, {} loaded, {} reused ({} index queries, {} batches, {} retries)",
                self.collections.indexed,
                self.collections.loaded,
                self.collections.reused,
                self.collections.index_queries,
                self.collections.load_batches,
                self.collections.retries
            )?;
        }
        if self.resources.workers > 0 {
            writeln!(
                f,
                "Resources  {} workers, {} MiB memory limit, {} MiB observed peak RSS",
                self.resources.workers,
                self.resources.memory_limit_bytes / (1024 * 1024),
                self.resources.peak_observed_rss_bytes / (1024 * 1024)
            )?;
            writeln!(
                f,
                "Render     images {:.2?}, pages {:.2?} ({} template loads), checks/artifacts {:.2?} ({} revalidated), compression {:.2?} ({} encoded, {} shared)",
                self.timings.images,
                self.timings.pages,
                self.template_loads,
                self.timings.checks,
                self.timings.link_pages_validated,
                self.timings.compression,
                self.timings.compression_encoded,
                self.timings.compression_shared
            )?;
        }
        if let Some(timing) = &self.publication {
            writeln!(
                f,
                "Publication staging {:.2?}, verification {:.2?}, manifest {:.2?}, sync {:.2?} ({} I/O workers{})",
                timing.stage,
                timing.verify,
                timing.manifest,
                timing.sync,
                timing.sync_workers,
                if timing.snapshot {
                    ", Btrfs snapshot"
                } else {
                    ""
                }
            )?;
        }
        write!(
            f,
            "Finished in {:.2?} (prepare {:.2?}, render {:.2?}, publish {:.2?})",
            self.elapsed, self.timings.prepare, self.timings.render, self.timings.publish
        )
    }
}
