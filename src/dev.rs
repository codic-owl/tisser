//! Automatic incremental rebuilds for development. No browser reload runtime.
use crate::{
    build::{BuildMode, Builder},
    config::{CONFIG_FILE, Config, LEGACY_CONFIG_FILE},
    redirects::CONFIG_FILE as REDIRECTS_FILE,
    sitemap::SITEMAP_FILE,
};
use anyhow::{Context, Result};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::Duration,
};
use tokio::sync::mpsc;

pub struct DevWatcher {
    // Holding the watcher keeps native filesystem subscriptions alive.
    watcher: RecommendedWatcher,
    root: PathBuf,
    frontend: Arc<RwLock<BTreeSet<PathBuf>>>,
    events: mpsc::UnboundedReceiver<notify::Result<Event>>,
    builder: Builder,
    reload: Option<crate::dev_reload::DevReload>,
}

impl DevWatcher {
    pub fn new(root: &Path) -> Result<Self> {
        Self::from_builder(Builder::new(root))
    }
    pub fn from_builder(builder: Builder) -> Result<Self> {
        let root = builder.root().canonicalize().context("open site root")?;
        let app = root.join("app");
        let public = root.join("public");
        // Watching an empty public directory also handles the first asset added.
        std::fs::create_dir_all(&public)?;
        let (tx, events) = mpsc::unbounded_channel();
        let watch_root = root.clone();
        let config = Config::load(&root)?;
        let frontend = Arc::new(RwLock::new(frontend_paths(&root, &config)?));
        let watch_frontend = frontend.clone();
        let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
            if event.as_ref().is_ok_and(|event| event.kind.is_access()) {
                return;
            }
            if event.as_ref().is_ok_and(|e| {
                !e.paths.is_empty()
                    && !e.paths.iter().any(|p| {
                        p.starts_with(watch_root.join("app"))
                            || p.starts_with(watch_root.join("public"))
                            || p == &watch_root.join(CONFIG_FILE)
                            || p == &watch_root.join(LEGACY_CONFIG_FILE)
                            || p == &watch_root.join(SITEMAP_FILE)
                            || p == &watch_root.join(REDIRECTS_FILE)
                            || p == &watch_root.join(crate::env::PUBLIC_FILE)
                            || p == &watch_root.join(crate::env::PUBLIC_LOCAL_FILE)
                            || watch_frontend
                                .read()
                                .expect("frontend watch state")
                                .iter()
                                .any(|dir| p.starts_with(dir))
                            || [
                                "package.json",
                                "package-lock.json",
                                "pnpm-lock.yaml",
                                "yarn.lock",
                                "bun.lock",
                                "tsconfig.json",
                            ]
                            .iter()
                            .any(|name| p == &watch_root.join(name))
                    })
            }) {
                return;
            }
            let _ = tx.send(event);
        })?;
        watcher.watch(&root, RecursiveMode::NonRecursive)?;
        watcher.watch(&app, RecursiveMode::Recursive)?;
        watcher.watch(&public, RecursiveMode::Recursive)?;
        for frontend in frontend.read().expect("frontend watch state").iter() {
            watcher.watch(frontend, RecursiveMode::Recursive)?;
        }
        Ok(Self {
            watcher,
            root,
            frontend,
            events,
            builder,
            reload: None,
        })
    }

    pub fn with_reload(mut self, reload: crate::dev_reload::DevReload) -> Self {
        self.reload = Some(reload);
        self
    }

    fn reconcile_frontend(&mut self) -> Result<()> {
        let next = frontend_paths(&self.root, &Config::load(&self.root)?)?;
        let previous = self.frontend.read().expect("frontend watch state").clone();
        if next == previous {
            return Ok(());
        }
        // Native recursive unwatch can remove descendant subscriptions. The
        // normalized sets contain only topmost paths; remove old paths first.
        let removed = previous.difference(&next).collect::<Vec<_>>();
        for path in &removed {
            let _ = self.watcher.unwatch(path);
        }
        let mut added = Vec::new();
        for path in next.difference(&previous) {
            if let Err(error) = self.watcher.watch(path, RecursiveMode::Recursive) {
                for path in added {
                    let _ = self.watcher.unwatch(path);
                }
                for path in removed {
                    let _ = self.watcher.watch(path, RecursiveMode::Recursive);
                }
                return Err(error.into());
            }
            added.push(path);
        }
        *self.frontend.write().expect("frontend watch state") = next;
        Ok(())
    }

    /// Keep serving the last successful build if a template contains an error.
    pub async fn run(mut self) -> Result<()> {
        println!(
            "Watching project templates, public assets, configured frontend and build settings for changes"
        );
        while let Some(event) = self.events.recv().await {
            if let Err(error) = event {
                eprintln!("Filesystem watcher: {error}");
            }
            // Coalesce common editor save bursts, including atomic rename saves.
            tokio::time::sleep(Duration::from_millis(100)).await;
            while let Ok(event) = self.events.try_recv() {
                if let Err(error) = event {
                    eprintln!("Filesystem watcher: {error}");
                }
            }
            // Subscribe before rebuilding so a newly configured source cannot
            // miss edits between the new build's publication and watch setup.
            if let Err(error) = self.reconcile_frontend() {
                eprintln!("Frontend watch configuration: {error:#}");
            }
            match self.builder.rebuild(BuildMode::Incremental).await {
                Ok(report) => {
                    println!("{report}");
                    if let Some(reload) = &self.reload {
                        reload.changed();
                    }
                }
                Err(error) => eprintln!("Rebuild failed: {error:#}"),
            }
        }
        Ok(())
    }
}

