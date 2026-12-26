//! Prepare newly rewritten pages for static display, after all recoverable URLs are local.
//! Archived programs are still untrusted. This is a presentation policy, not a sandbox.
use std::cell::Cell;

use anyhow::Result;
use lol_html::{RewriteStrSettings, element, html_content::ContentType, rewrite_str, text};
use url::Url;

use crate::html_attrs::{decoded_attribute, set_decoded_attribute};
use crate::javascript::{clean_network_calls, is_javascript_element, tracker_url};
use crate::link_validation::extract_meta_refresh_reference;

/// Keep local navigation, image galleries, fonts and styles. Prevent background loads
/// from live hosts and prevent forms from submitting visitor data.
pub const POLICY: &str = concat!(
    r#"<meta http-equiv="Content-Security-Policy" content="default-src 'self'; "#,
    "script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; ",
    "img-src 'self' data: blob:; media-src 'self' data: blob:; font-src 'self' data:; ",
    "connect-src 'self'; frame-src 'self'; object-src 'none'; form-action 'none'; ",
    r#"base-uri 'none'"><meta name="referrer" content="no-referrer">"#,
);

/// Only external automatic embeds are removed. Links to citations remain navigable.
fn external(value: &str) -> bool {
    let value = value.trim();
    value.starts_with("//")
        || Url::parse(value).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

/// Strip recognized beacons before execution and block remaining external subresources.
/// Inspect complete script text so the tokenizer cannot split a JavaScript expression.
pub(super) fn prepare_html(html: &str) -> Result<String> {
    let mut injected = false;
    let executable = Cell::new(false);
    let mut script = String::new();
    Ok(rewrite_str(
        html,
        RewriteStrSettings {
            element_content_handlers: vec![
                element!("*", |el| {
                    let name = el.tag_name();
                    if !injected && name != "html" {
                        if name == "head" {
                            el.prepend(POLICY, ContentType::Html);
                        } else {
                            el.before(POLICY, ContentType::Html);
                        }
                        injected = true;
                    }
                    if name == "script" {
                        executable.set(is_javascript_element(el) && !el.has_attribute("src"));
                    }
                    let src = decoded_attribute(el, "src").unwrap_or_default();
                    let href = decoded_attribute(el, "href").unwrap_or_default();
                    if tracker_url(&src)
                        || (matches!(name.as_str(), "frame" | "iframe" | "script")
                            && external(&src))
                        || (name == "link"
                            && (tracker_url(&href)
                                || decoded_attribute(el, "rel").is_some_and(|rel| {
                                    rel.split_ascii_whitespace().any(|token| {
                                        matches!(
                                            token.to_ascii_lowercase().as_str(),
                                            "dns-prefetch"
                                                | "preconnect"
                                                | "prerender"
                                                | "prefetch"
                                        )
                                    })
                                })))
                        || (name == "meta"
                            && decoded_attribute(el, "http-equiv")
                                .is_some_and(|v| v.eq_ignore_ascii_case("refresh"))
                            && decoded_attribute(el, "content")
                                .and_then(|v| extract_meta_refresh_reference(&v))
                                .is_some_and(|v| external(&v)))
                    {
                        el.remove();
                        return Ok(());
                    }
                    el.remove_attribute("ping");
                    let handlers: Vec<_> = el
                        .attributes()
                        .iter()
                        .map(|a| a.name())
                        .filter(|attr| attr.starts_with("on"))
                        .collect();
                    for handler in handlers {
                        if let Some(source) = decoded_attribute(el, &handler) {
                            let cleaned = clean_network_calls(&source);
                            if cleaned != source {
                                set_decoded_attribute(el, &handler, &cleaned)?;
                            }
                        }
                    }
                    Ok(())
                }),
                text!("script", |chunk| {
                    if executable.get() {
                        script.push_str(chunk.as_str());
                        if chunk.last_in_text_node() {
                            chunk.replace(&clean_network_calls(&script), ContentType::Html);
                            script.clear();
                        } else {
                            chunk.remove();
                        }
                    }
                    Ok(())
                }),
            ],
            ..RewriteStrSettings::default()
        },
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Local behavior, structured data, citations and a standard doctype must survive.
    #[test]
    fn cleans_legacy_tracking_without_removing_local_interactions() {
        let source = r#"<!DOCTYPE html><html><head><script src="local.js"></script></head>
            <body><img src="//counter.yadro.ru/hit"><iframe src="https://social.test/embed"></iframe>
            <iframe src="local.html"></iframe><script src="//google-analytics.com/ga.js"></script>
            <a ping="//tracker.test/click" href="https://citation.test">Article</a>
            <script type="application/json">{"sample":"gtag('config')"}</script>
            <script><!--
            new Image().src = "//counter.yadro.ru/hit?r" + escape(document.referrer);//--></script>
            <script>document.write(unescape("%3Cscript src='" + host + "google-analytics.com/ga.js'%3E"));
            var pageTracker = _gat._getTracker("UA-1");pageTracker._trackPageview(); showNext();</script>
            <button onclick="gtag('event','click');next()">More</button></body></html>"#;
        let out = prepare_html(source).unwrap();
        assert!(out.starts_with("<!DOCTYPE html><html><head><meta http-equiv="));
        for s in [
            "counter.yadro",
            "google-analytics",
            "social.test",
            "ping=",
            "_gat.",
            "_trackPageview",
            "gtag('event'",
        ] {
            assert!(!out.contains(s), "{s} in {out}");
        }
        for s in [
            "local.js",
            "local.html",
            "citation.test",
            "showNext()",
            "next()",
            "gtag('config')",
            "form-action 'none'",
        ] {
            assert!(out.contains(s), "missing {s} in {out}");
        }
    }

    /// A fragment without an explicit head must receive policy before scripts and refresh.
    #[test]
    fn blocks_remote_refresh_but_keeps_local_refresh() {
        let out = prepare_html(
            r#"<meta http-equiv="refresh" content="0; url=https://live.test/">
            <meta http-equiv="refresh" content="0; url=local.html"><script>next()</script>"#,
        )
        .unwrap();
        assert!(out.starts_with(POLICY));
        assert!(!out.contains("live.test"));
        assert!(out.contains("local.html"));
    }
}
