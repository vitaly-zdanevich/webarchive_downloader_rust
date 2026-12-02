//! Checks JavaScript rewriting and dependency discovery without site-specific fixtures.

use std::collections::HashMap;
use std::process::Command;

use webarchive_downloader_rust::link_validation::validate_local_links;
use webarchive_downloader_rust::rewrite::{RewriteContext, rewrite_html};
use wiremock::matchers::{path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Rewrites a nested document using predictable local resource paths.
fn rewrite(input: &str) -> String {
	let paths = HashMap::new();
	let context = RewriteContext::new(
		"http://example.com/pages/page.html",
		"pages/page.html".into(),
		&paths,
	)
	.unwrap();
	rewrite_html(input, &context).unwrap()
}

/// Strict validation must catch an origin-root navigation even when its target exists in the mirror.
#[test]
fn strict_validation_checks_a_shared_script_from_its_loading_pages() {
	let output = tempfile::tempdir().unwrap();
	let root = output.path();
	for dir in ["general", "games/deep", "assets"] {
		std::fs::create_dir_all(root.join(dir)).unwrap();
	}
	std::fs::write(root.join("index.html"), "<script src='assets/basket.js'></script>").unwrap();
	std::fs::write(root.join("games/deep/item.html"), "<script src='../../assets/basket.js'></script>").unwrap();
	std::fs::write(root.join("general/basket.htm"), "Basket").unwrap();
	std::fs::write(root.join("badge.gif"), b"root badge").unwrap();
	std::fs::write(root.join("assets/basket.js"), concat!(
		"function buy(){ document.location.href = '/general/basket.htm'; }\n",
		"image.src = 'badge.gif'; // 'comment.gif'\n",
	)).unwrap();
	let validation = || Command::new(env!("CARGO_BIN_EXE_webarchive-downloader-rust"))
		.args(["--validate-only", "--strict-validate-links", "--output"]).arg(root).output().unwrap();
	let broken = validation();
	let log = String::from_utf8(broken.stdout).unwrap();
	assert_eq!(broken.status.code(), Some(2), "{log}");
	assert!(log.contains("assets/basket.js") && log.contains("/general/basket.htm"), "{log}");
	assert!(log.contains("games/deep/badge.gif"), "{log}");
	assert!(!log.contains("comment.gif"), "{log}");

	std::fs::write(root.join("games/deep/badge.gif"), b"nested badge").unwrap();
	std::fs::write(root.join("assets/basket.js"), "image.src = 'badge.gif';").unwrap();
	assert!(validation().status.success());
}

/// New loading pages and deleted script copies can be recovered without replaying the script.
#[tokio::test]
async fn resume_rebuilds_contextual_scripts_from_the_archived_source() {
	use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
	use wiremock::Request;

	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let expanded = Arc::new(AtomicBool::new(false));
	let timestamp = "20060101000000";
	let records = |path: &str, mime: &str| format!("{timestamp} http://example.com/{path} {mime} 200 MOCK 100\n");
	let initial = records("index.html", "text/html") + &records("js/basket.js", "application/javascript")
		+ &records("general/basket.htm", "text/html");
	let extra = records("games/deep/item.html", "text/html");
	Mock::given(path("/cdx/search/cdx")).and(query_param("matchType", "domain"))
		.respond_with({
			let expanded = Arc::clone(&expanded);
			move |_: &Request| ResponseTemplate::new(200).set_body_string(
				if expanded.load(Ordering::Relaxed) { format!("{initial}{extra}") } else { initial.clone() }
			)
		}).mount(&server).await;
	let script = "// 買い物\nfunction buy(){ document.location.href = '/general/basket.htm#cart'; }";
	let (original_bytes, _, malformed) = encoding_rs::SHIFT_JIS.encode(script);
	assert!(!malformed);
	let sri = |bytes: &[u8]| format!("sha384-{}", data_encoding::BASE64.encode(
		ring::digest::digest(&ring::digest::SHA384, bytes).as_ref(),
	));
	let page = format!(r#"<script defer src="/js/basket.js#shop" integrity="{}"></script><script src="/js/basket.js" integrity="sha384-invalid"></script>"#, sri(&original_bytes));
	for (path_name, body) in [
		("index.html", page.as_str()), ("games/deep/item.html", page.as_str()), ("general/basket.htm", "<p>Basket</p>"),
		("js/basket.js", script),
	] {
		let response = if path_name == "js/basket.js" {
			ResponseTemplate::new(200).set_body_raw(original_bytes.as_ref(), "application/javascript; charset=Shift_JIS")
		} else { ResponseTemplate::new(200).set_body_string(body) };
		Mock::given(path(format!("/web/{timestamp}id_/http://example.com/{path_name}")))
			.respond_with(response).expect(1).mount(&server).await;
	}
	let crawl = async || {
		let mut command = Command::new(env!("CARGO_BIN_EXE_webarchive-downloader-rust"));
		command.args(["example.com", "--archive-root", &server.uri(), "--strict-validate-links", "--output"])
			.arg(output.path());
		let result = tokio::task::spawn_blocking(move || command.output().unwrap()).await.unwrap();
		assert!(result.status.success(), "{}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
	};
	crawl().await;
	let site_root = output.path();
	assert!(std::fs::read_to_string(site_root.join("js/basket.js")).unwrap().contains("'general/basket.htm#cart'"));
	expanded.store(true, Ordering::Relaxed);
	crawl().await;
	let mount = url::Url::parse("https://host.invalid/exhibits/smallrockets.com/").unwrap();
	let mut copied = None;
	for page in ["index.html", "games/deep/item.html"] {
		let html = std::fs::read_to_string(site_root.join(page)).unwrap();
		let src = html.split_once("src=\"").unwrap().1.split('"').next().unwrap();
		assert!(html.contains("defer") && src.ends_with("#shop"), "{html}");
		let document = mount.join(page).unwrap();
		let url = document.join(src).unwrap();
		let script = url.path().strip_prefix(mount.path()).unwrap();
		let body = std::fs::read_to_string(site_root.join(script)).unwrap();
		assert!(body.contains("買い物"), "{body}");
		assert!(html.contains(&format!(r#"integrity="{}""#, sri(body.as_bytes()))), "{html}");
		assert!(html.contains(r#"integrity="sha384-invalid""#), "{html}");
		let href = body.split('\'').nth(1).unwrap();
		assert_eq!(document.join(href).unwrap(), mount.join("general/basket.htm#cart").unwrap());
		if script != "js/basket.js" { copied = Some((site_root.join(script), body)); }
	}
	let (copy, body) = copied.unwrap();
	std::fs::remove_file(&copy).unwrap();
	crawl().await;
	assert_eq!(std::fs::read_to_string(copy).unwrap(), body);
	assert!(server.received_requests().await.unwrap().iter().all(|request| {
		request.url.query_pairs().all(|(_, value)| !value.contains("wayback-script-"))
	}));
}

/// Module specifiers resolve against the external file while DOM URLs use its loading page.
#[test]
fn validates_module_imports_and_import_meta_urls_against_the_script() {
	let output = tempfile::tempdir().unwrap();
	let root = output.path();
	std::fs::create_dir_all(root.join("pages")).unwrap();
	std::fs::create_dir_all(root.join("assets")).unwrap();
	std::fs::write(root.join("pages/item.html"), "<script type=module src='../assets/main.mjs'></script>").unwrap();
	std::fs::write(root.join("assets/main.mjs"), concat!(
		"import './other.mjs'; export * from './other.mjs'; import('lib.js');",
		"new URL('logo.gif', import.meta.url); location.href = 'next.html';"
	)).unwrap();
	std::fs::write(root.join("assets/other.mjs"), "export {};").unwrap();
	std::fs::write(root.join("pages/next.html"), "Next").unwrap();
	let report = validate_local_links(root).unwrap();
	assert_eq!(report.missing.len(), 1, "{:?}", report.missing);
	assert_eq!(report.missing[0].target, root.join("assets/logo.gif"));
}

/// Escaped double quotes must be decoded before HTML parsing and escaped on insertion.
#[test]
fn double_quoted_html_string_retains_valid_quotes() {
	let input =
		r#"<script>document.write("<IMG SRC=\"/img/spacer.gif\" WIDTH=1 HEIGHT=5>");</script>"#;
	assert_eq!(
		rewrite(input),
		input.replace("/img/spacer.gif", "../img/spacer.gif")
	);
}

/// HTML parsing can introduce double quotes inside a formerly unquoted attribute.
#[test]
fn unquoted_fragment_attributes_do_not_close_the_javascript_string() {
	assert_eq!(
		rewrite(r#"<script>document.write("<img src=/img/spacer.gif>");</script>"#),
		r#"<script>document.write("<img src=\"../img/spacer.gif\">");</script>"#,
	);
}

/// Browser-decoded handler values must be rewritten and entity-encoded only once.
#[test]
fn handler_entities_and_escaped_quotes_are_preserved() {
	let input = r#"<a onclick="document.write(&quot;<img src=\&quot;/img/spacer.gif\&quot; alt=\&quot;A &amp;amp; B\&quot;>&quot;); return false">Open</a>"#;
	let expected = input
		.replace("/img/spacer.gif", "../img/spacer.gif")
		.replace("<img", "&lt;img")
		.replace(">&quot;", "&gt;&quot;");
	assert_eq!(rewrite(input), expected);
}

/// Hexadecimal, Unicode and escaped slash references use their runtime string values.
#[test]
fn escaped_url_literals_are_localized() {
	for reference in [
		r"\/img\/logo.gif",
		r"\x2fimg/logo.gif",
		r"\u002fimg/logo.gif",
		r"\057img/logo.gif",
	] {
		assert_eq!(
			rewrite(&format!("<script>image.src = '{reference}';</script>")),
			"<script>image.src = '../img/logo.gif';</script>",
		);
	}
}

/// Non-code text must not be treated as quoted JavaScript URL references.
#[test]
fn comments_regular_expressions_and_template_text_stay_unchanged() {
	let input = r#"<script>// '/img/comment.gif'
/* "<img src=/img/comment.gif>" */
const pattern = /'\/img\/regex.gif'/;
const template = `"/img/template.gif" ${image.src = '/img/live.gif'}`;
</script>"#;
	assert_eq!(
		rewrite(input),
		input.replace("/img/live.gif", "../img/live.gif")
	);
}

/// Invalid archived code and non-JavaScript data blocks must not be guessed at.
#[test]
fn invalid_scripts_and_data_blocks_stay_unchanged() {
	for input in [
		r#"<script>var = '/img/logo.gif';</script>"#,
		r#"<script type="application/ld+json">{"image":"/img/logo.gif"}</script>"#,
		r#"<script type="text/template"><img src="/img/logo.gif"></script>"#,
	] {
		assert_eq!(rewrite(input), input);
	}
}

/// Escaped end tags and line breaks must not become HTML terminators or literal JS newlines.
#[test]
fn rewritten_html_keeps_script_terminators_and_line_breaks_safe() {
	let input = r#"<script>document.write("<img src=\"/img/logo.gif\">\n<script>void 0;<\/script>");</script>"#;
	let output = rewrite(input);
	assert!(output.contains(r#"src=\"../img/logo.gif\""#), "{output}");
	assert!(output.contains(r"\n"), "{output}");
	assert_eq!(output.matches("</script>").count(), 1, "{output}");
}

/// Validation and discovery must inspect decoded markup rather than bogus quoted paths.
#[test]
fn validation_discovers_escaped_fragment_assets_but_not_comments() {
	let root = tempfile::tempdir().unwrap();
	std::fs::write(
		root.path().join("page.html"),
		r#"<script>// '/img/comment.gif'
document.write("<img src=\"img/spacer.gif\">");
image.src = '\x69mg/logo.gif';</script>"#,
	)
	.unwrap();
	let report = validate_local_links(root.path()).unwrap();
	let mut references = report
		.missing
		.into_iter()
		.map(|link| link.href)
		.collect::<Vec<_>>();
	references.sort();
	assert_eq!(references, vec!["img/logo.gif", "img/spacer.gif"]);
}

/// A suffix of dynamically generated markup is not a complete URL to localize.
#[test]
fn generated_html_suffix_is_not_rewritten_as_a_url() {
	let input = r#"<script>document.write('<a href="' + productPath + '/index.html">' + title + '</a>');</script>"#;
	assert_eq!(rewrite(input), input);
	let root = tempfile::tempdir().unwrap();
	std::fs::write(root.path().join("page.html"), input).unwrap();
	let report = validate_local_links(root.path()).unwrap();
	assert!(report.missing.is_empty(), "{:?}", report.missing);
}

/// Literal path fragments must not acquire directory indexes or relative prefixes individually.
#[test]
fn dynamic_url_concatenations_are_not_treated_as_complete_urls() {
	let input = r#"<script>image.src = ('/img/') + name + ('/thumbnail.gif');</script>"#;
	assert_eq!(rewrite(input), input);
	let root = tempfile::tempdir().unwrap();
	std::fs::write(root.path().join("page.html"), input).unwrap();
	assert!(validate_local_links(root.path()).unwrap().missing.is_empty());
}

/// Complete URLs in nested calls and complete markup fragments still need localization.
#[test]
fn concatenation_does_not_hide_independent_resources() {
	let input = r#"<script>document.write('<img src="/img/logo.gif">' + title); result = title + load('/img/cover.gif');</script>"#;
	assert_eq!(rewrite(input), input.replace("/img/", "../img/"));
	let root = tempfile::tempdir().unwrap();
	std::fs::write(root.path().join("page.html"), input).unwrap();
	let report = validate_local_links(root.path()).unwrap();
	let mut refs = report.missing.into_iter().map(|link| link.href).collect::<Vec<_>>();
	refs.sort();
	assert_eq!(refs, vec!["/img/cover.gif", "/img/logo.gif"]);
}

/// A fresh CLI download must fetch dependencies embedded in escaped HTML and URL strings.
#[tokio::test]
async fn fresh_download_fetches_decoded_script_dependencies() {
	let server = MockServer::start().await;
	let root = tempfile::tempdir().unwrap();
	let timestamp = "20200101000000";
	let page = r#"<script>// '/img/comment.gif'
document.write("<img src=\"/img/spacer.gif\">");
image.src = '\x2fimg/logo.gif';</script>
<button onclick="document.write(&quot;<img src=\&quot;/img/handler.gif\&quot;>&quot;)">Open</button>"#;
	Mock::given(path("/cdx/search/cdx"))
		.and(query_param("url", "example.com"))
		.respond_with(ResponseTemplate::new(200).set_body_string(format!(
			"{timestamp} http://example.com/index.html text/html 200 PAGE 100\n"
		)))
		.expect(1)
		.mount(&server)
		.await;
	Mock::given(path(format!(
		"/web/{timestamp}id_/http://example.com/index.html"
	)))
	.respond_with(ResponseTemplate::new(200).set_body_string(page))
	.expect(1)
	.mount(&server)
	.await;
	for name in ["spacer", "logo", "handler"] {
		let original = format!("http://example.com/img/{name}.gif");
		Mock::given(path("/cdx/search/cdx"))
			.and(query_param("url", &original))
			.respond_with(
				ResponseTemplate::new(200)
					.set_body_string(format!("{timestamp} {original} image/gif 200 {name} 10\n")),
			)
			.expect(1)
			.mount(&server)
			.await;
		Mock::given(path(format!("/web/{timestamp}id_/{original}")))
			.respond_with(ResponseTemplate::new(200).set_body_bytes([0, 1, 2, 255]))
			.expect(1)
			.mount(&server)
			.await;
	}
	let mut command = Command::new(env!("CARGO_BIN_EXE_webarchive-downloader-rust"));
	command
		.args(["example.com", "--archive-root", &server.uri(), "--output"])
		.arg(root.path())
		.args(["--timeout-seconds", "2", "--strict-validate-links"]);
	let result = tokio::task::spawn_blocking(move || command.output().unwrap())
		.await
		.unwrap();
	assert!(
		result.status.success(),
		"{}\n{}",
		String::from_utf8_lossy(&result.stdout),
		String::from_utf8_lossy(&result.stderr)
	);
	for name in ["spacer", "logo", "handler"] {
		assert_eq!(
			std::fs::read(root.path().join(format!("img/{name}.gif"))).unwrap(),
			[0, 1, 2, 255]
		);
	}
	let saved = std::fs::read_to_string(root.path().join("index.html")).unwrap();
	assert!(saved.contains(r#"src=\"img/spacer.gif\""#), "{saved}");
	assert!(saved.contains("image.src = 'img/logo.gif'"), "{saved}");
	assert!(
		saved.contains(r"src=\&quot;img/handler.gif\&quot;"),
		"{saved}"
	);
	assert!(
		validate_local_links(root.path())
			.unwrap()
			.missing
			.is_empty()
	);
	let events =
		std::fs::read_to_string(root.path().join(".wayback-state/captures.jsonl")).unwrap();
	assert!(
		!events.contains("comment.gif"),
		"comments must not cause archive requests"
	);
}