fn frontend_paths(root: &Path, config: &Config) -> Result<BTreeSet<PathBuf>> {
    let mut paths = BTreeSet::new();
    for (enabled, source) in [
        (config.javascript.enabled, &config.javascript.source_dir),
        (config.css.enabled, &config.css.source_dir),
    ] {
        if !enabled {
            continue;
        }
        let path = root.join(source);
        anyhow::ensure!(
            path.is_dir() && path.canonicalize()? == path,
            "configured frontend must be an existing real directory"
        );
        // The existing recursive public subscription already covers styles there.
        if !path.starts_with(root.join("public")) {
            paths.insert(path);
        }
    }
    if config.tooling.enabled() && root.join("frontend").is_dir() {
        paths.insert(root.join("frontend"));
    }
    let all = paths.clone();
    paths.retain(|path| {
        !all.iter()
            .any(|parent| parent != path && path.starts_with(parent))
    });
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn overlapping_frontend_subscriptions_survive_source_switches() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::create_dir_all(root.join("frontend/styles")).unwrap();
        let css =
            "[css]\nenabled=true\nsource_dir='frontend/styles'\n[css.entries]\n'a.css'='a.css'\n";
        let js = "[javascript]\nenabled=true\nsource_dir='frontend'\n[javascript.entries]\n'a.js'='a.js'\n";
        std::fs::write(root.join(CONFIG_FILE), format!("{css}{js}")).unwrap();
        let mut watcher = DevWatcher::new(&root).unwrap();
        assert_eq!(
            *watcher.frontend.read().unwrap(),
            BTreeSet::from([root.join("frontend")])
        );
        for (index, config, expected) in [
            (0, css.to_owned(), "frontend/styles"),
            (1, format!("{css}{js}"), "frontend"),
        ] {
            std::fs::write(root.join(CONFIG_FILE), config).unwrap();
            watcher.reconcile_frontend().unwrap();
            assert_eq!(
                *watcher.frontend.read().unwrap(),
                BTreeSet::from([root.join(expected)])
            );
            let edited = root.join(format!("frontend/styles/change-{index}.css"));
            std::fs::write(&edited, ".x{color:red}").unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(event) = watcher.events.recv().await {
                    if event.unwrap().paths.contains(&edited) {
                        return;
                    }
                }
                panic!("watcher closed before file edit");
            })
            .await
            .expect("nested source edit was not watched");
        }
    }
}
