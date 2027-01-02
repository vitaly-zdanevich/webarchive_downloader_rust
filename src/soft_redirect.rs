mod hosting;

use std::cell::{Cell, RefCell};
use lol_html::html_content::TextType;
use lol_html::{HtmlRewriter, Settings, comments, element, text};

/// Detects redirects, hosting defaults and errors while preserving quoted discussion text.
pub fn is_unusable_html_capture(input: &str) -> bool {
	let (discussion, forum_error) = forum_page_signals(input);
	if discussion {
		return false;
	}
	forum_error || is_soft_redirect_html(input) || is_server_placeholder_html(input)
}

/// Marker placed on static HTML redirect stubs generated from verified archived 3xx captures.
pub(crate) const GENERATED_REDIRECT_STUB_MARKER: &str = "data-webarchive-redirect=\"";

/// Recognizes short redirect-only documents rather than ordinary timed refreshes.
pub fn is_soft_redirect_html(input: &str) -> bool {
    if input.contains(GENERATED_REDIRECT_STUB_MARKER) {
        return false;
    }
    has_soft_redirect_marker(input) && visible_text_len(input) <= 256
}

/// Parses phpBB message containers independently of surrounding navigation and CSS.
fn forum_page_signals(input: &str) -> (bool, bool) {
	let discussion = Cell::new(false);
	let messages = RefCell::new(String::new());
	let settings = Settings {
		element_content_handlers: vec![
			element!(".postbody, .post, blockquote, .quote", |_| {
				discussion.set(true);
				Ok(())
			}),
			text!("td[align=center] > span.gen, #message .content, .error", |chunk| {
				messages.borrow_mut().push_str(chunk.as_str());
				Ok(())
			}),
		],
		..Settings::default()
	};
	let mut parser = HtmlRewriter::new(settings, |_: &[u8]| {});
	if parser.write(input.as_bytes()).and_then(|_| parser.end()).is_err() {
		return (discussion.get(), false);
	}
	let message = html_escape::decode_html_entities(messages.borrow().as_str()).split_whitespace()
		.collect::<Vec<_>>().join(" ").to_ascii_lowercase();
	let error = [
		"the topic or post you requested does not exist",
		"the requested topic does not exist",
		"there are no newer topics in this forum",
		"there are no older topics in this forum",
		"sorry, but that user does not exist",
		"the requested user does not exist",
		"the forum you selected does not exist",
		"the requested forum does not exist",
		"you are not authorised to read this forum",
		"you are not authorized to read this forum",
		"only users granted special access can read topics in this forum",
	].iter().any(|phrase| message.contains(phrase));
	(discussion.get(), error)
}

fn has_soft_redirect_marker(input: &str) -> bool {
    let lower = input.to_ascii_lowercase();
    let has_meta_refresh =
        lower.contains("http-equiv") && lower.contains("refresh") && lower.contains("url=");
    let has_script_redirect = lower.contains("window.location")
        || lower.contains("document.location")
        || lower.contains("location.href")
        || lower.contains("location.replace");

    has_meta_refresh || has_script_redirect
}

/// Checks access-denied responses, verification screens, gateway errors and hosting defaults.
fn is_server_placeholder_html(input: &str) -> bool {
    let lower = input.to_ascii_lowercase();
    let short_access_denied = visible_text_len(input) <= 768
        && [
            "you are not authorised to read this forum",
            "you are not authorized to read this forum",
            "only users granted special access can read topics in this forum",
            "the forum you selected does not exist",
        ]
        .into_iter()
        .any(|phrase| lower.contains(phrase));

    let login_wall = lower
        .contains("requires you to be registered and logged in to view this forum")
        || lower.contains("must be registered and logged in to view this forum");

    short_access_denied
        || (login_wall
            && lower.contains("<form")
            && (lower.contains("name=\"login\"") || lower.contains("id=\"login\"")))
        || ((lower.contains("verified") || lower.contains("nginx:"))
            && is_verification_or_gateway_page(input))
        || hosting::is_default_page(input, &lower)
}

