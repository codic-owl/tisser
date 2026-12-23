//! Warning-only validation of the exact HTML and route inventory that would
//! be published. Derived facts and reverse dependencies live in a bounded disk cache.
use super::{
    evaluation::Outcome,
    filesystem::safe_relative,
    manifest::{Input, Kind, Plan, Plans},
    runtime::RuntimeRoute,
};
use crate::{images::ImageCatalog, redirects};
use anyhow::{Context, Result, ensure};
use lol_html::{RewriteStrSettings, element, rewrite_str};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::{BufReader, Read},
    path::{Path, PathBuf},
};

const FACTS_VERSION: u32 = 1;
const MAX_WARNINGS: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
enum LinkKind {
    Link,
    Asset,
    Fragment,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Link {
    target: String,
    kind: LinkKind,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Facts {
    version: u32,
    base: Option<String>,
    anchors: BTreeSet<String>,
    links: BTreeSet<Link>,
}
impl Facts {
    fn new() -> Self {
        Self {
            version: FACTS_VERSION,
            base: None,
            anchors: BTreeSet::new(),
            links: BTreeSet::new(),
        }
    }
    fn add(&mut self, target: String, kind: LinkKind) {
        let target = target.trim();
        if !target.is_empty() && target.len() <= 8192 {
            self.links.insert(Link {
                target: target.to_owned(),
                kind,
            });
        }
    }
}
fn parse(bytes: &[u8]) -> Result<Facts> {
    let mut facts = Facts::new();
    rewrite_str(
        &String::from_utf8_lossy(bytes),
        RewriteStrSettings::new().append_element_content_handler(element!("*", |el| {
            let tag = el.tag_name();
            if let Some(id) = el.get_attribute("id") {
                facts
                    .anchors
                    .insert(html_escape::decode_html_entities(&id).into_owned());
            }
            if tag == "a"
                && let Some(name) = el.get_attribute("name")
            {
                facts
                    .anchors
                    .insert(html_escape::decode_html_entities(&name).into_owned());
            }
            if tag == "base" {
                if facts.base.is_none() {
                    facts.base = el
                        .get_attribute("href")
                        .map(|href| html_escape::decode_html_entities(&href).into_owned());
                }
            } else if let Some(href) = el.get_attribute("href") {
                let kind = if tag == "link"
                    && el.get_attribute("rel").is_some_and(|rel| {
                        rel.split_whitespace().any(|rel| {
                            matches!(
                                rel.to_ascii_lowercase().as_str(),
                                "stylesheet"
                                    | "icon"
                                    | "preload"
                                    | "modulepreload"
                                    | "manifest"
                                    | "apple-touch-icon"
                            )
                        })
                    }) {
                    LinkKind::Asset
                } else {
                    LinkKind::Link
                };
                facts.add(html_escape::decode_html_entities(&href).into_owned(), kind);
            }
            for attr in ["src", "poster"] {
                if let Some(value) = el.get_attribute(attr) {
                    facts.add(
                        html_escape::decode_html_entities(&value).into_owned(),
                        LinkKind::Asset,
                    );
                }
            }
            if let Some(value) = el.get_attribute("srcset")
                && !value.trim_start().starts_with("data:")
            {
                for item in value.split(',') {
                    if let Some(target) = item.split_whitespace().next() {
                        facts.add(
                            html_escape::decode_html_entities(target).into_owned(),
                            LinkKind::Asset,
                        );
                    }
                }
            }
            if let Some(target) = el
                .get_attribute("hx-get")
                .or_else(|| el.get_attribute("data-hx-get"))
            {
                facts.add(
                    html_escape::decode_html_entities(&target).into_owned(),
                    LinkKind::Fragment,
                );
            }
            Ok(())
        })),
    )?;
    Ok(facts)
}

// Both candidates matter: adding a direct file can shadow a directory index.
fn candidates(path: &str) -> Vec<String> {
    let Ok(decoded) = percent_encoding::percent_decode_str(path).decode_utf8() else {
        return Vec::new();
    };
    let raw = decoded.trim_matches('/');
    if raw.is_empty() {
        return vec!["index.html".into()];
    }
    if !safe_relative(raw) {
        return Vec::new();
    }
    vec![raw.to_owned(), format!("{raw}/index.html")]
}

fn source_url(base: &url::Url, file: &str, plan: &Plan) -> Result<url::Url> {
    if let Input::Render(render) = &plan.input {
        base.join(&render.route).map_err(Into::into)
    } else {
        let mut url = base.clone();
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid check base"))?
            .clear()
            .extend(file.split('/'));
        Ok(url)
    }
}

pub(super) struct CheckContext<'a> {
    pub base: &'a url::Url,
    pub plans: &'a Plans,
    pub previous: &'a Path,
    pub spool: &'a Path,
    pub runtime: &'a [RuntimeRoute],
    pub redirects: &'a redirects::Redirects,
    pub images: &'a ImageCatalog,
    pub unmanaged: &'a BTreeSet<String>,
}

/// Each cache transaction describes one complete evaluated inventory. It can
/// lead or lag publication: verified hashes, routes and inventory reconcile
/// it on the next check, including after rollback or a validation-only build.
pub(super) fn validate(
    context: CheckContext<'_>,
    outcomes: &[(String, Outcome)],
    pool: &rayon::ThreadPool,
    resources: &super::BuildResources,
    cache: &Path,
    full: bool,
) -> Result<(usize, usize, Vec<String>)> {
    let companions = ["-journal", "-wal", "-shm"].map(|suffix| {
        let mut path = cache.as_os_str().to_owned();
        path.push(suffix);
        PathBuf::from(path)
    });
    // Never follow arbitrary symlinks when opening an SQLite file or journal.
    let usable = std::iter::once(cache)
        .chain(companions.iter().map(PathBuf::as_path))
        .all(|path| match fs::symlink_metadata(path) {
            Ok(meta) => meta.is_file(),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        });
    if usable && cache.is_file() && !full {
        match Connection::open(cache)
            .map_err(anyhow::Error::from)
            .and_then(|mut db| validate_cached(&context, outcomes, pool, resources, &mut db, full))
        {
            Ok(result) => return Ok(result),
            Err(error)
                if error.downcast_ref::<rusqlite::Error>().is_some()
                    || error.downcast_ref::<serde_json::Error>().is_some()
                    || error.downcast_ref::<std::io::Error>().is_some() =>
            {
                tracing::warn!(%error, "rebuilding link check cache");
            }
            Err(error) => return Err(error),
        }
    }
    // Build a complete replacement before exposing the cache. A missing,
    // outdated or corrupt cache is disposable; a failed rebuild leaves it alone.
    // Use the existing render workspace: interrupted rebuilds are reclaimed
    // by render_spool under the build lock on the next invocation.
    let temporary =
        tempfile::NamedTempFile::new_in(context.spool.parent().context("render workspace")?)?;
    let mut db = Connection::open(temporary.path())?;
    let result = validate_cached(&context, outcomes, pool, resources, &mut db, true)?;
    db.close().map_err(|(_, error)| error)?;
    if usable {
        for path in companions {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        temporary.persist(cache)?;
    }
    Ok(result)
}

#[derive(Debug)]
struct CachedDocument {
    id: i64,
    hash: String,
    url: String,
    anchors_hash: Option<String>,
}

fn encode_facts(facts: &Facts) -> Result<Vec<u8>> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut writer = std::io::BufWriter::with_capacity(64 * 1024, encoder);
    serde_json::to_writer(&mut writer, facts)?;
    Ok(writer.into_inner()?.finish()?)
}

fn decode_facts(bytes: &[u8], size: u64) -> Result<Facts> {
    // Bound decompression relative to the verified document size, including
    // JSON escaping, even for damaged cache records.
    let maximum = size
        .saturating_mul(16)
        .saturating_add(super::resources::MIB);
    Ok(serde_json::from_reader(BufReader::new(
        flate2::read::GzDecoder::new(bytes).take(maximum),
    ))?)
}

fn validate_cached(
    context: &CheckContext<'_>,
    outcomes: &[(String, Outcome)],
    pool: &rayon::ThreadPool,
    resources: &super::BuildResources,
    db: &mut Connection,
    full: bool,
) -> Result<(usize, usize, Vec<String>)> {
    // SQLite's page cache is bounded independently of the document parse waves.
    // Temporary B-trees spill to disk. Reserve headroom before expanding the cache.
    let kib = (resources.available_memory_bytes() / 32 / 1024).clamp(64, 8192);
    resources.require_memory(kib * 1024, "link check database")?;
    db.pragma_update(None, "cache_size", -(kib as i64))?;
    db.execute_batch("PRAGMA temp_store=FILE; PRAGMA journal_mode=DELETE; PRAGMA synchronous=NORMAL; PRAGMA trusted_schema=OFF;")?;
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version != 0 && version != i64::from(FACTS_VERSION) {
        // A schema mismatch is a cache miss. The caller replaces the file.
        return Err(rusqlite::Error::InvalidQuery.into());
    }
    let tx = db.transaction()?;
    if version == 0 {
        tx.execute_batch(
            "
        CREATE TABLE IF NOT EXISTS docs (
            id INTEGER PRIMARY KEY, path TEXT UNIQUE NOT NULL, hash TEXT NOT NULL,
            url TEXT NOT NULL, anchors_hash TEXT, facts BLOB, warnings TEXT NOT NULL,
            html_size INTEGER NOT NULL DEFAULT 0, ref_set INTEGER
        );
        CREATE TABLE IF NOT EXISTS anchors (
            doc INTEGER NOT NULL, anchor TEXT NOT NULL, PRIMARY KEY(doc, anchor)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS ref_sets (
            id INTEGER PRIMARY KEY, hash TEXT UNIQUE NOT NULL
        );
        CREATE TABLE IF NOT EXISTS refs (
            target TEXT NOT NULL, ref_set INTEGER NOT NULL, PRIMARY KEY(target, ref_set)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS refs_set ON refs(ref_set);
        CREATE INDEX IF NOT EXISTS docs_ref_set ON docs(ref_set);
        CREATE TABLE IF NOT EXISTS files(path TEXT PRIMARY KEY) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS policy(key TEXT NOT NULL);
    ",
        )?;
        tx.pragma_update(None, "user_version", FACTS_VERSION)?;
    }

    let mut files: BTreeSet<_> = context.plans.keys().cloned().collect();
    files.extend(context.unmanaged.iter().cloned());
    let deferred: BTreeSet<_> = context
        .images
        .values()
        .flat_map(|image| &image.variants)
        .filter(|variant| variant.deferred)
        .map(|variant| variant.path.as_str())
        .collect();
    let policy = super::filesystem::digest(&serde_json::to_vec(&(
        context.base.as_str(),
        context
            .runtime
            .iter()
            .map(|route| (route.pattern.name(), &route.filename, route.kind))
            .collect::<Vec<_>>(),
    ))?);
    let previous_policy: Option<String> = tx
        .query_row("SELECT key FROM policy", [], |row| row.get(0))
        .optional()?;
    let revalidate_all = full || previous_policy.as_deref() != Some(policy.as_str());
    if revalidate_all {
        tx.execute("DELETE FROM policy", [])?;
        tx.execute("INSERT INTO policy VALUES (?)", [&policy])?;
    }

    // Prefix non-file availability keys with an absolute marker. A redirect
    // and a deferred image can resolve different aliases of the same URL.
    let mut inventory = files.clone();
    inventory.extend(
        context
            .redirects
            .keys()
            .map(|key| format!("/redirect{key}")),
    );
    inventory.extend(deferred.iter().map(|path| format!("/deferred/{path}")));
    let old_files: BTreeSet<String> = tx
        .prepare("SELECT path FROM files")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut changed_targets: BTreeSet<String> = old_files
        .symmetric_difference(&inventory)
        .cloned()
        .collect();
    {
        let mut delete = tx.prepare("DELETE FROM files WHERE path=?")?;
        for path in old_files.difference(&inventory) {
            delete.execute([path])?;
        }
        let mut insert = tx.prepare("INSERT INTO files VALUES (?)")?;
        for path in inventory.difference(&old_files) {
            insert.execute([path])?;
        }
    }
    drop(old_files);

    let mut cached: BTreeMap<String, CachedDocument> = tx
        .prepare("SELECT path,id,hash,url,anchors_hash FROM docs")?
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                CachedDocument {
                    id: row.get(1)?,
                    hash: row.get(2)?,
                    url: row.get(3)?,
                    anchors_hash: row.get(4)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut documents = BTreeMap::new();
    let mut dirty = BTreeSet::new();
    let mut jobs = Vec::new();
    for (file, outcome) in outcomes {
        let (entry, dir) = match outcome {
            Outcome::Built(entry, _) => (entry, context.spool),
            Outcome::Reused(entry) => (entry, context.previous),
        };
        if !(matches!(entry.kind, Kind::Page | Kind::Fragment | Kind::NotFound)
            || (entry.kind == Kind::Asset && file.ends_with(".html")))
        {
            continue;
        }
        let url = source_url(context.base, file, &context.plans[file])?;
        let previous = cached.remove(file);
        if !full
            && let Some(doc) = &previous
            && doc.hash == entry.output_hash
            && doc.url == url.as_str()
        {
            if revalidate_all {
                dirty.insert(doc.id);
            }
            if doc.anchors_hash.is_some() {
                documents.insert(file.as_str(), doc.id);
            }
            continue;
        }
        let id = if let Some(doc) = &previous {
            tx.execute(
                "UPDATE docs SET hash=?,url=? WHERE id=?",
                params![entry.output_hash, url.as_str(), doc.id],
            )?;
            doc.id
        } else {
            tx.execute(
                "INSERT INTO docs(path,hash,url,warnings) VALUES (?,?,?,'[]')",
                params![file, entry.output_hash, url.as_str()],
            )?;
            tx.last_insert_rowid()
        };
        let path = dir.join(file);
        let size = fs::metadata(&path)
            .with_context(|| format!("stat HTML for check {file}"))?
            .len();
        tx.execute(
            "UPDATE docs SET html_size=? WHERE id=?",
            params![i64::try_from(size)?, id],
        )?;
        jobs.push((
            (
                file.as_str(),
                id,
                previous.and_then(|doc| doc.anchors_hash),
                path,
                &entry.output_hash,
                size,
            ),
            size.saturating_mul(5).saturating_add(super::resources::MIB),
        ));
        dirty.insert(id);
    }
    for (path, doc) in cached {
        changed_targets.insert(path);
        tx.execute("DELETE FROM anchors WHERE doc=?", [doc.id])?;
        tx.execute("DELETE FROM docs WHERE id=?", [doc.id])?;
    }

    // Drain each small parse wave directly into SQLite, then release its HTML
    // and parsed links. The peak cannot grow with the number of documents.
    let mut jobs = jobs.into_iter().peekable();
    while jobs.peek().is_some() {
        let budget = resources.available_memory_bytes();
        let mut reserved = 0u64;
        let mut batch = Vec::new();
        while let Some((_, weight)) = jobs.peek() {
            if batch.len() >= resources.workers().saturating_mul(16)
                || (!batch.is_empty() && reserved.saturating_add(*weight) > budget / 2)
            {
                break;
            }
            reserved = reserved.saturating_add(*weight);
            batch.push(jobs.next().expect("pending HTML document"));
        }
        let parsed = resources.map(
            pool,
            batch,
            "check HTML document",
            |(file, id, old, path, expected, size)| {
                let mut bytes = Vec::new();
                fs::File::open(&path)
                    .with_context(|| format!("read HTML for check {file}"))?
                    .take(size.saturating_add(1))
                    .read_to_end(&mut bytes)?;
                ensure!(
                    bytes.len() as u64 == size && super::filesystem::digest(&bytes) == *expected,
                    "HTML changed during validation: {file}"
                );
                let facts = parse(&bytes).ok();
                let encoded = facts.as_ref().map(encode_facts).transpose()?;
                Ok((file, id, old, facts, encoded))
            },
        )?;
        let mut insert_anchor = tx.prepare("INSERT INTO anchors VALUES (?,?)")?;
        for (file, id, old, facts, encoded) in parsed {
            let hash = facts
                .as_ref()
                .map(|facts| {
                    serde_json::to_vec(&facts.anchors)
                        .map(|bytes| super::filesystem::digest(&bytes))
                })
                .transpose()?;
            if hash != old {
                changed_targets.insert(file.to_owned());
                tx.execute("DELETE FROM anchors WHERE doc=?", [id])?;
                if let Some(facts) = &facts {
                    for anchor in &facts.anchors {
                        insert_anchor.execute(params![id, anchor])?;
                    }
                }
            }
            tx.execute(
                "UPDATE docs SET anchors_hash=?,facts=? WHERE id=?",
                params![hash, encoded, id],
            )?;
            if facts.is_some() {
                documents.insert(file, id);
            }
        }
    }
    {
        let mut incoming = tx.prepare(
            "SELECT docs.id FROM refs JOIN docs ON docs.ref_set=refs.ref_set WHERE refs.target=?",
        )?;
        for target in changed_targets {
            for source in incoming.query_map([target], |row| row.get::<_, i64>(0))? {
                dirty.insert(source?);
            }
        }
    }

    let mut shared_links = HashMap::new();
    let mut shared_bytes = 0usize;
    let mut admitted = 0u64;
    for &id in &dirty {
        let (size, compressed_size): (i64, Option<i64>) = tx.query_row(
            "SELECT html_size,length(facts) FROM docs WHERE id=?",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let size = u64::try_from(size).map_err(|_| rusqlite::Error::InvalidQuery)?;
        if compressed_size.is_some_and(|length| {
            length < 0
                || length as u64 > size.saturating_mul(8).saturating_add(super::resources::MIB)
        }) {
            return Err(rusqlite::Error::InvalidQuery.into());
        }
        // Sequential validation owns one document at a time. Admit a
        // bounded wave of allocations before resampling the system budget.
        let estimate = size.saturating_mul(5).saturating_add(super::resources::MIB);
        if estimate > admitted {
            let headroom = resources.available_memory_bytes();
            if estimate > headroom {
                resources.require_memory(estimate, "validate cached HTML")?;
                admitted = estimate;
            } else {
                admitted = headroom.min(64 * super::resources::MIB).max(estimate);
            }
        }
        admitted -= estimate;
        let (original, encoded): (String, Option<Vec<u8>>) =
            tx.query_row("SELECT url,facts FROM docs WHERE id=?", [id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        let mut ref_set = None;
        let mut warnings = Vec::new();
        let mut omitted = 0;
        let mut unique = BTreeSet::new();
        if let Some(encoded) = encoded {
            let facts = decode_facts(&encoded, size)?;
            if facts.version != FACTS_VERSION {
                return Err(rusqlite::Error::InvalidQuery.into());
            }
            let original = url::Url::parse(&original)?;
            let base = facts
                .base
                .as_ref()
                .and_then(|href| original.join(href).ok())
                .unwrap_or(original.clone());
            let mut targets = BTreeSet::new();
            for link in facts.links {
                let shared = link.target.starts_with('/')
                    && !link.target.starts_with("//")
                    && base.origin() == context.base.origin();
                let key = (link.target.clone(), link.kind);
                let (paths, warning) = if shared && let Some(cached) = shared_links.get(&key) {
                    cached
                } else {
                    let result =
                        resolve(context, &files, &deferred, &documents, &tx, &base, &link)?;
                    let bytes =
                        link.target.len() + result.0.iter().map(String::len).sum::<usize>() + 256;
                    if shared && shared_links.len() < 4096 && shared_bytes + bytes <= 1024 * 1024 {
                        shared_bytes += bytes;
                        shared_links.entry(key).or_insert(result)
                    } else {
                        targets.extend(result.0);
                        if let Some(warning) = result.1 {
                            add_warning(
                                &mut warnings,
                                &mut unique,
                                &mut omitted,
                                format!("{warning} in {} -> {}", original.path(), link.target),
                            );
                        }
                        continue;
                    }
                };
                targets.extend(paths.iter().cloned());
                if let Some(warning) = warning {
                    add_warning(
                        &mut warnings,
                        &mut unique,
                        &mut omitted,
                        format!("{warning} in {} -> {}", original.path(), link.target),
                    );
                }
            }
            // Pages with identical dependencies (for example shared navigation)
            // point to one set of reverse edges instead of repeating each edge.
            let hash = super::filesystem::digest(&serde_json::to_vec(&targets)?);
            let existing: Option<i64> = tx
                .query_row("SELECT id FROM ref_sets WHERE hash=?", [&hash], |row| {
                    row.get(0)
                })
                .optional()?;
            ref_set = Some(if let Some(existing) = existing {
                existing
            } else {
                tx.execute("INSERT INTO ref_sets(hash) VALUES (?)", [&hash])?;
                let set = tx.last_insert_rowid();
                let mut insert = tx.prepare("INSERT INTO refs VALUES (?,?)")?;
                for target in targets {
                    insert.execute(params![target, set])?;
                }
                set
            });
        }
        tx.execute(
            "UPDATE docs SET warnings=?,ref_set=? WHERE id=?",
            params![serde_json::to_string(&(warnings, omitted))?, ref_set, id],
        )?;
    }
    tx.execute_batch("
        DELETE FROM refs WHERE ref_set IN (SELECT id FROM ref_sets WHERE NOT EXISTS (SELECT 1 FROM docs WHERE docs.ref_set=ref_sets.id));
        DELETE FROM ref_sets WHERE NOT EXISTS (SELECT 1 FROM docs WHERE docs.ref_set=ref_sets.id);
    ")?;
    let mut warnings = BTreeSet::new();
    let mut omitted = 0;
    {
        let mut saved = tx.prepare("SELECT warnings FROM docs ORDER BY path")?;
        let mut rows = saved.query([])?;
        while let Some(row) = rows.next()? {
            let (messages, extra): (Vec<String>, usize) =
                serde_json::from_str(&row.get::<_, String>(0)?)?;
            for message in messages {
                if warnings.len() < MAX_WARNINGS {
                    warnings.insert(message);
                } else {
                    omitted += 1;
                }
            }
            omitted += extra;
        }
    }
    tx.commit()?;
    let mut warnings: Vec<_> = warnings.into_iter().collect();
    if omitted > 0 {
        warnings.push(format!("{omitted} additional link/asset warnings omitted"));
    }
    Ok((documents.len(), dirty.len(), warnings))
}

// Once a document has produced 100 distinct messages, the global set must
// reach the same limit. Only its remaining warning count is needed.
fn add_warning(
    warnings: &mut Vec<String>,
    unique: &mut BTreeSet<String>,
    omitted: &mut usize,
    message: String,
) {
    if unique.len() < MAX_WARNINGS {
        unique.insert(message.clone());
        warnings.push(message);
    } else {
        *omitted += 1;
    }
}

fn resolve(
    context: &CheckContext<'_>,
    files: &BTreeSet<String>,
    deferred: &BTreeSet<&str>,
    documents: &BTreeMap<&str, i64>,
    db: &Connection,
    base: &url::Url,
    link: &Link,
) -> Result<(Vec<String>, Option<&'static str>)> {
    let Ok(url) = base.join(&link.target) else {
        return Ok((Vec::new(), None));
    };
    if !matches!(url.scheme(), "http" | "https") || url.origin() != context.base.origin() {
        return Ok((Vec::new(), None));
    }
    let path = url.path();
    if path == "/api" || path.starts_with("/api/") {
        return Ok((Vec::new(), None));
    }
    let mut paths = candidates(path);
    let warning = if let Some(output) = paths.iter().find(|path| files.contains(*path)) {
        if let Some(fragment) = url.fragment().filter(|f| !f.is_empty())
            && let Some(&id) = documents.get(output.as_str())
            && let Ok(anchor) = percent_encoding::percent_decode_str(fragment).decode_utf8()
            && !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM anchors WHERE doc=? AND anchor=?)",
                params![id, anchor.as_ref()],
                |row| row.get::<_, bool>(0),
            )?
        {
            Some("missing anchor")
        } else {
            None
        }
    } else {
        let redirect = redirects::key(path);
        if let Some(key) = &redirect {
            paths.push(format!("/redirect{key}"));
        }
        let deferred_path = path.trim_start_matches('/');
        paths.push(format!("/deferred/{deferred_path}"));
        if redirect.is_some_and(|key| context.redirects.contains_key(&key))
            || deferred.contains(deferred_path)
            || context
                .runtime
                .iter()
                .any(|route| route.match_path(path).is_some())
            || (link.kind == LinkKind::Fragment
                && !path
                    .rsplit('/')
                    .next()
                    .is_some_and(crate::routing::is_fragment_file))
        {
            None
        } else {
            Some(match link.kind {
                LinkKind::Link => "broken link",
                LinkKind::Asset => "missing asset",
                LinkKind::Fragment => "missing HTMX fragment",
            })
        }
    };
    Ok((paths, warning))
}
