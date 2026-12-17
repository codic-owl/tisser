use super::{
    builder::Hooks,
    discovery::insert_plan,
    filesystem::{digest, ensure_directory, hash_json, reject_symlink, write_atomic},
    manifest::{Input, Kind, Plan, Plans},
};
use crate::metadata::{OpenGraph, Twitter};
use crate::{file_index::AssetData, metadata::Metadata};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{ErrorKind, Read},
    path::Path,
};

const TYPES: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "ico"];
/// Index only metadata files that actually exist, avoiding per-folder stat probes
/// on ordinary sites and on large static collections.
pub(super) fn index(files: &[String]) -> BTreeMap<&str, BTreeSet<&str>> {
    let mut result = BTreeMap::<&str, BTreeSet<&str>>::new();
    for file in files {
        let (folder, filename) = file.rsplit_once('/').unwrap_or(("", file));
        if filename == "opengraph-image.alt.txt"
            || filename.rsplit_once('.').is_some_and(|(stem, ext)| {
                matches!(
                    stem,
                    "opengraph-image" | "twitter-image" | "favicon" | "icon"
                ) && TYPES.contains(&ext)
            })
        {
            result.entry(folder).or_default().insert(filename);
        }
    }
    result
}
fn read(path: &Path, max: u64) -> Result<Option<Vec<u8>>> {
    reject_symlink(path)?;
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(file.metadata()?.is_file(), "metadata asset must be a file");
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= max,
        "metadata asset exceeds size limit: {}",
        path.display()
    );
    Ok(Some(bytes))
}
fn artifact(plans: &mut Plans, bytes: Vec<u8>, ext: &str) -> Result<String> {
    let hash = digest(&bytes);
    let path = format!("_next-rust/metadata/{hash}.{ext}");
    if !plans.contains_key(&path) {
        insert_plan(
            plans,
            path.clone(),
            Plan {
                kind: Kind::Versioned,
                key: hash,
                input: Input::Asset(AssetData::memory(bytes)),
            },
        )?;
    }
    Ok(format!("/{path}"))
}
struct FileImage {
    url: String,
    width: u32,
    height: u32,
    kind: String,
}
fn file(
    directory: &Path,
    name: &str,
    plans: &mut Plans,
    guarded: bool,
    files: &BTreeSet<&str>,
) -> Result<Option<FileImage>> {
    let mut result = None;
    for ext in TYPES {
        let filename = format!("{name}.{ext}");
        if !files.contains(filename.as_str()) {
            continue;
        }
        let path = directory.join(filename);
        if let Some(bytes) = read(&path, 8 * 1024 * 1024)? {
            ensure!(
                !guarded,
                "guarded route cannot publish colocated metadata image: {}",
                path.display()
            );
            ensure!(result.is_none(), "multiple metadata images named {name}");
            let format = image::ImageFormat::from_extension(ext).context("image format")?;
            let (width, height) =
                image::ImageReader::with_format(std::io::Cursor::new(&bytes), format)
                    .into_dimensions()?;
            ensure!(
                width > 0 && height > 0 && width <= 8192 && height <= 8192,
                "invalid metadata image dimensions"
            );
            result = Some(FileImage {
                url: artifact(plans, bytes, ext)?,
                width,
                height,
                kind: format.to_mime_type().to_owned(),
            });
        }
    }
    Ok(result)
}
pub(super) fn folder(
    directory: &Path,
    scope: &str,
    files: &BTreeSet<&str>,
    hooks: &Hooks,
    plans: &mut Plans,
) -> Result<Metadata> {
    let guarded = !crate::guard::chain(&hooks.guards, scope).is_empty();
    let og = file(directory, "opengraph-image", plans, guarded, files)?;
    let twitter = file(directory, "twitter-image", plans, guarded, files)?;
    let mut icons = Vec::new();
    for name in ["favicon", "icon"] {
        if let Some(icon) = file(directory, name, plans, guarded, files)? {
            icons.push(icon.url);
        }
    }
    let alt = if og.is_some() && files.contains("opengraph-image.alt.txt") {
        read(&directory.join("opengraph-image.alt.txt"), 4096)?
            .map(String::from_utf8)
            .transpose()?
            .map(|value| value.trim().to_owned())
    } else {
        None
    };
    Ok(Metadata {
        open_graph: og.map(|image| OpenGraph {
            image: Some(image.url),
            image_alt: alt,
            image_width: Some(image.width),
            image_height: Some(image.height),
            image_type: Some(image.kind),
            ..Default::default()
        }),
        twitter: twitter.map(|image| Twitter {
            image: Some(image.url),
            card: Some("summary_large_image".into()),
            ..Default::default()
        }),
        icons: (!icons.is_empty()).then_some(icons),
        ..Default::default()
    })
}
#[derive(Serialize, Deserialize)]
struct CachedImage {
    alt: Option<String>,
    digest: String,
}
pub(super) fn generated(
    app: &Path,
    provider: &crate::social::Provider,
    engine: &str,
    pattern: &str,
    params: &Value,
    data: &Value,
    plans: &mut Plans,
) -> Result<Metadata> {
    let key = hash_json(&(engine, &provider.revision, pattern, params, data))?;
    let cache = app
        .parent()
        .context("site root")?
        .join(".next-rust/social-cache");
    ensure_directory(&cache, true)?;
    let record_path = cache.join(format!("{key}.json"));
    let png_path = cache.join(format!("{key}.png"));
    reject_symlink(&record_path)?;
    reject_symlink(&png_path)?;
    let cached = read(&record_path, 16 * 1024)
        .ok()
        .flatten()
        .and_then(|bytes| serde_json::from_slice::<CachedImage>(&bytes).ok())
        .and_then(|record| {
            let png = read(&png_path, 8 * 1024 * 1024).ok().flatten()?;
            if digest(&png) != record.digest {
                return None;
            }
            let image = crate::social::Image {
                png,
                alt: record.alt,
            };
            image.validate().ok()?;
            Some(image)
        });
    let image = if let Some(image) = cached {
        image
    } else {
        let image = (provider.hook)(params, data)?;
        image.validate()?;
        let record = serde_json::to_vec(&CachedImage {
            digest: digest(&image.png),
            alt: image.alt.clone(),
        })?;
        write_atomic(&png_path, &image.png, false)?;
        write_atomic(&record_path, &record, false)?;
        image
    };
    let (width, height) =
        image::ImageReader::with_format(std::io::Cursor::new(&image.png), image::ImageFormat::Png)
            .into_dimensions()?;
    let url = artifact(plans, image.png, "png")?;
    Ok(Metadata {
        open_graph: Some(OpenGraph {
            image: Some(url),
            image_alt: image.alt,
            image_width: Some(width),
            image_height: Some(height),
            image_type: Some("image/png".into()),
            ..Default::default()
        }),
        ..Default::default()
    })
}