/// Matches the verification prompt in visible text or an explicitly empty nginx retry page.
fn is_verification_or_gateway_page(input: &str) -> bool {
	let mut title = String::new();
	let mut body = String::new();
	let mut saw_body = false;
	let mut body_has_elements = false;
	let mut gateway_comment = false;
	let mut timed_reload = false;
	let settings = Settings {
		element_content_handlers: vec![
			text!("head title", |chunk| {
				title.push_str(chunk.as_str());
				Ok(())
			}),
			text!("body", |chunk| {
				if !matches!(chunk.text_type(), TextType::RawText | TextType::ScriptData) {
					body.push_str(chunk.as_str());
					if chunk.last_in_text_node() { body.push(' '); }
				}
				Ok(())
			}),
			element!("body", |_| { saw_body = true; Ok(()) }),
			element!("body *", |_| { body_has_elements = true; Ok(()) }),
			comments!("head", |comment| {
				gateway_comment |= comment.text().trim().eq_ignore_ascii_case("nginx: 502 - bad gateway");
				Ok(())
			}),
			element!("head meta[http-equiv][content]", |meta| {
				timed_reload |= meta.get_attribute("http-equiv").is_some_and(|v| v.trim().eq_ignore_ascii_case("refresh"))
					&& meta.get_attribute("content").is_some_and(|v| {
						let delay = v.trim();
						!delay.is_empty() && delay.bytes().all(|b| b.is_ascii_digit())
					});
				Ok(())
			}),
		],
		..Settings::default()
	};
	let mut parser = HtmlRewriter::new(settings, |_: &[u8]| {});
	if parser.write(input.as_bytes()).and_then(|_| parser.end()).is_err() {
		return false;
	}
	if gateway_comment && timed_reload && saw_body && !body_has_elements
		&& title.trim().is_empty() && body.trim().is_empty() {
		return true;
	}
	if normalized_prompt_text(&title) != "one moment, please" {
		return false;
	}
	let body = normalized_prompt_text(&body);
	// Some versions label the SVG spinner "Loader" ahead of the prompt.
	body.strip_prefix("loader ").unwrap_or(&body) == "please wait while your request is being verified"
}

/// Normalizes spacing, HTML entities and terminal ellipses for exact prompt comparisons.
fn normalized_prompt_text(text: &str) -> String {
	html_escape::decode_html_entities(text).split_whitespace().collect::<Vec<_>>()
		.join(" ").trim_end_matches(['.', '…']).to_ascii_lowercase()
}

fn visible_text_len(input: &str) -> usize {
    let mut in_tag = false;
    let mut count = 0;

    for character in input.chars() {
        match character {
            '<' => in_tag = true,
            '>' => in_tag = false,
            character if !in_tag && !character.is_whitespace() => count += 1,
            _ => {}
        }
    }

    count
}

#[cfg(test)]
mod tests {
    use super::*;

	/// Both verification layouts can include far more script and style text than visible text.
	#[test]
	fn recognizes_http_200_verification_pages() {
		for widget in [
			"<svg><title>Loader</title></svg><div>Please wait while your request is being verified...</div>",
			"<h1>Please wait while your request is being verified&hellip;</h1><form hidden><input type='hidden'></form>",
		] {
			let html = format!("<html><head><title>One moment, please...</title><style>{}</style></head><body>{widget}<script>{}</script></body></html>",
				"body {{ color: blue; }}".repeat(100), "let x = 'verification';".repeat(100));
			assert!(is_unusable_html_capture(&html));
		}
	}

	/// Only an empty response with an actual server comment and a reload directive is a gateway stub.
	#[test]
	fn recognizes_empty_http_200_gateway_response() {
		let head = "<meta http-equiv='Refresh' content='5'><!-- nginx: 502 - bad gateway -->";
		assert!(is_unusable_html_capture(&format!("<html><head>{head}</head><body/></html>")));
		for content in [
			"<p>Photo exhibition</p>", "<img src='photo.jpg'>", "<script src='gallery.js'></script>",
		] {
			assert!(!is_unusable_html_capture(&format!("<html><head>{head}</head><body>{content}</body></html>")));
		}
		for head in [
			"<meta http-equiv='refresh' content='5'>",
			"<!-- nginx: 502 - bad gateway -->",
			"<meta http-equiv='refresh' content='5'><script>const sample = '<!-- nginx: 502 - bad gateway -->';</script>",
		] {
			assert!(!is_unusable_html_capture(&format!("<html><head>{head}</head><body></body></html>")));
		}
	}

