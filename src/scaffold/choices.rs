use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};

macro_rules! choice {
    ($name:ident, $default:ident, $($other:ident),+) => {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, ValueEnum)]
        #[serde(rename_all = "kebab-case")]
        pub enum $name { #[default] $default, $($other),+ }
    };
}
choice!(Scripts, None, Javascript, Typescript);
choice!(Orm, None, Seaorm, Diesel, Sqlx);
choice!(Linter, None, Biome, Eslint);
choice!(PackageManager, None, Npm, Bun);
choice!(
    Starter,
    Default,
    Empty,
    Blog,
    Documentation,
    HtmxApp,
    ApiOnly
);

#[derive(Clone, Debug, Default, Args, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Choices {
    #[arg(long)]
    pub name: Option<String>,
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true)]
    pub backend: Option<bool>,
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true)]
    pub htmx: Option<bool>,
    #[arg(long, value_enum)]
    pub scripts: Option<Scripts>,
    #[arg(long, value_enum)]
    pub orm: Option<Orm>,
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true)]
    pub diesel_async: Option<bool>,
    #[arg(long, value_enum)]
    pub linter: Option<Linter>,
    #[arg(long, value_enum)]
    pub package_manager: Option<PackageManager>,
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true)]
    pub tailwind: Option<bool>,
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true)]
    pub typecheck: Option<bool>,
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true)]
    pub git: Option<bool>,
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true)]
    pub docker: Option<bool>,
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true)]
    pub agents: Option<bool>,
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true)]
    pub skip_install: Option<bool>,
    #[arg(long, value_enum)]
    pub starter: Option<Starter>,
    #[arg(long)]
    pub framework_path: Option<PathBuf>,
}

