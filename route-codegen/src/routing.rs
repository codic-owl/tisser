//! Shared static route expansion and request-time pattern matching.
use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value};
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Segment {
    Literal(String),
    Named(String),
    CatchAll(String),
    OptionalCatchAll(String),
}

#[derive(Clone, Debug)]
pub struct RoutePattern {
    pattern: String,
    segments: Vec<Segment>,
}

pub fn valid_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

/// Named fragments share their route folder and its parameters and guards.
pub fn is_fragment_file(name: &str) -> bool {
    name == "fragment.html"
        || name
            .strip_prefix("fragment.")
            .and_then(|name| name.strip_suffix(".html"))
            .is_some_and(valid_segment)
}
pub fn is_endpoint_file(name: &str) -> bool {
    name == "page.html" || is_fragment_file(name)
}

/// Parenthesized directories organize layouts without adding URL segments.
pub fn is_route_group(part: &str) -> bool {
    part.starts_with('(') && part.ends_with(')') && valid_segment(&part[1..part.len() - 1])
}
impl RoutePattern {
    /// App-relative route folder, e.g. `docs/[...path]`.
    pub fn parse(pattern: &str) -> Result<Self> {
        let parts: Vec<_> = if pattern.is_empty() {
            Vec::new()
        } else {
            let raw: Vec<_> = pattern.split('/').collect();
            for part in &raw {
                if part.starts_with('(') || part.ends_with(')') {
                    ensure!(is_route_group(part), "invalid route group: {part}");
                }
            }
            raw.into_iter()
                .filter(|part| !is_route_group(part))
                .collect()
        };
        let mut names = BTreeSet::new();
        let mut segments = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            let segment = if let Some(name) = part
                .strip_prefix("[[...")
                .and_then(|s| s.strip_suffix("]]"))
            {
                Segment::OptionalCatchAll(name.to_owned())
            } else if let Some(name) = part.strip_prefix("[...").and_then(|s| s.strip_suffix(']')) {
                Segment::CatchAll(name.to_owned())
            } else if let Some(name) = part.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                Segment::Named(name.to_owned())
            } else {
                ensure!(valid_segment(part), "unsupported route segment: {part}");
                Segment::Literal((*part).to_owned())
            };
            if let Segment::Named(name)
            | Segment::CatchAll(name)
            | Segment::OptionalCatchAll(name) = &segment
            {
                ensure!(
                    valid_segment(name) && names.insert(name.clone()),
                    "invalid or duplicate route parameter: {name}"
                );
            }
            if matches!(segment, Segment::CatchAll(_) | Segment::OptionalCatchAll(_)) {
                ensure!(
                    i + 1 == parts.len(),
                    "catch-all parameters must be the last segment: {pattern}"
                );
            }
            segments.push(segment);
        }
        Ok(Self {
            pattern: pattern.to_owned(),
            segments,
        })
    }
    pub fn name(&self) -> &str {
        &self.pattern
    }
    pub fn is_dynamic(&self) -> bool {
        self.segments
            .iter()
            .any(|s| !matches!(s, Segment::Literal(_)))
    }
    pub fn collection_params(&self, value: &Value) -> Result<(String, Value)> {
        if let Value::String(slug) = value {
            let named: Vec<_> = self
                .segments
                .iter()
                .filter(|segment| !matches!(segment, Segment::Literal(_)))
                .collect();
            let [Segment::Named(name)] = named.as_slice() else {
                anyhow::bail!("slug shorthand requires exactly one named dynamic segment");
            };
            let row = Value::Object(Map::from_iter([(
                name.clone(),
                Value::String(slug.clone()),
            )]));
            self.expand(&row)
        } else {
            self.expand(value)
        }
    }
    /// Resolve one explicitly supplied row into its URL folder and parameter object.
    pub fn expand(&self, data: &Value) -> Result<(String, Value)> {
        let row = data.as_object().context("page data must be an object")?;
        let mut path = Vec::new();
        let mut params = Map::new();
        for segment in &self.segments {
            match segment {
                Segment::Literal(s) => path.push(s.clone()),
                Segment::Named(name) => {
                    let value = row
                        .get(name)
                        .and_then(Value::as_str)
                        .with_context(|| format!("missing string parameter {name}"))?;
                    ensure!(
                        valid_segment(value),
                        "invalid URL segment for {name}: {value}"
                    );
                    path.push(value.to_owned());
                    params.insert(name.clone(), Value::String(value.to_owned()));
                }
                Segment::CatchAll(name) | Segment::OptionalCatchAll(name) => {
                    let empty = Vec::new();
                    let optional = matches!(segment, Segment::OptionalCatchAll(_));
                    let values = match row.get(name) {
                        None | Some(Value::Null) if optional => &empty,
                        Some(Value::Array(values)) => values,
                        _ => anyhow::bail!("catch-all parameter {name} must be an array"),
                    };
                    ensure!(
                        (optional || !values.is_empty()) && values.len() <= 32,
                        "invalid catch-all length for {name}"
                    );
                    for value in values {
                        let value = value
                            .as_str()
                            .with_context(|| format!("catch-all {name} must contain strings"))?;
                        ensure!(
                            valid_segment(value),
                            "invalid URL segment for {name}: {value}"
                        );
                        path.push(value.to_owned());
                    }
                    params.insert(name.clone(), Value::Array(values.clone()));
                }
            }
        }
        let path = path.join("/");
        ensure!(path.len() <= 2048, "resolved route path is too long");
        Ok((path, Value::Object(params)))
    }
    /// Match a canonical or slashless HTTP path without decoding arbitrary filenames.
    pub fn match_path(&self, path: &str) -> Option<Value> {
        let parts = request_segments(path)?;
        self.match_segments(&parts)
    }
    pub fn match_segments(&self, parts: &[&str]) -> Option<Value> {
        let mut index = 0;
        let mut params = Map::new();
        for segment in &self.segments {
            match segment {
                Segment::Literal(s) => {
                    if parts.get(index)? != &s.as_str() {
                        return None;
                    }
                    index += 1;
                }
                Segment::Named(name) => {
                    params.insert(name.clone(), Value::String(parts.get(index)?.to_string()));
                    index += 1;
                }
                Segment::CatchAll(name) | Segment::OptionalCatchAll(name) => {
                    let rest = &parts[index..];
                    if rest.len() > 32
                        || (rest.is_empty() && matches!(segment, Segment::CatchAll(_)))
                    {
                        return None;
                    }
                    params.insert(
                        name.clone(),
                        Value::Array(
                            rest.iter()
                                .map(|s| Value::String((*s).to_owned()))
                                .collect(),
                        ),
                    );
                    index = parts.len();
                }
            }
        }
        (index == parts.len()).then_some(Value::Object(params))
    }
    /// Lexicographic specificity: fixed segment > named > catch-all > optional.
    pub fn specificity(&self) -> Vec<u8> {
        self.segments
            .iter()
            .map(|s| match s {
                Segment::Literal(_) => 3,
                Segment::Named(_) => 2,
                Segment::CatchAll(_) => 1,
                Segment::OptionalCatchAll(_) => 0,
            })
            .collect()
    }
    /// Axum registration paths and name-independent collision shapes.
    pub fn axum_paths(&self) -> Vec<(String, String)> {
        let mut route = String::new();
        let mut shape = String::new();
        let mut paths = Vec::new();
        for segment in &self.segments {
            if matches!(segment, Segment::OptionalCatchAll(_)) {
                paths.push((route.clone(), shape.clone()));
            }
            route.push('/');
            shape.push('/');
            match segment {
                Segment::Literal(s) => {
                    route.push_str(s);
                    shape.push_str(s);
                }
                Segment::Named(s) => {
                    route.push_str(&format!("{{{s}}}"));
                    shape.push_str("{}");
                }
                Segment::CatchAll(s) | Segment::OptionalCatchAll(s) => {
                    route.push_str(&format!("{{*{s}}}"));
                    shape.push_str("{*}");
                }
            }
        }
        paths.push((route, shape));
        paths
    }
    /// Parameter names alone cannot distinguish two runtime patterns.
    pub fn shape(&self) -> String {
        self.segments
            .iter()
            .map(|s| match s {
                Segment::Literal(s) => s.as_str(),
                Segment::Named(_) => "[]",
                Segment::CatchAll(_) => "[...]",
                Segment::OptionalCatchAll(_) => "[[...]]",
            })
            .collect::<Vec<_>>()
            .join("/")
    }
}

pub fn request_segments(path: &str) -> Option<Vec<&str>> {
    if path.len() > 2049 || !path.starts_with('/') {
        return None;
    }
    let inner = path.strip_prefix('/')?;
    let inner = inner.strip_suffix('/').unwrap_or(inner);
    if inner.is_empty() {
        return (path == "/").then(Vec::new);
    }
    let parts: Vec<_> = inner.split('/').collect();
    (parts.iter().all(|p| valid_segment(p)) && parts.len() <= 64).then_some(parts)
}

pub fn canonical_page(path: &str, trailing_slash: bool) -> String {
    if path.is_empty() {
        "/".to_owned()
    } else if trailing_slash {
        format!("/{path}/")
    } else {
        format!("/{path}")
    }
}

// Consumers use the source to invalidate incompatible rendered output.
#[doc(hidden)]
pub const SOURCE: &[u8] = include_bytes!("routing.rs");
