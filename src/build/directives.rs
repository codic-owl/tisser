//! First-line rendering declarations and layout inheritance.
use super::{filesystem::hash_json, manifest::Sources};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) enum Mode {
    Static,
    Incremental { revalidate: Option<u64> },
    Server,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct Declaration {
    pub mode: Mode,
    pub source: String,
}

fn parse(name: &str, text: &str) -> Result<Option<Mode>> {
    let mut offset = 0;
    let mut declared = None;
    while let Some(relative) = text[offset..].find('{') {
        let start = offset + relative;
        let rest = &text[start..];
        if let Some(comment) = rest.strip_prefix("{#") {
            let end = comment.find("#}");
            let body = end.map_or(comment, |end| &comment[..end]);
            let body = body
                .trim_start_matches(['-', '+'])
                .trim_end_matches(['-', '+']);
            let mut words = body.split_whitespace();
            if words
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case("use"))
            {
                let line = text[..start].bytes().filter(|&b| b == b'\n').count() + 1;
                let end = end.with_context(|| {
                    format!("app/{name}:{line}: unterminated rendering directive")
                })?;
                let full = &rest[..end + 4];
                ensure!(
                    line == 1
                        && declared.is_none()
                        && text.lines().next().is_some_and(|line| line.trim() == full),
                    "app/{name}:{line}: rendering directive must occupy the first line"
                );
                ensure!(
                    name.rsplit('/').next().is_some_and(
                        |name| name == "layout.html" || crate::routing::is_endpoint_file(name)
                    ) || crate::api::is_json_source(name),
                    "app/{name}:1: rendering directive requires page.html, a fragment, layout.html or an API response.json"
                );
                declared = Some(parse_mode(name, words)?);
            }
            offset = end.map_or(text.len(), |end| start + end + 4);
        } else if rest.starts_with("{%") || rest.starts_with("{{") {
            // Skip text inside expressions and statements; comments in quoted
            // template strings and raw blocks are literal examples.
            let tag = &rest[..2];
            let close = if tag == "{%" { "%}" } else { "}}" };
            let Some(end) = tag_end(&rest[2..], close) else {
                break;
            };
            offset = start + 2 + end + 2;
            if tag == "{%" && block_name(&rest[2..2 + end]) == "raw" {
                offset = skip_raw(text, offset);
            }
        } else {
            offset = start + 1;
        }
    }
    Ok(declared)
}

fn parse_mode<'a>(name: &str, mut words: impl Iterator<Item = &'a str>) -> Result<Mode> {
    let mode = match words.next() {
        Some("static") => Mode::Static,
        Some("server") => Mode::Server,
        Some("incremental") => {
            let revalidate = words
                .next()
                .map(|option| {
                    let seconds = option
                        .strip_prefix("revalidate=")
                        .context("expected revalidate=<seconds>")?
                        .parse::<u64>()?;
                    ensure!(
                        (1..=31_536_000).contains(&seconds),
                        "invalid revalidation interval"
                    );
                    Ok(seconds)
                })
                .transpose()
                .with_context(|| format!("app/{name}:1"))?;
            Mode::Incremental { revalidate }
        }
        _ => anyhow::bail!("app/{name}:1: unknown rendering directive"),
    };
    ensure!(
        words.next().is_none(),
        "app/{name}:1: unexpected rendering directive option"
    );
    Ok(mode)
}

fn block_name(value: &str) -> &str {
    value.trim_matches(['-', '+']).trim()
}

fn tag_end(text: &str, close: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut quote = None;
    let mut cursor = 0;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        if let Some(delimiter) = quote {
            if byte == b'\\' {
                cursor += 2;
                continue;
            } else if byte == delimiter {
                quote = None;
            }
        } else if matches!(byte, b'\'' | b'"') {
            quote = Some(byte);
        } else if bytes[cursor..].starts_with(close.as_bytes()) {
            return Some(cursor);
        }
        cursor += 1;
    }
    None
}

fn skip_raw(text: &str, mut offset: usize) -> usize {
    while let Some(relative) = text[offset..].find("{%") {
        let start = offset + relative + 2;
        let Some(end) = text[start..].find("%}") else {
            break;
        };
        offset = start + end + 2;
        if block_name(&text[start..start + end]) == "endraw" {
            return offset;
        }
    }
    text.len()
}

pub(super) fn apply(sources: &mut Sources) -> Result<()> {
    let mut declared = BTreeMap::new();
    for (name, source) in sources.iter() {
        if let Some(mode) = parse(name, &source.text)? {
            declared.insert(
                name.clone(),
                Declaration {
                    mode,
                    source: name.clone(),
                },
            );
        }
    }
    for (name, source) in sources.iter_mut() {
        if crate::api::is_json_source(name) {
            source.declaration = declared.get(name).cloned();
            continue;
        }
        let parts: Vec<_> = name.split('/').collect();
        if !parts
            .last()
            .is_some_and(|name| *name == "layout.html" || crate::routing::is_endpoint_file(name))
        {
            continue;
        }
        let mut inherited: Option<Declaration> = None;
        for depth in 0..parts.len() {
            let layout = if depth == 0 {
                "layout.html".to_owned()
            } else {
                format!("{}/layout.html", parts[..depth].join("/"))
            };
            if let Some(declaration) = declared.get(&layout) {
                inherit(&mut inherited, declaration)?;
            }
        }
        if let Some(declaration) = declared.get(name) {
            inherit(&mut inherited, declaration)?;
        }
        if let Some(declaration) = inherited {
            // A fragment can inherit a mode from a layout it never renders.
            // Make that effective mode part of every tracked template identity.
            source.hash = hash_json(&(&source.hash, &declaration))?;
            source.declaration = Some(declaration);
        }
    }
    Ok(())
}

fn inherit(current: &mut Option<Declaration>, next: &Declaration) -> Result<()> {
    if let Some(previous) = current
        && previous.mode == Mode::Server
        && next.mode != Mode::Server
    {
        anyhow::bail!(
            "app/{}:1: shared rendering mode conflicts with server-only layout app/{}:1",
            next.source,
            previous.source
        );
    }
    *current = Some(next.clone());
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    Static,
    Incremental,
    Server,
}
impl Access {
    pub(super) fn allows(self, mode: Mode) -> bool {
        match mode {
            Mode::Static => true,
            Mode::Incremental { .. } => self != Self::Static,
            Mode::Server => self == Self::Server,
        }
    }
}
