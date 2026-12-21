//! Support legacy pagers that read a query from an anchor after URL localization.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use lol_html::{RewriteStrSettings, element, html_content::ContentType, rewrite_str};
use url::Url;

use crate::html_attrs::decoded_attribute;
use crate::javascript::StaticString;
use crate::pathmap::{SiteMapper, relative_link};

/// Never reintroduce the original query or force an AJAX request. Let a working
/// handler run normally. On a TypeError, allow native clicks to follow the link
/// and give direct onclick() invocations (e.g. keyboard shortcuts) the same path.
const FALLBACK: &str = r#"<script data-wayback-paging>
window.addEventListener('load', function () {
	setTimeout(function () {
		document.querySelectorAll('a[data-wayback-page]').forEach(function (link) {
			var old = link.onclick, href = link.href;
			if (typeof old !== 'function' || link.origin !== location.origin || link.search) return;
			link.onclick = function (event) {
				try {
					return old.apply(this, arguments);
				} catch (error) {
					if (!(error instanceof TypeError) || this !== link || link.href !== href) throw error;
					if (!event) location.assign(href);
					return true;
				}
			};
		});
	}, 0);
});
</script>"#;

/// Require the legacy split('?')[1] idiom around an actual JavaScript literal.
/// A question mark in a comment, regex or unrelated string is insufficient.
pub(super) fn reads_click_query(source: &str, literals: &[StaticString]) -> bool {
    source.contains(".onclick")
        && source.contains(".href")
        && literals.iter().any(|literal| {
            if literal.value != "?" {
                return false;
            }
            let before = source[..literal.range.start].trim_end();
            let after = source[literal.range.end..].trim_start();
            before
                .strip_suffix('(')
                .is_some_and(|prefix| prefix.trim_end().ends_with(".split"))
                && after
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .take(4)
                    .eq(")[1]".chars())
        })
}

/// Match a single numeric page selector on a known local document.
fn page_base(mapper: &SiteMapper, original: &str, local: &Path) -> Option<PathBuf> {
    let mut url = Url::parse(original).ok()?;
    let (key, value) = url.query()?.split_once('=')?;
    if !matches!(key, "p" | "page")
        || value.is_empty()
        || !value.bytes().all(|c| c.is_ascii_digit())
        || !mapper.is_related_host(url.host_str()?)
        || url.port().is_some()
        || mapper.local_path_for_url(original, "text/html").ok()? != local
    {
        return None;
    }
    url.set_query(None);
    mapper.local_path_for_url(url.as_str(), "text/html").ok()
}

/// Maps a saved page to its unversioned path once per crawl. Different scripts
/// and anchors can then share the same proof of a static destination.
pub(super) fn pages(
    root: &Path,
    mapper: &SiteMapper,
    paths: &HashMap<String, PathBuf>,
) -> HashMap<PathBuf, PathBuf> {
    paths
        .iter()
        .filter_map(|(url, path)| {
            if !url.contains("?p=") && !url.contains("?page=") {
                return None;
            }
            let base = page_base(mapper, url, path)?;
            let file = root.join(path);
            if !file.is_file() {
                return None;
            }
            let text = std::fs::read_to_string(file).ok()?;
            if text.trim().is_empty() || crate::soft_redirect::is_unusable_html_capture(&text) {
                return None;
            }
            Some((path.clone(), base))
        })
        .collect()
}

/// Limit the guard to anchors already rewritten to a saved edition of this
/// document. A base tag or author-provided click handler requires its own semantics.
pub(super) fn guard(
    html: &str,
    page: &Path,
    pages: &HashMap<PathBuf, PathBuf>,
) -> Result<Option<String>> {
    let base = pages.get(page).map_or(page, PathBuf::as_path);
    let mut marked = false;
    let mut has_base = false;
    let mut body = false;
    let installed = html.contains("<script data-wayback-paging>");
    let updated = rewrite_str(
        html,
        RewriteStrSettings {
            element_content_handlers: vec![
                element!("base[href]", |_| {
                    has_base = true;
                    Ok(())
                }),
                element!("body", |element| {
                    if !installed && !body {
                        element.append(FALLBACK, ContentType::Html);
                    }
                    body = true;
                    Ok(())
                }),
                element!("a[href]", |element| {
                    if ["onclick", "download", "target", "data-wayback-page"]
                        .iter()
                        .any(|name| element.has_attribute(name))
                    {
                        return Ok(());
                    }
                    let Some(href) = decoded_attribute(element, "href") else {
                        return Ok(());
                    };
                    if !href.contains("__q_") || href.contains(['/', '?', '#', '\\']) {
                        return Ok(());
                    }
                    let target = page.with_file_name(&href);
                    if target != page
                        && pages.get(&target).is_some_and(|other| other == base)
                        && relative_link(page, &target) == href
                    {
                        element.set_attribute("data-wayback-page", "")?;
                        marked = true;
                    }
                    Ok(())
                }),
            ],
            ..RewriteStrSettings::default()
        },
    )?;
    Ok((marked && body && !has_base).then_some(updated))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A typical library that mentions onclick and queries must not trigger
    /// fallback injection unless it parses an href via the vulnerable idiom.
    #[test]
    fn requires_literal_query_access() {
        for (body, expected) in [
            (
                "a.onclick = function(){return a.href.split( '?' ) [ 1 ];}",
                true,
            ),
            (
                "a.onclick = function(){return a.href.split('#')[1] || '?';}",
                false,
            ),
            (
                "a.onclick = function(){return a.href;} // s.split('?')[1]",
                false,
            ),
            (
                "a.onclick = function(){return a.href.split('?')[0];}",
                false,
            ),
        ] {
            assert_eq!(
                reads_click_query(body, &crate::javascript::strings(body)),
                expected,
                "{body}"
            );
        }
    }
}
