//! Metadata inheritance and HTML head generation for both build-time and runtime pages.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use url::Url;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Metadata {
    pub title: Option<String>,
    pub title_template: Option<String>,
    pub description: Option<String>,
    pub canonical: Option<String>,
    pub robots: Option<String>,
    pub open_graph: Option<OpenGraph>,
    pub twitter: Option<Twitter>,
    pub icons: Option<Vec<String>>,
    pub structured_data: Option<Value>,
    pub sitemap: Option<bool>,
    pub last_modified: Option<String>,
    pub sitemap_initial_last_modified: Option<String>,
    pub sitemap_images: Option<Vec<String>>,
    pub sitemap_alternates: Option<BTreeMap<String, String>>,
    pub sitemap_priority: Option<f64>,
    pub sitemap_changefreq: Option<SitemapFrequency>,
    pub prefetch: Option<bool>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SitemapFrequency {
    Always,
    Hourly,
    Daily,
    Weekly,
    Monthly,
    Yearly,
    Never,
}
impl SitemapFrequency {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Hourly => "hourly",
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
            Self::Yearly => "yearly",
            Self::Never => "never",
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OpenGraph {
    pub title: Option<String>,
    pub description: Option<String>,
    pub image: Option<String>,
    pub image_alt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_type: Option<String>,
    pub url: Option<String>,
    pub kind: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Twitter {
    pub card: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub image: Option<String>,
}

macro_rules! merge_fields { ($target:expr, $source:expr, $($field:ident),+ $(,)?) => { $(if $source.$field.is_some() { $target.$field = $source.$field; })+ }; }

impl Metadata {
    pub fn merge(&mut self, mut child: Self) {
        if let Some(og) = child.open_graph.take() {
            let target = self.open_graph.get_or_insert_default();
            // An inherited caption describes the old image, not its replacement.
            if og.image.is_some() && og.image != target.image {
                target.image_alt = None;
                target.image_width = None;
                target.image_height = None;
                target.image_type = None;
            }
            merge_fields!(
                target,
                og,
                title,
                description,
                image,
                image_alt,
                image_width,
                image_height,
                image_type,
                url,
                kind
            );
        }
        if let Some(twitter) = child.twitter.take() {
            let target = self.twitter.get_or_insert_default();
            merge_fields!(target, twitter, card, title, description, image);
        }
        merge_fields!(
            self,
            child,
            title,
            title_template,
            description,
            canonical,
            robots,
            icons,
            structured_data,
            sitemap,
            last_modified,
            sitemap_initial_last_modified,
            sitemap_images,
            sitemap_alternates,
            sitemap_priority,
            sitemap_changefreq,
            prefetch
        );
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(template) = &self.title_template {
            ensure!(
                template.contains("%s"),
                "metadata.title_template must contain %s"
            );
        }
        for date in [&self.last_modified, &self.sitemap_initial_last_modified]
            .into_iter()
            .flatten()
        {
            ensure!(
                valid_sitemap_date(date),
                "metadata.last_modified must be YYYY-MM-DD or RFC3339"
            );
        }
        if let Some(priority) = self.sitemap_priority {
            ensure!(
                priority.is_finite() && (0.0..=1.0).contains(&priority),
                "metadata.sitemap_priority must be 0..=1"
            );
        }
        Ok(())
    }

    /// Sitemap decisions/data belong to the page (or an explicitly configured
    /// parameterized template), not implicitly to every descendant layout.
    pub(crate) fn clear_sitemap_entry_fields(&mut self) {
        self.sitemap = None;
        self.last_modified = None;
        self.sitemap_initial_last_modified = None;
        self.sitemap_images = None;
        self.sitemap_alternates = None;
        self.sitemap_priority = None;
        self.sitemap_changefreq = None;
    }

    /// Apply inherited metadata, route data and optional Rust hook output, then resolve URLs.
    pub(crate) fn resolve(
        mut self,
        base: Option<&Url>,
        route: &str,
        auto_canonical: bool,
    ) -> Result<Self> {
        self.validate()?;
        if let Some(title) = &mut self.title
            && let Some(template) = self.title_template.take()
        {
            *title = template.replace("%s", title);
        }
        if self.canonical.is_none() && auto_canonical && base.is_some() {
            self.canonical = Some(route.to_owned());
        }
        resolve_url(&mut self.canonical, base)?;
        if let Some(og) = &mut self.open_graph {
            if og.title.is_none() {
                og.title = self.title.clone();
            }
            if og.description.is_none() {
                og.description = self.description.clone();
            }
            if og.url.is_none() {
                og.url = self.canonical.clone();
            }
            resolve_url(&mut og.image, base)?;
            resolve_url(&mut og.url, base)?;
        }
        if let Some(twitter) = &mut self.twitter {
            if twitter.title.is_none() {
                twitter.title = self.title.clone();
            }
            if twitter.description.is_none() {
                twitter.description = self.description.clone();
            }
            resolve_url(&mut twitter.image, base)?;
        }
        if let Some(icons) = &mut self.icons {
            for icon in icons {
                let mut href = Some(icon.clone());
                resolve_url(&mut href, base)?;
                *icon = href.expect("present icon");
            }
        }
        Ok(self)
    }

    pub(crate) fn indexable(&self) -> bool {
        self.sitemap != Some(false) && !self.noindex()
    }
    pub(crate) fn noindex(&self) -> bool {
        self.robots.as_deref().is_some_and(robots_noindex)
    }

    pub(crate) fn tags(&self) -> String {
        let mut html = String::new();
        if let Some(title) = &self.title {
            html.push_str(&format!("<title>{}</title>\n", escape(title)));
        }
        meta(
            &mut html,
            "name",
            "description",
            self.description.as_deref(),
        );
        meta(&mut html, "name", "robots", self.robots.as_deref());
        if let Some(url) = &self.canonical {
            html.push_str(&format!(
                "<link rel=\"canonical\" href=\"{}\">\n",
                escape(url)
            ));
        }
        if let Some(og) = &self.open_graph {
            for (key, value) in [
                ("og:title", &og.title),
                ("og:description", &og.description),
                ("og:image", &og.image),
                ("og:image:alt", &og.image_alt),
                ("og:image:type", &og.image_type),
                ("og:url", &og.url),
                ("og:type", &og.kind),
            ] {
                meta(&mut html, "property", key, value.as_deref());
            }
            for (key, value) in [
                ("og:image:width", og.image_width),
                ("og:image:height", og.image_height),
            ] {
                if let Some(value) = value {
                    meta(&mut html, "property", key, Some(&value.to_string()));
                }
            }
        }
        if let Some(twitter) = &self.twitter {
            for (key, value) in [
                ("twitter:card", &twitter.card),
                ("twitter:title", &twitter.title),
                ("twitter:description", &twitter.description),
                ("twitter:image", &twitter.image),
            ] {
                meta(&mut html, "name", key, value.as_deref());
            }
        }
        if let Some(icons) = &self.icons {
            for icon in icons {
                html.push_str(&format!("<link rel=\"icon\" href=\"{}\">\n", escape(icon)));
            }
        }
        if let Some(value) = &self.structured_data {
            let json = value
                .to_string()
                .replace('<', "\\u003c")
                .replace('>', "\\u003e")
                .replace('&', "\\u0026");
            html.push_str(&format!(
                "<script type=\"application/ld+json\">{json}</script>\n"
            ));
        }
        html
    }

    pub(crate) fn overrides(
        &self,
        tag: &str,
        name: Option<&str>,
        property: Option<&str>,
        rel: Option<&str>,
    ) -> bool {
        match tag {
            "title" => self.title.is_some(),
            "meta" => match (name, property) {
                (Some("description"), _) => self.description.is_some(),
                (Some("robots"), _) => self.robots.is_some(),
                (_, Some(p)) if p.starts_with("og:") => {
                    self.open_graph.as_ref().is_some_and(|og| match p {
                        "og:title" => og.title.is_some(),
                        "og:description" => og.description.is_some(),
                        "og:image" => og.image.is_some(),
                        "og:image:alt" => og.image_alt.is_some() || og.image.is_some(),
                        "og:image:width" => og.image_width.is_some() || og.image.is_some(),
                        "og:image:height" => og.image_height.is_some() || og.image.is_some(),
                        "og:image:type" => og.image_type.is_some() || og.image.is_some(),
                        "og:url" => og.url.is_some(),
                        "og:type" => og.kind.is_some(),
                        _ => false,
                    })
                }
                (Some(n), _) if n.starts_with("twitter:") => {
                    self.twitter.as_ref().is_some_and(|twitter| match n {
                        "twitter:card" => twitter.card.is_some(),
                        "twitter:title" => twitter.title.is_some(),
                        "twitter:description" => twitter.description.is_some(),
                        "twitter:image" => twitter.image.is_some(),
                        _ => false,
                    })
                }
                _ => false,
            },
            "link" => match rel {
                Some("canonical") => self.canonical.is_some(),
                Some("icon") => self.icons.is_some(),
                _ => false,
            },
            _ => false,
        }
    }
}

fn resolve_url(value: &mut Option<String>, base: Option<&Url>) -> Result<()> {
    let Some(input) = value.as_ref() else {
        return Ok(());
    };
    if input.starts_with('/')
        && !input.starts_with("//")
        && !input.contains('\\')
        && !input.chars().any(char::is_control)
    {
        if let Some(base) = base {
            *value = Some(base.join(input)?.to_string());
        }
        return Ok(());
    }
    let parsed = Url::parse(input).with_context(|| {
        format!("metadata URL must be absolute HTTP(S) or root-relative: {input}")
    })?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some()
            && parsed.username().is_empty()
            && parsed.password().is_none(),
        "invalid metadata URL scheme or credentials"
    );
    *value = Some(parsed.to_string());
    Ok(())
}

pub(crate) fn valid_sitemap_date(date: &str) -> bool {
    let bytes = date.as_bytes();
    let padded = bytes.len() >= 10
        && bytes[..10].iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        });
    if !padded {
        return false;
    }
    if bytes.len() == 10 {
        time::Date::parse(
            date,
            time::macros::format_description!("[year]-[month]-[day]"),
        )
        .is_ok()
    } else {
        bytes.get(10) == Some(&b'T')
            && time::OffsetDateTime::parse(date, &time::format_description::well_known::Rfc3339)
                .is_ok()
    }
}

pub(crate) fn robots_noindex(value: &str) -> bool {
    value
        .split(|c: char| c == ',' || c.is_ascii_whitespace())
        .any(|v| v.eq_ignore_ascii_case("noindex") || v.eq_ignore_ascii_case("none"))
}

pub(crate) fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
fn meta(html: &mut String, attr: &str, key: &str, value: Option<&str>) {
    if let Some(value) = value {
        html.push_str(&format!(
            "<meta {attr}=\"{key}\" content=\"{}\">\n",
            escape(value)
        ));
    }
}
