//! Progressive HTML: an already-rendered shell and independent fragment GETs.
use anyhow::Result;
use lol_html::{RewriteStrSettings, element, html_content::ContentType, rewrite_str};
pub(crate) const SCRIPT: &[u8] = include_bytes!("deferred.js");
pub(crate) fn path() -> String {
    format!("_next-rust/deferred-{}.js", crate::build::digest(SCRIPT))
}
pub(crate) fn decorate(html: String) -> Result<String> {
    if !html.contains("data-tisser-deferred=") {
        return Ok(html);
    }
    let tag = format!("<script src=\"/{}\" defer></script>", path());
    let mut inserted = false;
    let mut html = rewrite_str(
        &html,
        RewriteStrSettings::new().append_element_content_handler(element!("head", |element| {
            if !inserted {
                element.append(&tag, ContentType::Html);
                inserted = true;
            }
            Ok(())
        })),
    )?;
    if !inserted {
        html.push_str(&tag);
    }
    Ok(html)
}
