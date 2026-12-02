//! Matches outgoing phpBB post fragments against the browser targets on one saved topic page.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result};
use lol_html::{HtmlRewriter, Settings, element, end_tag};

use super::{is_html_file, percent_decode, resolve_local_reference, rewrite_navigation_hrefs};
use crate::alias_repair::phpbb_post_number;
use crate::html_attrs::decoded_attribute;
use crate::soft_redirect::is_unusable_html_capture;

/// A missing spelling whose counterpart exists on the exact linked topic page.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PostFragmentMismatch {
	/// Saved topic file, including its forum directory and host.
	pub target: PathBuf,
	/// Requested post fragment after URL decoding, without the hash.
	pub requested: String,
	/// Case-sensitive HTML ID or named anchor that the browser can reach.
	pub actual: String,
}

/// Caches browser-visible anchors for linked topic pages. Only enumerated regular files qualify.
pub(crate) struct PostAnchorIndex {
	pages: HashMap<PathBuf, Option<HashSet<String>>>,
}

impl PostAnchorIndex {
	/// Registers the downloader's plain and query-mapped phpBB topic filenames.
	pub(crate) fn new(files: &[PathBuf]) -> Self {
		let pages = files.iter().filter(|path| is_saved_topic(path)).map(|path| (path.clone(), None)).collect();
		Self { pages }
	}

	/// Archives without saved topics can omit the fragment repair pass.
	pub(crate) fn is_empty(&self) -> bool {
		self.pages.is_empty()
	}

	/// Changes outgoing fragments in downloaded HTML while keeping the path, query and trailing whitespace.
	pub(crate) fn rewrite_html(&mut self, root: &Path, source: &Path, input: &[u8]) -> Result<(Vec<u8>, usize)> {
		rewrite_navigation_hrefs(input, |raw_href| {
			let href = html_escape::decode_html_entities(raw_href);
			let Some((path, fragment)) = href.split_once('#') else { return Ok(None) };
			let Some(mismatch) = self.mismatch(root, source, &href)? else { return Ok(None) };
			let whitespace = &fragment[fragment.trim_end_matches(|c| c <= ' ').len()..];
			// Keep the source's original character references in the common case of a literal fragment.
			if let Some(prefix) = raw_href.strip_suffix(fragment).filter(|prefix| prefix.ends_with('#')) {
				return Ok(Some(format!("{prefix}{}{whitespace}", mismatch.actual)));
			}
			let corrected = format!("{path}#{}{whitespace}", mismatch.actual);
			Ok(Some(html_escape::encode_double_quoted_attribute(&corrected).into_owned()))
		})
	}

	/// Gives an alternative only when both the raw and decoded fragments miss on the destination.
	pub(super) fn mismatch(&mut self, root: &Path, source: &Path, href: &str) -> Result<Option<PostFragmentMismatch>> {
		let Some((path, raw)) = href.trim_matches(|c| c <= ' ').split_once('#') else { return Ok(None) };
		let requested = percent_decode(raw);
		let Some(number) = phpbb_post_number(&requested) else { return Ok(None) };
		let target = if path.is_empty() || path.starts_with('?') {
			source.to_owned()
		} else if let Some(target) = resolve_local_reference(root, source, href) {
			target
		} else {
			return Ok(None);
		};
		let Some(entry) = self.pages.get_mut(&target) else { return Ok(None) };
		let anchors = match entry {
			Some(anchors) => anchors,
			None => entry.insert(read_anchors(&target)?),
		};
		if anchors.contains(raw) || anchors.contains(&requested) {
			return Ok(None);
		}
		let actual = if requested.starts_with('p') { number.to_owned() } else { format!("p{number}") };
		Ok(anchors.contains(&actual).then_some(PostFragmentMismatch { target, requested, actual }))
	}
}

/// Recognizes plain and query-mapped topic pages without treating other numeric IDs as phpBB posts.
fn is_saved_topic(path: &Path) -> bool {
	let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else { return false };
	let topic = match stem.split_once("__q_") {
		Some((name, hash)) if !hash.is_empty() => name,
		_ => stem,
	};
	is_html_file(path) && topic.eq_ignore_ascii_case("viewtopic.php")
}

/// Collects exact IDs and legacy HTML anchor names outside inert template contents.
fn read_anchors(path: &Path) -> Result<HashSet<String>> {
	let bytes = fs::read(path).with_context(|| format!("failed to read topic {}", path.display()))?;
	let mut anchors = HashSet::new();
	if is_unusable_html_capture(&String::from_utf8_lossy(&bytes)) {
		return Ok(anchors);
	}
	let template_depth = Rc::new(Cell::new(0usize));
	let settings = Settings {
		element_content_handlers: vec![
			element!("[id], a[name]", |element| {
				if template_depth.get() == 0 {
					anchors.extend(decoded_attribute(element, "id"));
					if element.tag_name() == "a" && element.namespace_uri() == "http://www.w3.org/1999/xhtml" {
						anchors.extend(decoded_attribute(element, "name"));
					}
				}
				Ok(())
			}),
			element!("template", |element| {
				if !element.can_have_content() || element.namespace_uri() != "http://www.w3.org/1999/xhtml" {
					return Ok(());
				}
				let depth = Rc::clone(&template_depth);
				depth.set(depth.get() + 1);
				element.on_end_tag(end_tag!(move |_| {
					depth.set(depth.get() - 1);
					Ok(())
				}))
			}),
		],
		..Settings::default()
	};
	let mut parser = HtmlRewriter::new(settings, |_: &[u8]| {});
	parser.write(&bytes)?;
	parser.end()?;
	Ok(anchors)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Preserve query values, markup outside the link and whitespace around a URL.
	#[test]
	fn rewrites_encoded_fragments_without_changing_the_query() {
		let archive = tempfile::tempdir().unwrap();
		let root = archive.path();
		let topic = root.join("viewtopic.php.html");
		fs::write(&topic, "<a name='p42'>Post</a>").unwrap();
		let mut anchors = PostAnchorIndex::new(&[topic]);
		let input = b"<p>caf\xe9</p><a href='viewtopic.php.html?a=1&#38;b=2#%34%32  '>Post</a><area href='viewtopic.php.html?a=1&amp;b=2&#35;&#52;2'>";
		let (bytes, count) = anchors.rewrite_html(root, &root.join("index.html"), input).unwrap();
		assert_eq!(count, 2);
		assert!(bytes.starts_with(b"<p>caf\xe9</p>"));
		let rewritten = String::from_utf8_lossy(&bytes);
		assert!(rewritten.contains("viewtopic.php.html?a=1&#38;b=2#p42  \""), "{rewritten}");
		assert!(rewritten.contains("viewtopic.php.html?a=1&amp;b=2#p42\""), "{rewritten}");
	}
}
