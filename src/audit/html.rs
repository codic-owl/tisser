use super::{Report, excluded_html, local_file, valid_url};
use crate::{metadata::robots_noindex, redirects::file_url};
use anyhow::{Context, Result, ensure};
use lol_html::{RewriteStrSettings, element, rewrite_str, text};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};
use url::Url;

pub(super) struct Page {
    pub url: Url,
    pub canonical: Option<Url>,
    pub noindex: bool,
}

pub(super) fn scan(
    dist: &Path,
    files: &BTreeSet<String>,
    site_origin: Option<&Url>,
    trailing_slash: bool,
    report: &mut Report,
) -> Result<BTreeMap<String, Page>> {
    let fallback = Url::parse("https://next-rust.invalid/").expect("internal content origin");
    let base = site_origin.unwrap_or(&fallback);
    let mut pages = BTreeMap::new();
    let mut titles = BTreeMap::new();
    let mut descriptions = BTreeMap::new();
    for file in files
        .iter()
        .filter(|file| file.ends_with(".html") && !excluded_html(file))
    {
        let path = page_path(file, trailing_slash);
        let url = base.join(&path)?;
        let source = fs::read_to_string(dist.join(file))
            .with_context(|| format!("read rendered HTML {file:?}"))?;
        let head =
            Head::read(&source).with_context(|| format!("inspect rendered HTML {file:?}"))?;
        let canonical = if head.noindex {
            None
        } else {
            head.canonical(&url, report)
        };
        if !head.noindex
            && (site_origin.is_none()
                || canonical.as_ref().is_none_or(|target| {
                    target.origin() == url.origin() && target.path() == url.path()
                }))
        {
            check_field(&path, "title", &head.titles, &mut titles, report);
            check_field(
                &path,
                "meta description",
                &head.descriptions,
                &mut descriptions,
                report,
            );
        }
        pages.insert(
            file.clone(),
            Page {
                url,
                canonical,
                noindex: head.noindex,
            },
        );
    }
    report_duplicates("title", titles, report);
    report_duplicates("meta description", descriptions, report);

    for page in pages.values() {
        if let Some(target) = &page.canonical
            && target.origin() == base.origin()
        {
            match local_file(target, files) {
                Some(file) if pages.get(file).is_some_and(|target| target.noindex) => {
                    report.error(
                        "canonical-noindex",
                        page.url.path(),
                        format!("canonical target {} declares noindex", target.path()),
                    );
                }
                Some(file) if excluded_html(file) => {
                    report.error(
                        "canonical-non-page",
                        page.url.path(),
                        format!(
                            "canonical target {} is a fragment, error document, or framework file",
                            target.path()
                        ),
                    );
                }
                None => {
                    report.warn(
                        "unverified-canonical",
                        page.url.path(),
                        format!("canonical target {} has no file in dist/", target.path()),
                    );
                }
                _ => {}
            }
        }
    }
    Ok(pages)
}

fn page_path(file: &str, trailing_slash: bool) -> String {
    if file == "index.html" {
        return "/".into();
    }
    if let Some(directory) = file.strip_suffix("/index.html") {
        let mut path = file_url(directory);
        if trailing_slash {
            path.push('/');
        }
        path
    } else {
        file_url(file)
    }
}

fn check_field(
    path: &str,
    name: &str,
    values: &[String],
    groups: &mut BTreeMap<String, Vec<String>>,
    report: &mut Report,
) {
    if values.len() > 1 {
        report.warn(
            "multiple-meta-tags",
            path,
            format!("multiple {name} tags in the document head"),
        );
    }
    if let Some(value) = values.iter().find(|value| !value.trim().is_empty()) {
        let key = value
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        groups.entry(key).or_default().push(path.to_owned());
    } else {
        report.warn("missing-metadata", path, format!("missing or blank {name}"));
    }
}

