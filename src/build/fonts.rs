use super::{
    discovery::insert_plan,
    filesystem::{digest, ensure_directory, hash_json, reject_symlink, write_atomic},
    manifest::{Input, Kind, Plan, Plans},
};
use crate::fonts::{self, Entry as FontEntry};
use crate::{assets, config::Config, file_index::AssetData};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};
const MAX: u64 = 32 * 1024 * 1024;

fn bytes(plans: &Plans, name: &str) -> Result<(Arc<[u8]>, String)> {
    let plan = plans
        .get(name)
        .with_context(|| format!("missing public font {name}"))?;
    let Input::Asset(asset) = &plan.input else {
        anyhow::bail!("font source is not an asset")
    };
    ensure!(asset.len() <= MAX, "font exceeds 32 MiB: {name}");
    Ok((asset.bytes()?, plan.key.clone()))
}
fn executable(name: &str) -> Result<PathBuf> {
    let path = std::env::var_os("PATH").context("PATH is missing")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|file| file.is_file())
        .and_then(|file| file.canonicalize().ok())
        .with_context(|| format!("font optimization requires installed {name} on PATH"))
}
fn tool_key(path: &Path) -> Result<String> {
    let meta = fs::metadata(path)?;
    Ok(format!(
        "{}:{}:{:?}",
        path.display(),
        meta.len(),
        meta.modified()?
    ))
}
fn run(program: &Path, args: &[String], cwd: &Path) -> Result<()> {
    let status = Command::new(program)
        .current_dir(cwd)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    ensure!(
        status.success(),
        "font optimization tool {} failed: {status}",
        program.display()
    );
    Ok(())
}
fn read_font(path: &Path) -> Result<Vec<u8>> {
    reject_symlink(path)?;
    ensure!(
        fs::metadata(path)?.len() <= MAX,
        "optimized font exceeds 32 MiB"
    );
    let bytes = fs::read(path)?;
    ensure!(
        fonts::valid_woff2(&bytes),
        "optimizer did not produce WOFF2"
    );
    Ok(bytes)
}
fn optimized(root: &Path, entry: &FontEntry, source: &[u8], hash: &str) -> Result<Vec<u8>> {
    if entry.source.ends_with(".woff2") {
        ensure!(fonts::valid_woff2(source), "invalid WOFF2 source");
        return Ok(source.to_vec());
    }
    let encoder = executable("woff2_compress")?;
    let subsetter = (!entry.unicode_ranges.is_empty())
        .then(|| executable("hb-subset"))
        .transpose()?;
    let key = hash_json(&(
        hash,
        &entry.unicode_ranges,
        tool_key(&encoder)?,
        subsetter.as_ref().map(|p| tool_key(p)).transpose()?,
    ))?;
    let cache = root.join(".next-rust/font-cache");
    ensure_directory(&cache, true)?;
    let file = cache.join(format!("{key}.woff2"));
    let checksum = cache.join(format!("{key}.sha"));
    reject_symlink(&checksum)?;
    if let Ok(bytes) = read_font(&file)
        && fs::read_to_string(&checksum).is_ok_and(|record| record == digest(&bytes))
    {
        return Ok(bytes);
    }
    let tmp = tempfile::tempdir_in(&cache)?;
    let extension = fonts::font_extension(&entry.source).expect("validated");
    let input = format!("input.{extension}");
    fs::write(tmp.path().join(&input), source)?;
    let output = if let Some(subsetter) = subsetter {
        let ranges = entry
            .unicode_ranges
            .iter()
            .map(|r| r.trim_start_matches("U+"))
            .collect::<Vec<_>>()
            .join(",");
        let subset = format!("subset.{extension}");
        run(
            &subsetter,
            &[
                input,
                format!("--unicodes={ranges}"),
                format!("--output-file={subset}"),
            ],
            tmp.path(),
        )?;
        subset
    } else {
        input
    };
    run(&encoder, std::slice::from_ref(&output), tmp.path())?;
    let bytes = read_font(&tmp.path().join(Path::new(&output).with_extension("woff2")))?;
    write_atomic(&file, &bytes, false)?;
    write_atomic(&checksum, digest(&bytes).as_bytes(), false)?;
    Ok(bytes)
}
fn fallback_css(entry: &FontEntry, source: &[u8], plans: &Plans) -> Result<String> {
    let Some(fallback) = &entry.fallback else {
        return Ok(String::new());
    };
    let (reference, _) = bytes(plans, &fallback.reference)?;
    use skrifa::{
        FontRef, MetadataProvider,
        instance::{LocationRef, Size},
        raw::TableProvider,
    };
    let metrics = |bytes: &[u8]| -> Result<skrifa::metrics::Metrics> {
        let font = FontRef::from_index(bytes, 0).context("invalid font metrics")?;
        // As before, require the three fundamental SFNT tables rather than
        // accepting the metrics reader's defaults for incomplete font data.
        font.head().context("invalid font head table")?;
        font.hhea().context("invalid font horizontal header")?;
        font.maxp().context("invalid font maximum profile")?;
        let metrics = font.metrics(Size::unscaled(), LocationRef::default());
        ensure!(
            (16..=16384).contains(&metrics.units_per_em),
            "invalid font units per em"
        );
        Ok(metrics)
    };
    let face = metrics(source).context("primary font metrics")?;
    let other = metrics(&reference).context("reference font metrics")?;
    let height = |face: &skrifa::metrics::Metrics| {
        face.x_height
            .map(|x| f64::from(x) / f64::from(face.units_per_em))
            .filter(|h| *h > 0.0)
    };
    let scale = height(&face)
        .zip(height(&other))
        .map(|(a, b)| a / b)
        .context("font fallback requires valid x-height metrics")?;
    ensure!(
        (0.25..=4.0).contains(&scale),
        "unreasonable font fallback scale"
    );
    let units = f64::from(face.units_per_em) * scale;
    Ok(format!(
        "@font-face{{font-family:\"{} Fallback\";src:local(\"{}\");font-weight:{};font-style:{};size-adjust:{:.3}%;ascent-override:{:.3}%;descent-override:{:.3}%;line-gap-override:{:.3}%;}}\n",
        entry.family,
        fallback.local,
        entry.weight,
        if entry.italic { "italic" } else { "normal" },
        scale * 100.0,
        f64::from(face.ascent).max(0.0) / units * 100.0,
        f64::from(face.descent).abs() / units * 100.0,
        f64::from(face.leading).max(0.0) / units * 100.0
    ))
}
pub(super) fn prepare(root: &Path, config: &Config, plans: &mut Plans) -> Result<()> {
    for (id, entry) in &config.fonts.entries {
        let (source, source_hash) = bytes(plans, &entry.source)?;
        let optimized = optimized(root, entry, &source, &source_hash)?;
        let fallback = fallback_css(entry, &source, plans)?;
        let name = fonts::logical_font(id);
        let hash = digest(&optimized);
        let asset = AssetData::memory(optimized);
        let (catalog, _) = assets::prepare(
            &config.cache,
            std::iter::once((name.clone(), asset.clone(), hash.clone())),
        );
        let url = catalog.get(&name).map_or(name.as_str(), |info| &info.path);
        let ranges = if entry.unicode_ranges.is_empty() {
            String::new()
        } else {
            format!("unicode-range:{};", entry.unicode_ranges.join(","))
        };
        let css = format!(
            "@font-face{{font-family:\"{}\";src:url(\"/{url}\") format(\"woff2\");font-weight:{};font-style:{};font-display:swap;{ranges}}}\n{fallback}",
            entry.family,
            entry.weight,
            if entry.italic { "italic" } else { "normal" }
        );
        insert_plan(
            plans,
            name,
            Plan {
                kind: Kind::Asset,
                key: hash,
                input: Input::Asset(asset),
            },
        )?;
        let bytes = css.into_bytes();
        insert_plan(
            plans,
            fonts::logical_css(id),
            Plan {
                kind: Kind::Asset,
                key: digest(&bytes),
                input: Input::Asset(AssetData::memory(bytes)),
            },
        )?;
    }
    Ok(())
}