impl Choices {
    pub fn overlay(self, lower: Self) -> Self {
        macro_rules! prefer {
            ($($field:ident),+) => { Self { $($field: self.$field.or(lower.$field)),+ } };
        }
        prefer!(
            name,
            backend,
            htmx,
            scripts,
            orm,
            diesel_async,
            linter,
            package_manager,
            tailwind,
            typecheck,
            git,
            docker,
            agents,
            skip_install,
            starter,
            framework_path
        )
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct InitOptions {
    pub name: String,
    pub backend: bool,
    pub htmx: bool,
    pub scripts: Scripts,
    pub orm: Orm,
    pub diesel_async: bool,
    pub linter: Linter,
    pub package_manager: PackageManager,
    pub tailwind: bool,
    pub typecheck: bool,
    pub git: bool,
    pub docker: bool,
    pub agents: bool,
    pub skip_install: bool,
    pub starter: Starter,
    pub framework_path: Option<PathBuf>,
    pub native_javascript: bool,
}

impl InitOptions {
    pub fn resolve(root: &Path, choices: Choices) -> Result<Self> {
        let starter = choices.starter.unwrap_or_default();
        let backend = choices
            .backend
            .unwrap_or(choices.framework_path.is_some() || starter == Starter::ApiOnly);
        let htmx = choices.htmx.unwrap_or(starter == Starter::HtmxApp);
        let scripts = choices.scripts.unwrap_or_default();
        let orm = choices.orm.unwrap_or_default();
        let diesel_async = choices.diesel_async.unwrap_or(orm == Orm::Diesel);
        let linter = choices.linter.unwrap_or_default();
        let tailwind = choices.tailwind.unwrap_or(false);
        let typecheck = choices.typecheck.unwrap_or(false);
        let native_javascript =
            scripts == Scripts::Typescript && (backend || cfg!(feature = "javascript"));
        let requires_packages = tailwind
            || linter != Linter::None
            || typecheck
            || (scripts == Scripts::Typescript && !native_javascript);
        let package_manager = choices.package_manager.unwrap_or(if requires_packages {
            PackageManager::Npm
        } else {
            PackageManager::None
        });
        let name = choices.name.unwrap_or_else(|| {
            root.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("tisser-app")
                .to_owned()
        });
        ensure!(
            !name.is_empty()
                && name.len() <= 64
                && name.as_bytes()[0].is_ascii_alphabetic()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "project name must start with a letter and contain letters, digits, hyphens or underscores"
        );
        ensure!(
            name != "tisser" && name != "tiss",
            "choose a project name distinct from the framework"
        );
        ensure!(
            backend || (orm == Orm::None && choices.framework_path.is_none()),
            "ORM and framework-path require a Rust backend"
        );
        ensure!(
            backend || starter != Starter::ApiOnly,
            "the API-only starter requires a Rust backend"
        );
        ensure!(
            htmx || starter != Starter::HtmxApp,
            "the HTMX app starter requires HTMX"
        );
        ensure!(
            scripts != Scripts::None || linter == Linter::None,
            "a JavaScript linter requires JavaScript or TypeScript"
        );
        ensure!(
            !typecheck || scripts == Scripts::Typescript,
            "typecheck requires TypeScript"
        );
        ensure!(
            !requires_packages || package_manager != PackageManager::None,
            "selected tooling requires npm or Bun (TypeScript without a package manager requires native JavaScript support)"
        );
        ensure!(
            !choices.diesel_async.unwrap_or(false) || orm == Orm::Diesel,
            "diesel-async requires Diesel"
        );
        let framework_path = if backend {
            let path = choices
                .framework_path
                .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
            let path = path
                .canonicalize()
                .context("specify --framework-path to a local Tisser checkout")?;
            ensure!(
                path.join("Cargo.toml").is_file(),
                "framework path needs Cargo.toml"
            );
            Some(path)
        } else {
            None
        };
        Ok(Self {
            name,
            backend,
            htmx,
            scripts,
            orm,
            diesel_async,
            linter,
            package_manager,
            tailwind,
            typecheck,
            git: choices.git.unwrap_or(false),
            docker: choices.docker.unwrap_or(false),
            agents: choices.agents.unwrap_or(true),
            skip_install: choices.skip_install.unwrap_or(false),
            starter,
            framework_path,
            native_javascript,
        })
    }
}

#[derive(Debug, Args)]
pub struct InitArgs {
    pub path: Option<PathBuf>,
    #[arg(long)]
    pub config: Option<PathBuf>,
    #[arg(long)]
    pub yes: bool,
    #[arg(long, conflicts_with = "starter")]
    pub empty: bool,
    #[command(flatten)]
    pub choices: Choices,
}

impl InitArgs {
    pub fn resolve(mut self, site: &Path) -> Result<(PathBuf, InitOptions)> {
        if let Some(path) = self.config {
            let input = std::fs::read_to_string(&path)
                .with_context(|| format!("read {}", path.display()))?;
            let file: Choices =
                toml::from_str(&input).with_context(|| format!("parse {}", path.display()))?;
            self.choices = self.choices.overlay(file);
        }
        if self.empty {
            self.choices.starter = Some(Starter::Empty);
        }
        let interactive = !self.yes && io::stdin().is_terminal() && io::stdout().is_terminal();
        let mut root = self
            .path
            .or_else(|| (site != Path::new(".")).then(|| site.to_owned()));
        if interactive {
            if root.is_none() && self.choices.name.is_none() {
                self.choices.name = Some(prompt("Project name", "my-tisser-app")?);
            }
            if self.choices.name.is_none() {
                let default = root
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("my-tisser-app");
                self.choices.name = Some(prompt("Project name", default)?);
            }
            if prompt("Use recommended defaults? (yes/no)", "yes")?.eq_ignore_ascii_case("no") {
                customize(&mut self.choices)?;
            }
        }
        if root.is_none() {
            root = self.choices.name.as_ref().map(PathBuf::from);
        }
        let root = root.unwrap_or_else(|| site.to_owned());
        let root = if root == Path::new(".") {
            std::env::current_dir()?
        } else {
            root
        };
        let options = InitOptions::resolve(&root, self.choices)?;
        Ok((root, options))
    }
}

fn prompt(label: &str, default: &str) -> Result<String> {
    print!("{label} [{default}]: ");
    io::stdout().flush()?;
    let mut value = String::new();
    ensure!(
        io::stdin().read_line(&mut value)? > 0,
        "initialization input closed"
    );
    let value = value.trim();
    Ok(if value.is_empty() {
        default.to_owned()
    } else {
        value.to_owned()
    })
}
fn ask_bool(label: &str, default: bool) -> Result<bool> {
    loop {
        match prompt(label, if default { "yes" } else { "no" })?
            .to_ascii_lowercase()
            .as_str()
        {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => eprintln!("Enter yes or no."),
        }
    }
}
fn ask_choice<T: ValueEnum + Copy>(label: &str, default: T) -> Result<T> {
    let names = T::value_variants()
        .iter()
        .filter_map(|v| v.to_possible_value().map(|v| v.get_name().to_owned()))
        .collect::<Vec<_>>();
    loop {
        let default = default.to_possible_value().expect("visible choice");
        let answer = prompt(
            &format!("{label} ({})", names.join("/")),
            default.get_name(),
        )?;
        if let Ok(value) = T::from_str(&answer, true) {
            return Ok(value);
        }
        eprintln!("Choose one of {}.", names.join(", "));
    }
}
fn customize(c: &mut Choices) -> Result<()> {
    if c.starter.is_none() {
        c.starter = Some(ask_choice("Starter", Starter::Default)?);
    }
    let starter = c.starter.unwrap_or_default();
    if c.backend.is_none() {
        c.backend = Some(ask_bool(
            "Rust backend? (yes/no)",
            starter == Starter::ApiOnly
                || c.framework_path.is_some()
                || c.orm.is_some_and(|orm| orm != Orm::None),
        )?);
    }
    if c.backend == Some(true) && c.orm.is_none() {
        c.orm = Some(ask_choice("Database library", Orm::None)?);
    }
    if c.orm == Some(Orm::Diesel) && c.diesel_async.is_none() {
        c.diesel_async = Some(ask_bool("Async Diesel provider? (yes/no)", true)?);
    }
    if c.htmx.is_none() {
        c.htmx = Some(ask_bool(
            "Include HTMX? (yes/no)",
            starter == Starter::HtmxApp,
        )?);
    }
    if c.scripts.is_none() {
        c.scripts = Some(ask_choice("Client scripting", Scripts::None)?);
    }
    if c.scripts != Some(Scripts::None) && c.linter.is_none() {
        c.linter = Some(ask_choice("JavaScript linter", Linter::None)?);
    }
    if c.scripts == Some(Scripts::Typescript) && c.typecheck.is_none() {
        c.typecheck = Some(ask_bool("Type-check TypeScript? (yes/no)", false)?);
    }
    if c.tailwind.is_none() {
        c.tailwind = Some(ask_bool("Tailwind CSS? (yes/no)", false)?);
    }
    if c.package_manager.is_none() && (c.scripts != Some(Scripts::None) || c.tailwind == Some(true))
    {
        let needs = c.tailwind == Some(true)
            || c.linter.is_some_and(|l| l != Linter::None)
            || c.typecheck == Some(true)
            || (c.scripts == Some(Scripts::Typescript)
                && c.backend != Some(true)
                && !cfg!(feature = "javascript"));
        c.package_manager = Some(ask_choice(
            "Package manager",
            if needs {
                PackageManager::Npm
            } else {
                PackageManager::None
            },
        )?);
    }
    if c.git.is_none() {
        c.git = Some(ask_bool("Initialize Git? (yes/no)", true)?);
    }
    if c.docker.is_none() {
        c.docker = Some(ask_bool("Docker files? (yes/no)", false)?);
    }
    Ok(())
}