	/// Articles can discuss verification or share a title with the interstitial.
	#[test]
	fn retains_real_pages_that_mention_verification() {
		let prompt = "Please wait while your request is being verified...";
		for (title, body) in [
			("How verification works", prompt.to_owned()),
			("One moment, please...", format!("<article>{prompt} Here is the full interview.</article>")),
			("One moment, please...", format!("<script>const prompt = '{prompt}';</script><p>Album</p>")),
		] {
			assert!(!is_unusable_html_capture(&format!("<html><head><title>{title}</title></head><body>{body}</body></html>")));
		}
	}

	/// Full phpBB templates must not hide missing-content messages behind CSS/navigation.
	#[test]
	fn detects_structured_forum_errors_in_large_templates() {
		for message in [
			"The topic or post you requested does not exist",
			"There are no newer topics in this forum",
			"There are no older topics in this forum",
			"Sorry, but that user does not exist.",
			"The forum you selected does not exist.",
		] {
			let html = format!("<html><head><style>{}</style></head><body><nav>{}</nav><table><tr><td align='center'><span class='gen'>{message}</span></td></tr></table></body></html>", "body {{ color: black; }}".repeat(100), "Navigation ".repeat(100));
			assert!(is_unusable_html_capture(&html), "{message}");
		}
	}

	/// A user's quotation of a forum error is content, not a failed capture.
	#[test]
	fn keeps_discussions_quoting_forum_errors() {
		for container in ["<div class='postbody'>{}</div>", "<blockquote>{}</blockquote>"] {
			let html = container.replace("{}", "<table><tr><td align='center'><span class='gen'>The forum you selected does not exist.</span></td></tr></table>");
			assert!(!is_unusable_html_capture(&html));
		}
	}

    #[test]
    fn detects_meta_refresh_redirect() {
        assert!(is_soft_redirect_html(
            r#"<html><head><META HTTP-EQUIV="refresh" CONTENT="0;URL=/cgi-sys/defaultwebpage.cgi"></head><body></body></html>"#
        ));
    }

    #[test]
    fn detects_script_redirect() {
        assert!(is_soft_redirect_html(
            r#"<html><body><script>window.location = "/old";</script></body></html>"#
        ));
    }

    #[test]
    fn does_not_treat_real_content_as_redirect() {
        let body = format!(
            r#"<html><head><meta http-equiv="refresh" content="30;url=/next"></head><body>{}</body></html>"#,
            "real content ".repeat(40)
        );

        assert!(!is_soft_redirect_html(&body));
    }

    #[test]
    fn detects_short_forum_access_denied_placeholder() {
        assert!(is_unusable_html_capture(
            r#"<html><body><h2>Information</h2><p>You are not authorised to read this forum.</p></body></html>"#
        ));
    }

    #[test]
    fn detects_forum_login_wall_placeholder() {
        assert!(is_unusable_html_capture(
            r#"<html><body><form method="post" id="login"><h2>The board requires you to be registered and logged in to view this forum.</h2></form></body></html>"#
        ));
    }

    #[test]
    fn does_not_treat_generated_archived_redirect_stub_as_unusable() {
        let stub = r#"<!DOCTYPE html>
<html data-webarchive-redirect="301"><head><meta charset="utf-8"><meta http-equiv="refresh" content="0; url=games/new.html"><title>Redirecting</title></head><body><p><a href="games/new.html">games/new.html</a></p></body></html>"#;
        assert!(!is_soft_redirect_html(stub));
        assert!(!is_unusable_html_capture(stub));
    }

    #[test]
    fn does_not_treat_long_real_content_as_placeholder() {
        let body = format!(
            r#"<html><body><p>You are not authorised to read this forum.</p><p>{}</p></body></html>"#,
            "real discussion content ".repeat(80)
        );

        assert!(!is_unusable_html_capture(&body));
    }
}
