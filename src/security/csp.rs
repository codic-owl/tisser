//! Only explicitly marked, literal, application-authored scripts may extend CSP.
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use lol_html::{RewriteStrSettings, element, rewrite_str, text};
use sha2::{Digest, Sha256};
use std::{cell::RefCell, collections::BTreeSet, rc::Rc};

const MAX_HASHES: usize = 128;
fn hash(script: &str) -> String {
    // HTML parsers normalize CRLF and standalone CR to LF.
    let script = script.replace("\r\n", "\n").replace('\r', "\n");
    format!(
        "'sha256-{}'",
        STANDARD.encode(Sha256::digest(script.as_bytes()))
    )
}

fn scripts(html: &str, literal: bool) -> Result<BTreeSet<String>> {
    if !html.match_indices(['d', 'D']).any(|(i, _)| {
        html.as_bytes()
            .get(i..i + 15)
            .is_some_and(|w| w.eq_ignore_ascii_case(b"data-tisser-csp"))
    }) {
        return Ok(BTreeSet::new());
    }
    #[derive(Default)]
    struct State {
        current: Option<String>,
        hashes: BTreeSet<String>,
    }
    let state = Rc::new(RefCell::new(State::default()));
    let start = state.clone();
    let content = state.clone();
    macro_rules! require {
        ($condition:expr, $message:literal $(,)?) => {
            if !$condition {
                return Err($message.into());
            }
        };
    }
    rewrite_str(
        html,
        RewriteStrSettings::new()
            .append_element_content_handler(element!("script[data-tisser-csp]", move |el| {
                require!(
                    el.get_attribute("data-tisser-csp").as_deref() == Some("hash")
                        && !el.has_attribute("src")
                        && !el.has_attribute("nonce"),
                    "CSP marker must approve an inline script without src or nonce"
                );
                require!(start.borrow().current.is_none(), "nested CSP script");
                start.borrow_mut().current = Some(String::new());
                let end = start.clone();
                let handler: lol_html::EndTagHandler<'static> = Box::new(move |_| {
                    let mut state = end.borrow_mut();
                    let script = state.current.take().context("missing CSP script")?;
                    require!(!script.contains('\0'), "invalid marked script");
                    if literal {
                        require!(
                            !["{{", "{%", "{#"]
                                .iter()
                                .any(|marker| script.contains(marker)),
                            "CSP-approved scripts must be literal, not template expressions"
                        );
                    }
                    state.hashes.insert(hash(&script));
                    require!(state.hashes.len() <= MAX_HASHES, "too many CSP hashes");
                    Ok(())
                });
                el.on_end_tag(handler)?;
                Ok(())
            }))
            .append_element_content_handler(text!("script[data-tisser-csp]", move |chunk| {
                if let Some(script) = content.borrow_mut().current.as_mut() {
                    require!(
                        script.len().saturating_add(chunk.as_str().len()) <= 64 * 1024,
                        "marked CSP script exceeds 64 KiB"
                    );
                    script.push_str(chunk.as_str());
                }
                Ok(())
            })),
    )
    .map_err(|error| anyhow::anyhow!("{error}"))?;
    let mut state = state.borrow_mut();
    ensure!(state.current.is_none(), "unclosed CSP-approved script");
    Ok(std::mem::take(&mut state.hashes))
}

pub(crate) fn collect_hashes<'a>(
    sources: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<BTreeSet<String>> {
    let mut approved = BTreeSet::new();
    for (name, source) in sources {
        approved.extend(scripts(source, true).with_context(|| format!("CSP approval in {name}"))?);
        ensure!(approved.len() <= MAX_HASHES, "too many CSP hashes");
    }
    Ok(approved)
}
pub(crate) fn validate_html(html: &str, approved: &BTreeSet<String>) -> Result<()> {
    ensure!(
        scripts(html, false)?.is_subset(approved),
        "rendered CSP script differs from approved literal source"
    );
    Ok(())
}
pub(super) fn extend_policy(policy: &str, hashes: &BTreeSet<String>) -> Result<String> {
    ensure!(
        hashes.len() <= MAX_HASHES
            && hashes.iter().all(|value| {
                value
                    .strip_prefix("'sha256-")
                    .and_then(|s| s.strip_suffix('\''))
                    .and_then(|s| STANDARD.decode(s).ok())
                    .is_some_and(|bytes| bytes.len() == 32)
            }),
        "invalid approved CSP hashes"
    );
    ensure!(
        !policy.contains(','),
        "CSP hash approval requires a single policy"
    );
    let mut directives: Vec<Vec<String>> = policy
        .split(';')
        .map(|part| {
            part.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .filter(|part| !part.is_empty())
        .collect();
    for name in ["default-src", "script-src", "script-src-elem"] {
        ensure!(
            directives
                .iter()
                .filter(|part| part[0].eq_ignore_ascii_case(name))
                .count()
                <= 1,
            "duplicate CSP directive {name}"
        );
    }
    if !directives
        .iter()
        .any(|part| part[0].eq_ignore_ascii_case("script-src"))
    {
        let mut script = directives
            .iter()
            .find(|part| part[0].eq_ignore_ascii_case("default-src"))
            .cloned()
            .context("CSP hash approval requires script-src or default-src")?;
        script[0] = "script-src".into();
        directives.push(script);
    }
    for part in &mut directives {
        if part[0].eq_ignore_ascii_case("script-src")
            || part[0].eq_ignore_ascii_case("script-src-elem")
        {
            part.retain(|token| !token.eq_ignore_ascii_case("'none'"));
            for hash in hashes {
                if !part.contains(hash) {
                    part.push(hash.clone());
                }
            }
        }
    }
    let policy = directives
        .into_iter()
        .map(|part| part.join(" "))
        .collect::<Vec<_>>()
        .join("; ");
    ensure!(policy.len() <= 16 * 1024, "CSP policy exceeds 16 KiB");
    Ok(policy)
}
