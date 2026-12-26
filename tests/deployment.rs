//! Validation and rewriting for static archives hosted below an origin root.
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use webarchive_downloader_rust::link_validation::validate_local_links;
use webarchive_downloader_rust::pathmap::SiteMapper;
use webarchive_downloader_rust::rewrite::{RewriteContext, rewrite_html};

/// Blank slots are informative only when their markup explicitly indicates a
/// hidden, inert control. Real resources are checked even in hidden containers.
#[test]
fn hidden_controls_do_not_hide_real_image_errors() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path();
	fs::write(
		root.join("index.html"),
		r##"
		<section style="color:red; VISIBILITY: hidden;">
			<a href="#"><img src="" alt=""><img src="lost.jpg"></a>
			<a href="#"><img src="" alt="Portrait"><img alt=""></a>
			<a href="article.html"><img src="" alt=""></a>
			<a href="#" style="visibility:visible"><img src="" alt=""></a>
		</section>
		<aside hidden><a href="#"><img src="" alt=""></a></aside>
		<div style="display: none !important; display:block"><a href="#"><img src="" alt=""></a></div>
		<img hidden src="lost.jpg">
		<a href="#"><img src="" alt=""></a>
		<a href="#" style="display:none;display:block"><img src="" alt=""></a>
	"##,
	)
	.unwrap();
	let report = validate_local_links(root).unwrap();
	assert_eq!(report.hidden_image_placeholders, 3);
	assert_eq!(report.missing_image_sources.len(), 6);
	assert_eq!(report.missing.len(), 2);
	assert!(
		report
			.missing
			.iter()
			.any(|missing| missing.href == "lost.jpg")
	);
}

/// Distinguish remote dependencies from outbound citations and known trackers.
/// A local namesake must not disguise a request to the origin root.
#[test]
fn remote_dependencies_and_subpath_escapes_are_separate() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path();
	fs::write(
		root.join("index.html"),
		r#"
		<a href="https://elsewhere.test/book">Citation</a>
		<img src="//cdn.test/a.jpg" srcset="//cdn.test/a.jpg 1x, https://cdn.test/b.jpg 2x">
		<img src="data:image/gif;base64,AAAA">
		<img src="https://counter.yadro.ru/hit">
		<script src="reader.js"></script><a href="/book.html">Book</a>
		<a href="../outside.pdf">Outside</a>
		<link rel="stylesheet" href="https://fonts.test/reader.css">
	"#,
	)
	.unwrap();
	fs::write(
		root.join("reader.js"),
		"import 'https://cdn.test/reader.mjs'",
	)
	.unwrap();
	fs::write(root.join("book.html"), "book").unwrap();
	fs::write(
		root.join("book.css"),
		"p {background:url(/paper.png)} i {background:url(https://cdn.test/i.png)}",
	)
	.unwrap();
	fs::write(root.join("paper.png"), "paper").unwrap();
	let report = validate_local_links(root).unwrap();
	assert!(report.missing.is_empty());
	assert_eq!(report.remote_assets.len(), 5, "{report:?}");
	assert_eq!(report.remote_trackers.len(), 1);
	assert_eq!(report.escaping_document_links.len(), 3);
	let result = Command::new(env!("CARGO_BIN_EXE_webarchive-downloader-rust"))
		.args(["--validate-only", "--strict-validate-links", "--output"])
		.arg(root)
		.output()
		.unwrap();
	assert_eq!(result.status.code(), Some(2));
	assert!(
		String::from_utf8_lossy(&result.stdout).contains("remote assets: 5; remote trackers: 1")
	);
}

/// A directory-shaped endpoint must stay within its own mirror subtree.
#[test]
fn root_relative_image_endpoints_remain_directories_under_subdomains() {
	let mapper = SiteMapper::new("example.net").unwrap();
	let paths = HashMap::new();
	let context = RewriteContext::new_with_mapper(
		"https://shop.example.net/item/42/",
		PathBuf::from("_hosts/shop.example.net/item/42/index.html"),
		&paths,
		&mapper,
	)
	.unwrap();
	let result = rewrite_html(
		r#"<img src="/photo/?code=1#here"><img src="//outside.test/x/">"#,
		&context,
	)
	.unwrap();
	assert_eq!(
		result,
		r#"<img src="../../photo/?code=1#here"><img src="//outside.test/x/">"#
	);
}

/// Computed requests and frames load automatically. A partial URL must never
/// become a local missing-file target or be confused with an outbound citation.
#[test]
fn validates_dynamic_network_prefixes_and_frames_without_crawling_them() {
	let root = tempfile::tempdir().unwrap();
	std::fs::write(root.path().join("index.html"), r#"
		<a href="https://external.test/story">Read</a>
		<iframe src="https://external.test/box"></iframe><script src="site.js"></script>
		<script>fetch('/live/search?q='+term); new Image().src='//counter.yadro.ru/hit?r'+document.referrer;</script>
	"#).unwrap();
	std::fs::write(root.path().join("site.js"), r#"
		img.src = "/ajax/service/ping?t=" + Date.now();
		var example = "/sample/" + name;
		el.src = 'images/' + id + '.jpg';
	"#).unwrap();
	let report = validate_local_links(root.path()).unwrap();
	assert_eq!(report.remote_assets.len(), 1, "{report:?}");
	assert_eq!(report.remote_trackers.len(), 1);
	assert_eq!(report.escaping_script_links.len(), 1);
	assert_eq!(report.escaping_document_links.len(), 1);
	assert!(report.missing.is_empty(), "{report:?}");
}
