//! Optional project-local frontend tools. Generated assets are evaluated as
//! normal build inputs and are never written into the authored public tree.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolingConfig {
    pub tailwind: bool,
    pub tailwind_input: String,
    pub typescript_emit: bool,
    pub typecheck: bool,
    pub tsconfig: String,
}
impl Default for ToolingConfig {
    fn default() -> Self {
        Self {
            tailwind: false,
            tailwind_input: "frontend/styles/tailwind.css".into(),
            typescript_emit: false,
            typecheck: false,
            tsconfig: "tsconfig.json".into(),
        }
    }
}
impl ToolingConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        for path in [&self.tailwind_input, &self.tsconfig] {
            ensure!(
                crate::build::safe_relative(path) && !crate::env::protected_path(path),
                "tooling input must be a project-relative path"
            );
        }
        Ok(())
    }
    pub(crate) fn enabled(&self) -> bool {
        self.tailwind || self.typescript_emit || self.typecheck
    }
}

fn local_tool(root: &Path, name: &str) -> Result<PathBuf> {
    let modules = root
        .join("node_modules")
        .canonicalize()
        .context("install the project's npm or Bun dependencies before building")?;
    ensure!(
        modules == root.join("node_modules"),
        "node_modules must be a real project directory"
    );
    let bin = root.join("node_modules/.bin").join(name);
    let resolved = bin
        .canonicalize()
        .with_context(|| format!("install project-local {name} before building"))?;
    ensure!(
        resolved.starts_with(&modules) && resolved.is_file(),
        "invalid project-local {name} executable"
    );
    Ok(bin)
}
fn input(root: &Path, name: &str) -> Result<PathBuf> {
    let path = root.join(name);
    ensure!(
        path.is_file() && path.canonicalize()? == path,
        "invalid tooling input {name}"
    );
    Ok(path)
}
fn run(root: &Path, executable: &Path, args: &[&std::ffi::OsStr]) -> Result<()> {
    let output = Command::new(executable)
        .args(args)
        .current_dir(root)
        .output()
        .with_context(|| format!("start {}", executable.display()))?;
    ensure!(
        output.status.success(),
        "{} failed: {}{}",
        executable.file_name().unwrap_or_default().to_string_lossy(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

pub(crate) fn prepare(
    root: &Path,
    cache: &Path,
    config: &ToolingConfig,
) -> Result<Vec<(String, Vec<u8>)>> {
    if !config.enabled() {
        return Ok(Vec::new());
    }
    let stage = tempfile::tempdir_in(cache)?;
    let mut artifacts = Vec::new();
    if config.tailwind {
        let command = local_tool(root, "tailwindcss")?;
        let source = input(root, &config.tailwind_input)?;
        let output = stage.path().join("tailwind.css");
        run(
            root,
            &command,
            &[
                "-i".as_ref(),
                source.as_os_str(),
                "-o".as_ref(),
                output.as_os_str(),
                "--minify".as_ref(),
            ],
        )?;
        artifacts.push(("tailwind.css".into(), fs::read(output)?));
    }
    if config.typecheck || config.typescript_emit {
        let command = local_tool(root, "tsc")?;
        let project = input(root, &config.tsconfig)?;
        if config.typescript_emit {
            let output = stage.path().join("typescript");
            fs::create_dir(&output)?;
            run(
                root,
                &command,
                &[
                    "--project".as_ref(),
                    project.as_os_str(),
                    "--outDir".as_ref(),
                    output.as_os_str(),
                    "--noEmit".as_ref(),
                    "false".as_ref(),
                    "--declaration".as_ref(),
                    "false".as_ref(),
                    "--declarationMap".as_ref(),
                    "false".as_ref(),
                    "--incremental".as_ref(),
                    "false".as_ref(),
                ],
            )?;
            for file in walkdir::WalkDir::new(&output) {
                let file = file?;
                if file.file_type().is_file() {
                    let name = file
                        .path()
                        .strip_prefix(&output)?
                        .to_str()
                        .context("non-UTF8 TypeScript output")?
                        .replace('\\', "/");
                    ensure!(
                        crate::build::safe_relative(&name)
                            && !crate::env::protected_path(&name)
                            && matches!(
                                file.path().extension().and_then(|e| e.to_str()),
                                Some("js" | "mjs" | "cjs" | "map")
                            ),
                        "unsupported TypeScript output {name}"
                    );
                    artifacts.push((name, fs::read(file.path())?));
                }
            }
        } else {
            run(
                root,
                &command,
                &[
                    "--project".as_ref(),
                    project.as_os_str(),
                    "--noEmit".as_ref(),
                    "--incremental".as_ref(),
                    "false".as_ref(),
                ],
            )?;
        }
    }
    Ok(artifacts)
}
