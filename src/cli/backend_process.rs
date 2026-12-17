use super::{Command as CliCommand, cargo_manifest};
use anyhow::{Context, Result, ensure};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    sync::mpsc,
};

pub(super) struct Project {
    root: PathBuf,
    binary: String,
}
impl Project {
    pub(super) fn discover(root: &Path) -> Result<Option<Self>> {
        let manifest = match fs::read_to_string(cargo_manifest(root)) {
            Ok(value) => value,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let manifest: toml::Value =
            toml::from_str(&manifest).context("parse application Cargo.toml")?;
        let Some(package) = manifest.get("package") else {
            return Ok(None);
        };
        let Some(metadata) = package.get("metadata").and_then(|m| m.get("tisser")) else {
            return Ok(None);
        };
        if metadata.get("backend").and_then(toml::Value::as_bool) != Some(true) {
            return Ok(None);
        }
        let binary = metadata
            .get("binary")
            .or_else(|| package.get("name"))
            .and_then(toml::Value::as_str)
            .context("Tisser backend needs a Cargo binary name")?;
        ensure!(
            !binary.is_empty()
                && binary
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "invalid backend binary name"
        );
        Ok(Some(Self {
            root: root.to_owned(),
            binary: binary.to_owned(),
        }))
    }

    async fn compile(&self) -> Result<PathBuf> {
        let output = Command::new("cargo")
            .args([
                "build",
                "--message-format=json-render-diagnostics",
                "--bin",
                &self.binary,
            ])
            .arg("--manifest-path")
            .arg(cargo_manifest(&self.root))
            .current_dir(&self.root)
            .kill_on_drop(true)
            .output()
            .await
            .context("start Cargo build")?;
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        let mut executable = None;
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Ok(message) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            match message["reason"].as_str() {
                Some("compiler-message") => {
                    if let Some(rendered) = message["message"]["rendered"].as_str() {
                        eprint!("{rendered}");
                    }
                }
                Some("compiler-artifact")
                    if message["target"]["name"].as_str() == Some(self.binary.as_str()) =>
                {
                    if let Some(path) = message["executable"].as_str() {
                        executable = Some(PathBuf::from(path));
                    }
                }
                _ => {}
            }
        }
        ensure!(
            output.status.success(),
            "backend compilation failed ({})",
            output.status
        );
        executable.context("Cargo did not report the backend executable")
    }

    fn start(&self, executable: &Path, args: &[String]) -> Result<Child> {
        Command::new(executable)
            .args(args)
            .current_dir(&self.root)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .context("start compiled Tisser backend")
    }

    pub(super) async fn run(self, command: CliCommand) -> Result<()> {
        let args = command.backend_args();
        if matches!(command, CliCommand::Dev(_)) {
            return self.watch(args).await;
        }
        let executable = self.compile().await?;
        let mut child = self.start(&executable, &args)?;
        let status = tokio::select! {
            status = child.wait() => status?,
            result = tokio::signal::ctrl_c() => {
                result?;
                child.kill().await?;
                return Ok(());
            }
        };
        ensure!(status.success(), "backend exited with {status}");
        Ok(())
    }

    async fn watch(self, args: Vec<String>) -> Result<()> {
        let (sender, mut events) = mpsc::unbounded_channel();
        let root = self.root.clone();
        let mut watcher: RecommendedWatcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if event.as_ref().is_ok_and(|e| e.kind.is_access()) {
                    return;
                }
                if let Ok(e) = &event
                    && !e.paths.iter().any(|path| relevant(&root, path))
                {
                    return;
                }
                let _ = sender.send(event);
            })?;
        watcher.watch(&self.root, RecursiveMode::NonRecursive)?;
        for name in ["src", "app", ".cargo"] {
            let path = self.root.join(name);
            if path.is_dir() {
                watcher.watch(&path, RecursiveMode::Recursive)?;
            }
        }
        let mut child: Option<Child> = None;
        let mut compile = true;
        loop {
            if compile {
                match self.compile().await {
                    Ok(executable) => {
                        if let Some(mut old) = child.take()
                            && old.try_wait()?.is_none()
                        {
                            old.kill().await?;
                        }
                        child = Some(self.start(&executable, &args)?);
                        println!("Tisser backend ready; watching Rust sources");
                    }
                    Err(error) => eprintln!("Backend build failed: {error:#}"),
                }
            }
            compile = false;
            tokio::select! {
                signal = tokio::signal::ctrl_c() => {
                    signal?;
                    if let Some(mut running) = child.take()
                        && running.try_wait()?.is_none()
                    {
                        running.kill().await?;
                    }
                    return Ok(());
                }
                event = events.recv() => {
                    let Some(event) = event else { return Ok(()); };
                    compile = should_recompile(&self.root, event, child.is_none());
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    while let Ok(event) = events.try_recv() {
                        compile |= should_recompile(&self.root, event, child.is_none());
                    }
                }
                status = wait_for_child(&mut child) => {
                    eprintln!("Backend exited: {}", status?);
                    child = None;
                    println!("Waiting for source changes to restart.");
                }
            }
        }
    }
}

async fn wait_for_child(child: &mut Option<Child>) -> std::io::Result<std::process::ExitStatus> {
    match child {
        Some(child) => child.wait().await,
        None => std::future::pending().await,
    }
}
fn relevant(root: &Path, path: &Path) -> bool {
    path.starts_with(root.join("src"))
        || path.starts_with(root.join("app"))
        || path.starts_with(root.join(".cargo"))
        || [
            "Cargo.toml",
            "Cargo.lock",
            "build.rs",
            "rust-toolchain.toml",
            "tisser.toml",
            "next-rust.toml",
        ]
        .iter()
        .any(|name| path == root.join(name))
}
fn should_recompile(root: &Path, event: notify::Result<notify::Event>, stopped: bool) -> bool {
    match event {
        Ok(event) => event.paths.iter().any(|path| {
            relevant(root, path)
                && (stopped
                    || path.starts_with(root.join("src"))
                    || path.starts_with(root.join(".cargo"))
                    || path.extension().is_some_and(|ext| ext == "rs")
                    || [
                        "Cargo.toml",
                        "Cargo.lock",
                        "build.rs",
                        "rust-toolchain.toml",
                    ]
                    .iter()
                    .any(|name| *path == root.join(name)))
        }),
        Err(error) => {
            eprintln!("Backend filesystem watcher: {error}");
            false
        }
    }
}