fn report_duplicates(name: &str, groups: BTreeMap<String, Vec<String>>, report: &mut Report) {
    for routes in groups.values().filter(|routes| routes.len() > 1) {
        let examples = routes
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        report.warn(
            "duplicate-metadata",
            &routes[0],
            format!("{name} is shared by {} pages ({examples})", routes.len()),
        );
    }
}

#[derive(Default)]
struct Head {
    titles: Vec<String>,
    descriptions: Vec<String>,
    canonicals: Vec<String>,
    base: Option<String>,
    noindex: bool,
}

impl Head {
    fn read(source: &str) -> Result<Self> {
        let mut head = Self::default();
        let titles = RefCell::new(Vec::<String>::new());
        rewrite_str(
            source,
            RewriteStrSettings::new()
                .append_element_content_handler(element!("head title", |_| {
                    titles.borrow_mut().push(String::new());
                    Ok(())
                }))
                .append_element_content_handler(text!("head title", |chunk| {
                    if let Some(title) = titles.borrow_mut().last_mut() {
                        title.push_str(chunk.as_str());
                    }
                    Ok(())
                }))
                .append_element_content_handler(element!("head base[href]", |el| {
                    if head.base.is_none() {
                        head.base = el.get_attribute("href").map(|href| decode(&href));
                    }
                    Ok(())
                }))
                .append_element_content_handler(element!("head link[rel]", |el| {
                    let rel = el.get_attribute("rel").unwrap_or_default();
                    if decode(&rel)
                        .split_ascii_whitespace()
                        .any(|token| token.eq_ignore_ascii_case("canonical"))
                    {
                        head.canonicals
                            .push(decode(&el.get_attribute("href").unwrap_or_default()));
                    }
                    Ok(())
                }))
                .append_element_content_handler(element!("head meta[name]", |el| {
                    let name = decode(&el.get_attribute("name").unwrap_or_default());
                    if name.eq_ignore_ascii_case("description") {
                        head.descriptions
                            .push(decode(&el.get_attribute("content").unwrap_or_default()));
                    }
                    Ok(())
                }))
                .append_element_content_handler(element!("meta[name][content]", |el| {
                    let name =
                        decode(&el.get_attribute("name").unwrap_or_default()).to_ascii_lowercase();
                    if matches!(name.as_str(), "robots" | "googlebot" | "bingbot") {
                        head.noindex |= robots_noindex(&decode(
                            &el.get_attribute("content").unwrap_or_default(),
                        ));
                    }
                    Ok(())
                })),
        )?;
        head.titles = titles
            .into_inner()
            .iter()
            .map(|title| decode(title))
            .collect();
        Ok(head)
    }

    fn canonical(&self, page: &Url, report: &mut Report) -> Option<Url> {
        let raw = match self.canonicals.as_slice() {
            [] => {
                report.warn(
                    "missing-canonical",
                    page.path(),
                    "no canonical link in the document head",
                );
                return None;
            }
            [url] => url.trim(),
            _ => {
                report.error(
                    "multiple-canonicals",
                    page.path(),
                    "multiple canonical links in the document head",
                );
                return None;
            }
        };
        let base = self.base.as_deref().and_then(|href| page.join(href).ok());
        let resolve = || -> Result<Url> {
            ensure!(
                !raw.is_empty() && !raw.contains('\\') && !raw.chars().any(char::is_whitespace)
            );
            let target = base.as_ref().unwrap_or(page).join(raw)?;
            ensure!(valid_url(&target));
            Ok(target)
        };
        match resolve() {
            Ok(target) => {
                if Url::parse(raw).is_err() {
                    report.warn(
                        "relative-canonical",
                        page.path(),
                        "prefer an absolute canonical URL",
                    );
                }
                Some(target)
            }
            Err(_) => {
                report.error(
                    "invalid-canonical",
                    page.path(),
                    "expected an HTTP(S) canonical URL without credentials or a fragment",
                );
                None
            }
        }
    }
}

fn decode(value: &str) -> String {
    html_escape::decode_html_entities(value).into_owned()
}
