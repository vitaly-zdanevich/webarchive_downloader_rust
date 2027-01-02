//! Exercises preservation behavior against a local mock Wayback server.

use webarchive_downloader_rust::downloader::PUBLIC_VIEW_POLICY;
use std::path::Path;
use std::time::Duration;

use url::Url;
use webarchive_downloader_rust::cdx::{CdxQuery, MatchType, SnapshotStrategy};
use webarchive_downloader_rust::downloader::{
	CancellationFlag, DownloadOptions, DownloadReport, RepairOptions, build_client, download_site,
	repair_output_dir,
};
use webarchive_downloader_rust::pathmap::SiteMapper;
use wiremock::matchers::{path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A complete one-pixel GIF used by the resumed image captures.
const PIXEL_GIF: &[u8] =
	b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;";

/// Serves a valid binary image at its Wayback replay URL.
async fn mock_gif(server: &MockServer, timestamp: &str, original: &str) {
	Mock::given(path(format!("/web/{timestamp}id_/{original}")))
		.respond_with(ResponseTemplate::new(200).set_body_raw(PIXEL_GIF, "image/gif"))
		.mount(server)
		.await;
}

/// Supplies deterministic CDX results without contacting the Internet Archive.
async fn mock_cdx(server: &MockServer, target: &str, match_type: &str, records: &str) {
	Mock::given(path("/cdx/search/cdx"))
		.and(query_param("url", target))
		.and(query_param("matchType", match_type))
		.respond_with(ResponseTemplate::new(200).set_body_string(records))
		.mount(server)
		.await;
}

/// Serves one archived response from the identity replay endpoint.
async fn mock_capture(
	server: &MockServer,
	timestamp: &str,
	original: &str,
	status: u16,
	body: &str,
) {
	let replay = Url::parse(&format!("{}/web/{timestamp}id_/{original}", server.uri())).unwrap();
	let mut mock = Mock::given(path(replay.path()));
	for (key, value) in replay.query_pairs() {
		mock = mock.and(query_param(key, value));
	}
	mock.respond_with(ResponseTemplate::new(status).set_body_string(body))
		.mount(server)
		.await;
}

/// Enables ordinary rewriting and validation with an isolated output directory.
fn options(output_dir: &Path, max_bytes: Option<u64>) -> DownloadOptions {
	DownloadOptions {
		output_dir: output_dir.to_owned(),
		no_clobber: true,
		recover_existing: false,
		rewrite_links: true,
		add_wayback_comment: true,
		include_external_assets: true,
		extra_download_max_bytes: max_bytes,
		validate_links: true,
		cancellation: CancellationFlag::new(),
	}
}

/// Runs a host crawl against the same mock archive on each resume.
async fn crawl_example_host(server: &MockServer, config: DownloadOptions) -> DownloadReport {
	let query = CdxQuery::new(
		"example.com".into(),
		MatchType::Host,
		SnapshotStrategy::Latest,
		Url::parse(&server.uri()).unwrap(),
	);
	download_site(
		build_client("resume-test", Duration::from_secs(5), Vec::new()).unwrap(),
		SiteMapper::new("example.com").unwrap(),
		query,
		config,
	)
	.await
	.unwrap()
}

/// A fresh domain download must keep same-ID posts and all alias resources in their own forums.
#[tokio::test]
async fn fresh_domain_download_keeps_topic_aliases_in_the_destination_forum() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let timestamp = "20060101000000";
	let mapper = SiteMapper::new("example.com").unwrap();
	let mut records = String::new();
	for (host, label) in [("example.com", "PRIMARY POST"), ("other.example.com", "OTHER POST")] {
		let (requested, actual) = if host == "example.com" { ("42", "p42") } else { ("p42", "42") };
		for (path, mime, body) in [
			("forums/index.htm", "text/html", format!("<a href='viewtopic.php?p=42#{requested}'>Shared title</a>")),
			("forums/viewtopic.php?t=1", "text/html", format!("<title>Forum :: View topic - Shared title</title><p id='{actual}'>{label}</p><a href='#{requested}'>This post</a><link href='style.css'><script src='script.js'></script><img src='logo.gif'>")),
			("forums/style.css", "text/css", "body { color: black; }".to_owned()),
			("forums/script.js", "application/javascript", "void 0;".to_owned()),
			("forums/logo.gif", "image/gif", "mock image".to_owned()),
		] {
			let original = format!("http://{host}/{path}");
			records.push_str(&format!("{timestamp} {original} {mime} 200 MOCK 100\n"));
			mock_capture(&server, timestamp, &original, 200, &body).await;
		}
	}
	let unknown = "http://empty.example.com/forums/index.htm";
	records.push_str(&format!("{timestamp} {unknown} text/html 200 MOCK 100\n"));
	mock_capture(&server, timestamp, unknown, 200, "<a href='viewtopic.php?p=42#p42'>Shared title</a>").await;
	mock_cdx(&server, "example.com", "domain", &records).await;
	let report = download_site(
		build_client("topic-alias-test", Duration::from_secs(5), Vec::new()).unwrap(), mapper.clone(),
		CdxQuery::new("example.com".to_owned(), MatchType::Domain, SnapshotStrategy::Latest, Url::parse(&server.uri()).unwrap()),
		options(output.path(), None),
	).await.unwrap();
	assert_eq!(report.failed, 0);
	assert_eq!(report.downloaded, 11);
	assert_eq!(report.aliases_created, 2);
	for (host, label) in [("example.com", "PRIMARY POST"), ("other.example.com", "OTHER POST")] {
		let alias = mapper.local_path_for_url(&format!("http://{host}/forums/viewtopic.php?p=42"), "text/html").unwrap();
		let source = mapper.local_path_for_url(&format!("http://{host}/forums/viewtopic.php?t=1"), "text/html").unwrap();
		let bytes = std::fs::read(output.path().join(&alias)).unwrap();
		assert!(String::from_utf8_lossy(&bytes).contains(label));
		assert_eq!(bytes, std::fs::read(output.path().join(source)).unwrap());
		let actual = if host == "example.com" { "p42" } else { "42" };
		let index = std::fs::read_to_string(output.path().join(alias.with_file_name("index.htm"))).unwrap();
		assert!(index.contains(&format!("{}#{actual}", alias.file_name().unwrap().to_str().unwrap())), "{index}");
		assert!(String::from_utf8_lossy(&bytes).contains(&format!("href=\"#{actual}\"")));
	}
	let missing = mapper.local_path_for_url("http://empty.example.com/forums/viewtopic.php?p=42", "text/html").unwrap();
	assert!(!output.path().join(&missing).exists());
	let validation = webarchive_downloader_rust::link_validation::validate_local_links(output.path()).unwrap();
	assert_eq!(validation.missing.len(), 1, "{:?}", validation.missing);
	assert_eq!(validation.missing[0].target, output.path().join(missing));
}

/// A fresh CLI download must fix confirmed post fragments even with validation disabled.
#[tokio::test]
async fn fresh_download_uses_the_saved_phpbb_post_spelling() {
	let server = MockServer::start().await;
	let timestamp = "20060101000000";
	let index = r#"<a href="../forums/viewtopic.php?t=13#20827">Post</a><area href="../forums/viewtopic.php?t=13#p77">"#;
	let topic = concat!(
		"<article id=p20827>Post</article><a name='&#55;7'>Old post</a><a href='#20827'>Self</a>",
		"<i id='17'></i><i id='p17'></i><a href='#17'>Exact</a><a href='#p17'>Also exact</a>",
		"<b id='%31'></b><b id='p1'></b><a href='#%31'>Exact encoded ID</a>",
		"<!-- <a name='p2'> --><script>let example = '<p id=p3>'</script>",
		"<template><div id='p4'></div></template><input name='p5'><i data-id='p6'></i><i id='P7'></i>",
		"<a href='#2'></a><a href='#3'></a><a href='#4'></a><a href='#5'></a><a href='#6'></a><a href='#7'></a>",
		"<a href='#20827?extra'>Unrelated fragment</a><a href='#top'>Top</a>"
	);
	let topic_url = "http://example.com/forums/viewtopic.php?t=13";
	let captures = [("http://example.com/guides/contents.html", index), (topic_url, topic)];
	let mut records = String::new();
	for (original, html) in captures {
		records.push_str(&format!("{timestamp} {original} text/html 200 MOCK 100\n"));
		mock_capture(&server, timestamp, original, 200, html).await;
	}
	mock_cdx(&server, "example.com", "host", &records).await;
	let topic_path = SiteMapper::new("example.com").unwrap().local_path_for_url(topic_url, "text/html").unwrap();
	for raw in [false, true] {
		let output = tempfile::tempdir().unwrap();
		let mut cli = std::process::Command::new(env!("CARGO_BIN_EXE_webarchive-downloader-rust"));
		cli.args(["example.com", "--match-type", "host", "--archive-root", &server.uri(), "--max-extra-download-size-mib", "0",
			"--no-validate-links", "--output"]).arg(output.path());
		if raw { cli.arg("--no-rewrite"); }
		let result = tokio::task::spawn_blocking(move || cli.output().unwrap()).await.unwrap();
		assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
		let contents = std::fs::read_to_string(output.path().join("guides/contents.html")).unwrap();
		let post = std::fs::read_to_string(output.path().join(&topic_path)).unwrap();
		if raw {
			assert_eq!(contents, index);
			assert_eq!(post, topic);
			continue;
		}
		assert!(String::from_utf8_lossy(&result.stdout).contains("updated 3 phpBB post links"));
		assert!(contents.contains(&format!("../{}#p20827", topic_path.display())), "{contents}");
		assert!(contents.contains(&format!("../{}#77", topic_path.display())), "{contents}");
		assert!(post.contains("href=\"#p20827\""), "{post}");
		for fragment in ["17", "p17", "%31", "2", "3", "4", "5", "6", "7", "20827?extra", "top"] {
			assert!(post.contains(&format!("href='#{fragment}'")), "{fragment}: {post}");
		}
		let validated = webarchive_downloader_rust::link_validation::validate_local_links(output.path()).unwrap();
		assert!(validated.mismatched_post_fragments.is_empty());
	}
}

/// Resume must use local pages to discover missing resources without replaying good HTML.
#[tokio::test]
async fn resume_preserves_good_page_when_replay_has_disappeared() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let original = "http://example.com/index.html";
	let html = b"<p>Previously recovered content</p><img src='image.gif'>";
	std::fs::write(output.path().join("index.html"), html).unwrap();
	mock_cdx(&server, "example.com", "host", &format!("20260917000000 {original} text/html 200 PAGE 100\n20260917000000 http://example.com/image.gif image/gif 200 IMAGE 100\n")).await;
	mock_capture(&server, "20260917000000", "http://example.com/image.gif", 200, "mock image").await;
	let report = download_site(
		build_client("resume-test", Duration::from_secs(5), Vec::new()).unwrap(),
		SiteMapper::new("example.com").unwrap(),
		CdxQuery::new("example.com".to_owned(), MatchType::Host, SnapshotStrategy::Latest, Url::parse(&server.uri()).unwrap()),
		options(output.path(), Some(u64::MAX)),
	).await.unwrap();
	assert_eq!(std::fs::read(output.path().join("index.html")).unwrap(), html);
	assert_eq!(report.failed, 0);
	assert_eq!(report.unavailable_snapshots, 0);
	assert_eq!(report.downloaded, 1);
	assert!(!server.received_requests().await.unwrap().iter().any(|request| request.url.path().contains("id_/http://example.com/index.html")));
}

/// A second crawl localizes an image recovered after both referring documents were saved.
#[tokio::test]
async fn resume_localizes_recovered_external_image_in_saved_html_and_linked_css() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let fresh = tempfile::tempdir().unwrap();
	let timestamp = "20060101000000";
	let page = "http://example.com/articles/index.html";
	let style = "http://example.com/theme/main.css";
	let image = "http://pictures.thirdparty.org/art.gif";
	let citation = "https://history.invalid/article";
	mock_cdx(&server, "example.com", "host", &format!("{timestamp} {page} text/html 200 PAGE 100\n")).await;
	mock_cdx(&server, style, "exact", &format!("{timestamp} {style} text/css 200 STYLE 100\n")).await;
	mock_capture(&server, timestamp, page, 200, &format!(
		r#"<link rel="stylesheet" href="../theme/main.css"><img src="{image}#detail"><a href="{citation}">Source</a>"#,
	)).await;
	mock_capture(&server, timestamp, style, 200, &format!("body {{ background: url({image}); }}")).await;
	let missing_image = Mock::given(path("/cdx/search/cdx"))
		.and(query_param("url", image))
		.and(query_param("matchType", "exact"))
		.respond_with(ResponseTemplate::new(200).set_body_string(""))
		.mount_as_scoped(&server).await;
	let first = crawl_example_host(&server, options(output.path(), Some(u64::MAX))).await;
	let html_file = output.path().join("articles/index.html");
	let css_file = output.path().join("theme/main.css");
	let image_file = output.path().join("_hosts/pictures.thirdparty.org/art.gif");
	assert_eq!(first.downloaded, 2);
	assert_eq!(first.missing_local_links, 0);
	assert!(!image_file.exists());
	assert!(std::fs::read_to_string(&html_file).unwrap().contains(image));
	assert!(std::fs::read_to_string(&css_file).unwrap().contains(image));

	drop(missing_image);
	mock_cdx(&server, image, "exact", &format!("{timestamp} {image} image/gif 200 IMAGE 100\n")).await;
	mock_gif(&server, timestamp, image).await;
	let resumed = crawl_example_host(&server, options(output.path(), Some(u64::MAX))).await;
	assert_eq!(resumed.downloaded, 1);
	assert_eq!(resumed.missing_local_links, 0);
	assert!(resumed.local_links_checked > first.local_links_checked);
	assert_eq!(std::fs::read(&image_file).unwrap(), PIXEL_GIF);
	let requests = server.received_requests().await.unwrap();
	for original in [page, style] {
		let replay = format!("/web/{timestamp}id_/{original}");
		let replay_count = requests.iter().filter(|req| req.url.path() == replay).count();
		assert_eq!(replay_count, 1, "{original} was replayed on resume");
	}
	let html = std::fs::read_to_string(&html_file).unwrap();
	let css = std::fs::read_to_string(&css_file).unwrap();
	assert!(html.contains(r#"src="../_hosts/pictures.thirdparty.org/art.gif#detail""#), "{html}");
	assert!(html.contains(citation));
	assert!(css.contains("url(../_hosts/pictures.thirdparty.org/art.gif)"), "{css}");

	assert_eq!(crawl_example_host(&server, options(fresh.path(), Some(u64::MAX))).await.downloaded, 3);
	assert_eq!(html, std::fs::read_to_string(fresh.path().join("articles/index.html")).unwrap());
	assert_eq!(css, std::fs::read_to_string(fresh.path().join("theme/main.css")).unwrap());
}

/// Only confirmed image links change in a saved page, including in outputs without a journal.
#[tokio::test]
async fn resume_preserves_local_edits_unavailable_images_and_unchanged_files() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let timestamp = "20060101000000";
	let page = "http://example.com/index.html";
	let good = "http://pictures.thirdparty.org/good.gif";
	let bad = "http://pictures.thirdparty.org/error.gif";
	let local = "_hosts/pictures.thirdparty.org/good.gif";
	let html = format!(r#"<p>Curator’s note: {good}</p><img src="{good}"><img src="{bad}">"#);
	let saved = output.path().join("index.html");
	std::fs::write(&saved, &html).unwrap();
	let raw_page = "http://example.com/original.html";
	let raw_html = format!(r#"<base href="https://original.invalid/gallery/"><img src="{good}">"#);
	let raw_path = output.path().join("original.html");
	std::fs::write(&raw_path, &raw_html).unwrap();
	mock_cdx(&server, "example.com", "host", &format!(
		"{timestamp} {page} text/html 200 PAGE 100\n{timestamp} {raw_page} text/html 200 RAW 100\n"
	)).await;
	for url in [good, bad] {
		mock_cdx(&server, url, "exact", &format!("{timestamp} {url} image/gif 200 IMAGE 100\n")).await;
	}
	mock_gif(&server, timestamp, good).await;
	mock_capture(&server, timestamp, bad, 200, "<html><body>Missing image</body></html>").await;

	let mut raw = options(output.path(), Some(u64::MAX));
	raw.rewrite_links = false;
	assert_eq!(crawl_example_host(&server, raw).await.downloaded, 0);
	assert_eq!(std::fs::read_to_string(&saved).unwrap(), html);
	assert!(!output.path().join(local).exists());

	let resumed = crawl_example_host(&server, options(output.path(), Some(u64::MAX))).await;
	assert_eq!(resumed.downloaded, 1);
	assert_eq!(resumed.linked_files_unavailable, 1);
	assert!(!output.path().join("_hosts/pictures.thirdparty.org/error.gif").exists());
	let expected = html.replace(&format!(r#"src="{good}""#), &format!(r#"src="{local}""#));
	assert_eq!(std::fs::read_to_string(&saved).unwrap(), expected);
	assert_eq!(std::fs::read_to_string(&raw_path).unwrap(), raw_html);

	std::fs::File::open(&saved).unwrap().set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
	let modified = std::fs::metadata(&saved).unwrap().modified().unwrap();
	assert_eq!(crawl_example_host(&server, options(output.path(), Some(u64::MAX))).await.downloaded, 0);
	assert_eq!(std::fs::metadata(&saved).unwrap().modified().unwrap(), modified);
	assert_eq!(std::fs::read_to_string(&saved).unwrap(), expected);
}

/// A fresh download retries HTTP-200 placeholders and records the timestamp it actually publishes.
#[tokio::test]
async fn fresh_download_recovers_verification_page_and_reports_unrecoverable_gateway() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let home = "http://example.com/";
	let gallery = "http://example.com/gallery.html";
	let newest = "20220526000000";
	let middle = "20220525000000";
	let oldest = "20220524000000";
	let verification = "<html><head><title>One moment, please...</title></head><body><h1>Please wait while your request is being verified...</h1></body></html>";
	let gateway = "<html><head><meta http-equiv='refresh' content='5'><!-- nginx: 502 - bad gateway --></head><body/></html>";
	let article = "<html><head><title>Example cultural archive</title></head><body>Example.com photo exhibition</body></html>";
	let home_record = format!("{newest} {home} text/html 200 VERIFY 100\n");
	let gallery_record = format!("{middle} {gallery} text/html 200 GATEWAY 100\n");
	mock_cdx(&server, "example.com", "host", &format!("{home_record}{gallery_record}")).await;
	mock_cdx(&server, home, "exact", &format!("{home_record}{middle} {home} text/html 200 GATEWAY 100\n{oldest} {home} text/html 200 ARTICLE 100\n")).await;
	mock_cdx(&server, gallery, "exact", &gallery_record).await;
	mock_capture(&server, newest, home, 200, verification).await;
	mock_capture(&server, middle, home, 200, gateway).await;
	mock_capture(&server, oldest, home, 200, article).await;
	mock_capture(&server, middle, gallery, 200, gateway).await;

	let report = crawl_example_host(&server, options(output.path(), None)).await;
	let saved = std::fs::read_to_string(output.path().join("index.html")).unwrap();
	assert!(saved.contains(&article.replace("<head>", &format!("<head>{PUBLIC_VIEW_POLICY}"))) && saved.contains(&format!("/web/{oldest}/{home}")), "{saved}");
	assert_eq!(report.retained_unusable_captures, 1);
	assert_eq!(report.unusable_html_files, 1);
	let events = std::fs::read_to_string(output.path().join(".wayback-state/captures.jsonl")).unwrap();
	let events: Vec<serde_json::Value> = events.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
	assert!(events.iter().any(|e| e["record"]["original"] == home && e["record"]["timestamp"] == oldest && e["outcome"] == "downloaded"));
	assert!(events.iter().any(|e| e["record"]["original"] == gallery && e["record"]["timestamp"] == middle && e["outcome"] == "unusable"));
}

/// A host can serve a control panel at a real URL, even with HTTP 200. Skip
/// such replays during recovery and keep unrecoverable defaults out of the index.
#[tokio::test]
async fn fresh_download_skips_hosting_defaults_and_indexes_genuine_orphans() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let home = "http://example.com/";
	let orphan = "http://example.com/old.html";
	let article = "http://example.com/guide.html";
	let newest = "20220526000000";
	let middle = "20210526000000";
	let oldest = "20190526000000";
	let isp = "<div>Welcome !<b>Site dev.example.org just created.<br>Real content coming soon.</b><a>&copy; ISPmanager control panel</a></div>";
	let nginx = "<title>Welcome to nginx!</title><body><h1>Welcome to nginx!</h1><p>If you see this page, nginx is successfully installed and working.</p></body>";
	let home_record = format!("{newest} {home} text/html 200 NGINX 100\n");
	let orphan_record = format!("{newest} {orphan} text/html 200 ISP 100\n");
	mock_cdx(&server, "example.com", "host", &format!(
		"{home_record}{orphan_record}{newest} {article} text/html 200 GUIDE 100\n"
	)).await;
	mock_cdx(&server, home, "exact", &format!(
		"{home_record}{middle} {home} text/html 200 ISP 100\n{oldest} {home} text/html 200 MUSEUM 100\n"
	)).await;
	mock_cdx(&server, orphan, "exact", &orphan_record).await;
	mock_capture(&server, newest, home, 200, nginx).await;
	// This fallback mentions "example" and would otherwise pass the site identity check.
	mock_capture(&server, middle, home, 200, isp).await;
	mock_capture(&server, oldest, home, 200, "<html><body>Example.com museum</body></html>").await;
	mock_capture(&server, newest, orphan, 200, isp).await;
	mock_capture(&server, newest, article, 200, &format!("<title>Hosting guide</title><article>{isp}</article>")).await;

	let report = crawl_example_host(&server, options(output.path(), None)).await;
	let saved = std::fs::read_to_string(output.path().join("index.html")).unwrap();
	assert!(saved.contains("Example.com museum") && saved.contains(&format!("/web/{oldest}/{home}")), "{saved}");
	assert_eq!(report.failed, 0);
	assert_eq!(report.retained_unusable_captures, 1);
	assert_eq!(report.unusable_html_files, 1);
	assert!(std::fs::read_to_string(output.path().join("old.html")).unwrap().contains("ISPmanager"));
	let index = std::fs::read_to_string(output.path().join("unreachable.html")).unwrap();
	assert!(index.contains("guide.html") && !index.contains("old.html"), "{index}");
}

/// Explicit overwrite must not replace useful content with a recognized error page.
#[tokio::test]
async fn overwrite_keeps_good_content_when_only_error_capture_remains() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let original = "http://example.com/topic.html";
	let html = b"<p>Recovered discussion</p>";
	std::fs::write(output.path().join("topic.html"), html).unwrap();
	let record = format!("20260917000000 {original} text/html 200 ERROR 100\n");
	mock_cdx(&server, "example.com", "host", &record).await;
	mock_cdx(&server, original, "exact", &record).await;
	mock_capture(&server, "20260917000000", original, 200, "<table><tr><td align='center'><span class='gen'>The topic or post you requested does not exist</span></td></tr></table>").await;
	let mut config = options(output.path(), None);
	config.no_clobber = false;
	let report = download_site(
		build_client("overwrite-test", Duration::from_secs(5), Vec::new()).unwrap(),
		SiteMapper::new("example.com").unwrap(),
		CdxQuery::new("example.com".to_owned(), MatchType::Host, SnapshotStrategy::Latest, Url::parse(&server.uri()).unwrap()),
		config,
	).await.unwrap();
	assert_eq!(report.failed, 0);
	assert_eq!(std::fs::read(output.path().join("topic.html")).unwrap(), html);
}

/// Recovery upgrades a local error page but keeps ordinary resume strictly no-clobber.
#[tokio::test]
async fn recovery_upgrades_error_page_and_retries_same_digest_after_unavailable_replay() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let original = "http://example.com/topic.html";
	let error = "<table><tr><td align='center'><span class='gen'>The topic or post you requested does not exist</span></td></tr></table>";
	std::fs::write(output.path().join("topic.html"), error).unwrap();
	mock_cdx(&server, "example.com", "host", &format!("20260917000000 {original} text/html 200 ERROR 100\n")).await;
	mock_cdx(&server, original, "exact", &format!("20260917000000 {original} text/html 200 ERROR 100\n20260916000000 {original} text/html 200 CONTENT 100\n20260915000000 {original} text/html 200 CONTENT 100\n")).await;
	mock_capture(&server, "20260917000000", original, 200, error).await;
	mock_capture(&server, "20260916000000", original, 404, "gone").await;
	mock_capture(&server, "20260915000000", original, 200, "<p>example.com recovered discussion</p>").await;
	for recover in [false, true] {
		let mut config = options(output.path(), None);
		config.recover_existing = recover;
		let report = download_site(
			build_client("recover-test", Duration::from_secs(5), Vec::new()).unwrap(),
			SiteMapper::new("example.com").unwrap(),
			CdxQuery::new("example.com".to_owned(), MatchType::Host, SnapshotStrategy::Latest, Url::parse(&server.uri()).unwrap()),
			config,
		).await.unwrap();
		assert_eq!(report.failed, 0);
		let saved = std::fs::read_to_string(output.path().join("topic.html")).unwrap();
		assert_eq!(saved.contains("recovered discussion"), recover);
		if !recover { assert_eq!(saved, error); }
	}
	let events = std::fs::read_to_string(output.path().join(".wayback-state/captures.jsonl")).unwrap();
	let saved: serde_json::Value = serde_json::from_str(events.lines().last().unwrap()).unwrap();
	assert_eq!(saved["record"]["timestamp"], "20260915000000");
}

/// A failed recovery cannot remove the existing placeholder or its retry evidence.
#[tokio::test]
async fn recovery_keeps_existing_bytes_when_all_replays_are_unavailable() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let original = "http://example.com/topic.html";
	let error = "<table><tr><td align='center'><span class='gen'>The forum you selected does not exist.</span></td></tr></table>";
	std::fs::write(output.path().join("topic.html"), error).unwrap();
	let records = format!("20260917000000 {original} text/html 200 ERROR 100\n");
	mock_cdx(&server, "example.com", "host", &records).await;
	mock_cdx(&server, original, "exact", &records).await;
	mock_capture(&server, "20260917000000", original, 404, "gone").await;
	let mut config = options(output.path(), None);
	config.recover_existing = true;
	let report = download_site(
		build_client("recover-test", Duration::from_secs(5), Vec::new()).unwrap(),
		SiteMapper::new("example.com").unwrap(),
		CdxQuery::new("example.com".to_owned(), MatchType::Host, SnapshotStrategy::Latest, Url::parse(&server.uri()).unwrap()),
		config,
	).await.unwrap();
	assert_eq!(report.unavailable_snapshots, 1);
	assert_eq!(std::fs::read_to_string(output.path().join("topic.html")).unwrap(), error);
	let events = std::fs::read_to_string(output.path().join(".wayback-state/captures.jsonl")).unwrap();
	let saved: serde_json::Value = serde_json::from_str(events.lines().last().unwrap()).unwrap();
	assert_eq!(saved["outcome"], "unavailable");
	assert_eq!(saved["record"]["original"], original);
}

/// Raw references in the journal allow a later run to recover hashed missing links.
#[tokio::test]
async fn resume_recovers_original_query_reference_from_journal_without_replaying_page() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let original = "http://example.com/index.html";
	let linked = "http://example.com/topic.php?t=99";
	let records = format!("20260917000000 {original} text/html 200 PAGE 100\n");
	mock_cdx(&server, "example.com", "host", &records).await;
	mock_cdx(&server, linked, "exact", "").await;
	mock_capture(&server, "20260917000000", original, 200, "<a href='topic.php?t=99'>Discussion</a>").await;
	let mapper = SiteMapper::new("example.com").unwrap();
	let linked_path = mapper.local_path_for_url(linked, "text/html").unwrap();
	for second_run in [false, true] {
		if second_run {
			server.reset().await;
			mock_cdx(&server, "example.com", "host", &records).await;
			mock_cdx(&server, linked, "exact", &format!("20260916000000 {linked} text/html 200 CONTENT 100\n")).await;
			mock_capture(&server, "20260916000000", linked, 200, "<p>Recovered discussion</p>").await;
		}
		let mut config = options(output.path(), Some(u64::MAX));
		config.recover_existing = second_run;
		let report = download_site(
			build_client("journal-test", Duration::from_secs(5), Vec::new()).unwrap(), mapper.clone(),
			CdxQuery::new("example.com".to_owned(), MatchType::Host, SnapshotStrategy::Latest, Url::parse(&server.uri()).unwrap()),
			config,
		).await.unwrap();
		assert_eq!(report.failed, 0);
		assert_eq!(output.path().join(&linked_path).is_file(), second_run);
		if second_run {
			assert!(!server.received_requests().await.unwrap().iter().any(|request| request.url.path().contains("id_/http://example.com/index.html")));
		}
	}
}

/// An HTTPS bare-host page must link to a www HTTP destination already in CDX.
#[tokio::test]
async fn download_rewrites_session_links_to_equivalent_selected_captures() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let timestamp = "20260915000000";
	mock_cdx(&server, "example.com", "host", &format!(
		"{timestamp} http://www.example.com/forums/faq.php text/html 200 FAQ 100\n{timestamp} https://example.com/forums/viewtopic.php?t=1 text/html 200 TOPIC 100\n"
	)).await;
	mock_capture(&server, timestamp, "http://www.example.com/forums/faq.php", 200, "<p id='help'>FAQ</p>").await;
	mock_capture(&server, timestamp, "https://example.com/forums/viewtopic.php?t=1", 200,
		r##"<a href='./faq.php?sid=abc#help'>FAQ</a>"##).await;
	let mapper = SiteMapper::new("example.com").unwrap();
	let topic = mapper.local_path_for_url("https://example.com/forums/viewtopic.php?t=1", "text/html").unwrap();
	let report = download_site(
		build_client("navigation-test", Duration::from_secs(5), Vec::new()).unwrap(), mapper,
		CdxQuery::new("example.com".to_owned(), MatchType::Host, SnapshotStrategy::Latest, Url::parse(&server.uri()).unwrap()),
		options(output.path(), None),
	).await.unwrap();
	assert_eq!(report.downloaded, 2);
	assert_eq!(report.failed, 0);
	assert_eq!(report.missing_local_links, 0);
	assert!(std::fs::read_to_string(output.path().join(topic)).unwrap().contains("faq.php.html#help"));
}

#[tokio::test]
async fn download_and_repair_keep_unresolved_references() {
	let server = MockServer::start().await;
	let root = Url::parse(&server.uri()).unwrap();
	let output = tempfile::tempdir().unwrap();
	let client = build_client("preservation-test", Duration::from_secs(5), Vec::new()).unwrap();
	mock_cdx(
		&server,
		"example.com",
		"host",
		"20260911000000 http://example.com/index.html text/html 200 DIGEST 300\n",
	)
	.await;
	mock_capture(&server, "20260911000000", "http://example.com/index.html", 200,
        r#"<html><body><a class='topictitle' href='forums/viewtopic.php?t=14887'>[RAS2] Diary Entry #20</a><a class='username-coloured' href='forums/memberlist.php?mode=viewprofile&amp;u=102'>jonathan</a><img src='images/unavailable.gif'><a href='https://unrelated.invalid/game.zip'>Download</a></body></html>"#
    ).await;

	let query = CdxQuery::new(
		"example.com".to_owned(),
		MatchType::Host,
		SnapshotStrategy::Latest,
		root.clone(),
	);
	let report = download_site(
		client.clone(),
		SiteMapper::new("example.com").unwrap(),
		query,
		options(output.path(), None),
	)
	.await
	.unwrap();
	assert_eq!(report.downloaded, 1);
	assert_eq!(report.failed, 0);
	assert_eq!(report.missing_image_sources, 0);
	assert!(report.missing_local_links >= 3);
	let journal = std::fs::read_to_string(output.path().join(".wayback-state/captures.jsonl")).unwrap();
	let event: serde_json::Value = serde_json::from_str(journal.lines().last().unwrap()).unwrap();
	assert!(event["references"].as_array().unwrap().iter().any(|reference|
		reference == "http://example.com/forums/viewtopic.php?t=14887"
	), "disabling linked downloads must not discard original query references");
	let before_repair = std::fs::read_to_string(output.path().join("index.html")).unwrap();
	assert_eq!(before_repair.matches("href=").count(), 3);
	assert!(
		before_repair.contains("src='images/unavailable.gif'")
			|| before_repair.contains("src=\"images/unavailable.gif\"")
	);
	assert!(before_repair.contains("https://unrelated.invalid/game.zip"));

	let repair = repair_output_dir(
		client,
		SiteMapper::new("example.com").unwrap(),
		RepairOptions {
			output_dir: output.path().to_owned(),
			archive_root: root,
			match_type: MatchType::Host,
			from: None,
			to: None,
			limit: None,
			strategy: SnapshotStrategy::Latest,
			extra_download_max_bytes: None,
			validate_links: true,
			cancellation: CancellationFlag::new(),
		},
	)
	.await
	.unwrap();
	assert_eq!(repair.missing_image_sources, 0);
	assert_eq!(
		std::fs::read_to_string(output.path().join("index.html")).unwrap(),
		before_repair
	);
}

#[tokio::test]
async fn linked_download_with_unknown_length_respects_only_explicit_cap() {
	let server = MockServer::start().await;
	let root = Url::parse(&server.uri()).unwrap();
	mock_cdx(
		&server,
		"example.com",
		"host",
		"20260911000000 http://example.com/index.html text/html 200 PAGE 100\n",
	)
	.await;
	mock_cdx(
        &server,
        "http://downloads.example.com/game.zip",
        "exact",
        "20260911000000 http://downloads.example.com/game.zip application/zip 200 FILE -\n20260910000000 http://downloads.example.com/game.zip application/zip 200 FILE -\n",
    )
    .await;
	mock_capture(
		&server,
		"20260911000000",
		"http://example.com/index.html",
		200,
		"<html><body><a href='http://downloads.example.com/game.zip'>Download</a></body></html>",
	)
	.await;
	mock_capture(
		&server,
		"20260911000000",
		"http://downloads.example.com/game.zip",
		404,
		"Not found",
	)
	.await;
	mock_capture(
		&server,
		"20260910000000",
		"http://downloads.example.com/game.zip",
		200,
		include_str!("fixtures/empty.zip"),
	)
	.await;

	for (cap, expected_downloads) in [(8, 0), (u64::MAX, 1)] {
		let output = tempfile::tempdir().unwrap();
		let client = build_client("preservation-test", Duration::from_secs(5), Vec::new()).unwrap();
		let query = CdxQuery::new(
			"example.com".to_owned(),
			MatchType::Host,
			SnapshotStrategy::Latest,
			root.clone(),
		);
		let report = download_site(
			client,
			SiteMapper::new("example.com").unwrap(),
			query,
			options(output.path(), Some(cap)),
		)
		.await
		.unwrap();
		assert_eq!(report.failed, 0);
		assert_eq!(report.extra_downloads, expected_downloads);
		let destination = output.path().join("_hosts/downloads.example.com/game.zip");
		assert_eq!(destination.exists(), expected_downloads == 1);
		if expected_downloads == 1 {
			assert_eq!(std::fs::read(destination).unwrap(), include_bytes!("fixtures/empty.zip"));
		}
	}
}

#[tokio::test]
async fn missing_selected_replays_fall_back_for_pages_and_binaries() {
	let server = MockServer::start().await;
	let root = Url::parse(&server.uri()).unwrap();
	let output = tempfile::tempdir().unwrap();
	let client = build_client("preservation-test", Duration::from_secs(5), Vec::new()).unwrap();
	mock_cdx(&server, "example.com", "host", "20260911000000 http://example.com/index.html text/html 200 PAGE 100\n20260911000000 http://example.com/game.zip application/zip 200 FILE 100\n").await;
	for (name, mime, body) in [
		(
			"index.html",
			"text/html",
			"<html><body>Archived content</body></html>",
		),
		("game.zip", "application/zip", include_str!("fixtures/empty.zip")),
	] {
		let original = format!("http://example.com/{name}");
		mock_cdx(
			&server,
			&original,
			"exact",
			&format!(
				"20260911000000 {original} {mime} 200 SAME 100\n20260910000000 {original} {mime} 200 SAME 100\n"
			),
		)
		.await;
		mock_capture(&server, "20260911000000", &original, 404, "Not found").await;
		mock_capture(&server, "20260910000000", &original, 200, body).await;
	}
	let query = CdxQuery::new(
		"example.com".to_owned(),
		MatchType::Host,
		SnapshotStrategy::Latest,
		root,
	);
	let report = download_site(
		client,
		SiteMapper::new("example.com").unwrap(),
		query,
		options(output.path(), None),
	)
	.await
	.unwrap();
	assert_eq!(report.downloaded, 2);
	assert_eq!(report.failed, 0);
	assert_eq!(report.unavailable_snapshots, 0);
	assert!(
		std::fs::read_to_string(output.path().join("index.html"))
			.unwrap()
			.contains("Archived content")
	);
	assert_eq!(
		std::fs::read(output.path().join("game.zip")).unwrap(),
		include_bytes!("fixtures/empty.zip")
	);
}

#[tokio::test]
async fn failed_alternate_lookup_is_not_reported_as_missing_content() {
	let server = MockServer::start().await;
	let root = Url::parse(&server.uri()).unwrap();
	let output = tempfile::tempdir().unwrap();
	let client = build_client("preservation-test", Duration::from_secs(5), Vec::new()).unwrap();
	mock_cdx(
		&server,
		"example.com",
		"host",
		"20260911000000 http://example.com/index.html text/html 200 PAGE 100\n",
	)
	.await;
	mock_capture(
		&server,
		"20260911000000",
		"http://example.com/index.html",
		404,
		"Not found",
	)
	.await;
	Mock::given(path("/cdx/search/cdx"))
		.and(query_param("matchType", "exact"))
		.respond_with(ResponseTemplate::new(404))
		.mount(&server)
		.await;
	let query = CdxQuery::new(
		"example.com".to_owned(),
		MatchType::Host,
		SnapshotStrategy::Latest,
		root,
	);
	let report = download_site(
		client,
		SiteMapper::new("example.com").unwrap(),
		query,
		options(output.path(), None),
	)
	.await
	.unwrap();
	assert_eq!(report.downloaded, 0);
	assert_eq!(report.unavailable_snapshots, 0);
	assert_eq!(report.failed, 1);
	assert!(!output.path().join("index.html").exists());
}

#[tokio::test]
async fn missing_replay_search_checks_more_than_twenty_captures() {
	let server = MockServer::start().await;
	let root = Url::parse(&server.uri()).unwrap();
	let output = tempfile::tempdir().unwrap();
	let client = build_client("preservation-test", Duration::from_secs(5), Vec::new()).unwrap();
	let original = "http://example.com/index.html";
	let body = "<html><body>Oldest surviving capture</body></html>";
	let mut records = String::new();
	for day in 1..=22 {
		let timestamp = format!("202608{day:02}000000");
		records.push_str(&format!("{timestamp} {original} text/html 200 SAME 100\n"));
		mock_capture(
			&server,
			&timestamp,
			original,
			if day == 1 { 200 } else { 404 },
			body,
		)
		.await;
	}
	mock_cdx(&server, "example.com", "host", &records).await;
	mock_cdx(&server, original, "exact", &records).await;
	let query = CdxQuery::new(
		"example.com".to_owned(),
		MatchType::Host,
		SnapshotStrategy::Latest,
		root,
	);
	// Parallel cases share five-second CDX pacing, so allow time for the whole fixture suite.
	let report = tokio::time::timeout(
		Duration::from_secs(600),
		download_site(
			client,
			SiteMapper::new("example.com").unwrap(),
			query,
			options(output.path(), None),
		),
	)
	.await
	.expect("alternate-capture recovery exceeded the shared pacing test budget")
	.unwrap();
	assert_eq!(report.downloaded, 1);
	assert_eq!(report.unavailable_snapshots, 0);
	assert_eq!(report.failed, 0);
	assert_eq!(
		std::fs::read_to_string(output.path().join("index.html")).unwrap(),
		format!(
			"<!-- Archived from Wayback Machine: {}/web/20260801000000/{original} -->\n{}",
			server.uri(), body.replace("<html>", &format!("<html>{PUBLIC_VIEW_POLICY}"))
		)
	);
	let requests = server.received_requests().await.unwrap();
	assert_eq!(requests.iter().filter(|request| request.url.path() == "/cdx/search/cdx"
		&& request.url.query_pairs().any(|(key, value)| key == "matchType" && value == "exact")).count(), 1);
}

/// New and resumed runs must follow archived page and stylesheet dependencies recursively.
#[tokio::test]
async fn discovers_linked_pages_and_nested_assets_on_new_and_resumed_runs() {
	let server = MockServer::start().await;
	let root = Url::parse(&server.uri()).unwrap();
	let index = "<html><body><a href='forums/viewtopic.php?t=7&amp;p=9'>Topic</a><a href='https://unrelated.invalid/page'>External</a></body></html>";
	let topic = "<html><head><link rel=stylesheet href=//assets.example.com/site.css></head><body><a href='../index.html'>Home</a><a href='next'>Next</a><img srcset='//assets.example.com/a.gif 1x, //assets.example.com/b.gif 2x'></body></html>";
	let captures = [
		("http://example.com/index.html", "text/html", index),
		(
			"http://example.com/forums/viewtopic.php?p=9&t=7",
			"text/html",
			topic,
		),
		(
			"http://example.com/forums/next",
			"text/html",
			"<html><body><a href='viewtopic.php?p=9&amp;t=7'>Back</a></body></html>",
		),
		(
			"http://assets.example.com/site.css",
			"text/css",
			"@import 'theme.css'; body { background: url(nested.gif); }",
		),
		(
			"http://assets.example.com/theme.css",
			"text/css",
			"@font-face { font-family: archive; src: url(font.woff2); }",
		),
		(
			"http://assets.example.com/font.woff2",
			"font/woff2",
			"mock font",
		),
		("http://assets.example.com/a.gif", "image/gif", "mock a"),
		("http://assets.example.com/b.gif", "image/gif", "mock b"),
		(
			"http://assets.example.com/nested.gif",
			"image/gif",
			"mock nested",
		),
	];
	mock_cdx(
		&server,
		"example.com",
		"host",
		"20260911000000 http://example.com/index.html text/html 200 INDEX 100\n",
	)
	.await;
	for (original, mime, body) in captures {
		mock_cdx(
			&server,
			original,
			"exact",
			&format!("20260911000000 {original} {mime} 200 CONTENT 100\n"),
		)
		.await;
		mock_capture(&server, "20260911000000", original, 200, body).await;
	}
	Mock::given(path("/cdx/search/cdx"))
		.and(query_param(
			"url",
			"http://example.com/forums/viewtopic.php?t=7&p=9",
		))
		.respond_with(ResponseTemplate::new(200).set_body_string(
			"20260911000000 http://example.com/forums/viewtopic.php?p=9&t=7 text/html 200 CONTENT 100\n",
		))
		.mount(&server)
		.await;
	let output = tempfile::tempdir().unwrap();
	for resume in [false, true] {
		if resume {
			std::fs::remove_file(output.path().join("_hosts/assets.example.com/nested.gif")).unwrap();
			std::fs::remove_file(output.path().join("_hosts/assets.example.com/font.woff2")).unwrap();
			std::fs::write(
				output.path().join("index.html"),
				"existing local page must not be overwritten",
			)
			.unwrap();
		}
		let client = build_client("preservation-test", Duration::from_secs(5), Vec::new()).unwrap();
		let query = CdxQuery::new(
			"example.com".to_owned(),
			MatchType::Host,
			SnapshotStrategy::Latest,
			root.clone(),
		);
		let mut config = options(output.path(), Some(u64::MAX));
		config.recover_existing = resume;
		let report = download_site(client, SiteMapper::new("example.com").unwrap(), query, config)
		.await
		.unwrap();
		assert_eq!(report.extra_downloads, if resume { 2 } else { 8 });
		assert_eq!(report.failed, 0);
		assert_eq!(report.missing_local_links, 0);
		assert_eq!(
			std::fs::read_to_string(output.path().join("_hosts/assets.example.com/nested.gif"))
				.unwrap(),
			"mock nested"
		);
		assert!(output.path().join("forums/next/index.html").exists());
		assert_eq!(
			std::fs::read(output.path().join("_hosts/assets.example.com/font.woff2")).unwrap(),
			b"mock font"
		);
		if resume {
			assert_eq!(
				std::fs::read_to_string(output.path().join("index.html")).unwrap(),
				"existing local page must not be overwritten"
			);
		}
	}
	for request in server.received_requests().await.unwrap() {
		assert!(request.url.query_pairs().filter(|(key, _)| key == "url")
			.all(|(_, target)| !target.contains("&amp;")), "HTML entity leaked into a CDX lookup: {}", request.url);
		assert!(
			!request
				.url
				.query()
				.unwrap_or_default()
				.contains("unrelated.invalid")
		);
	}
}

/// Versioned resources must use their real URLs at CDX. The exact result takes
/// precedence, and only matching saved CSS editions can supply a missing version.
#[tokio::test]
async fn fresh_download_recovers_versioned_stylesheets_without_querying_generated_names() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let ts = "20090304050607";
	let page = "http://example.com/entries/list.html";
	let base = "http://example.com/assets/reader.css";
	let missing = format!("{base}?ver=3.2b");
	let exact = format!("{base}?ver=5");
	let style = "p { color: teal }";
	let edition = "p { color: indigo }";
	let records = format!("{ts} {page} text/html 200 PAGE 100\n{ts} {base} text/css 200 CSS 42\n{ts} {base}?ver=2 text/css 200 CSS 42\n");
	mock_cdx(&server, "example.com", "host", &records).await;
	mock_cdx(&server, &missing, "exact", "").await;
	mock_cdx(&server, &exact, "exact", &format!("{ts} {exact} text/css 200 NEW 42\n")).await;
	mock_capture(&server, ts, page, 200, &format!("<link rel='stylesheet' href='{missing}'><link rel='stylesheet' href='{exact}'>")).await;
	mock_capture(&server, ts, &exact, 200, edition).await;
	mock_capture(&server, ts, &format!("{base}?ver=2"), 200, style).await;
	mock_capture(&server, ts, base, 200, style).await;
	let report = crawl_example_host(&server, options(output.path(), Some(4096))).await;
	let mapper = SiteMapper::new("example.com").unwrap();
	let read = |url: &str| std::fs::read_to_string(output.path().join(mapper.local_path_for_url(url, "text/css").unwrap()));
	assert_eq!(read(&exact).unwrap(), edition);
	// The exact capture disagrees with the first two. Guessing would lose fidelity.
	assert!(read(&missing).is_err());
	assert_eq!(report.static_asset_aliases_created, 0);
	assert_eq!(report.unique_missing_targets, 1);
	let lookups: Vec<_> = server.received_requests().await.unwrap().into_iter()
		.filter(|r| r.url.path() == "/cdx/search/cdx")
		.filter_map(|r| r.url.query_pairs().find(|(key, _)| key == "url").map(|(_, url)| url.into_owned())).collect();
	assert_eq!(lookups.iter().filter(|url| **url == missing).count(), 1, "{lookups:?}");
	assert!(lookups.iter().all(|url| !url.contains("__q_")), "{lookups:?}");
}

/// An empty build marker and an unversioned capture can independently attest
/// to the same stylesheet. Journal the substitution and preserve the page URL.
#[tokio::test]
async fn identical_css_versions_create_a_traceable_alias() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let ts = "20060101000000";
	let base = "http://example.com/site.css";
	let missing = "http://example.com/site.css?v=201001";
	let body = "main { color: green }";
	mock_cdx(&server, "example.com", "host", &format!("{ts} http://example.com/ text/html 200 PAGE 60\n{ts} {base} text/css 200 CSS 42\n{ts} {base}?v= text/css 200 CSS 42\n")).await;
	mock_cdx(&server, missing, "exact", "").await;
	mock_capture(&server, ts, "http://example.com/", 200, "<link rel='stylesheet' href='site.css?v=201001'>").await;
	mock_capture(&server, ts, base, 200, body).await;
	mock_capture(&server, ts, &format!("{base}?v="), 200, body).await;
	let report = crawl_example_host(&server, options(output.path(), Some(4096))).await;
	assert_eq!(report.static_asset_aliases_created, 1);
	assert_eq!(report.missing_local_links, 0);
	assert_eq!(report.unavailable_static_assets, 0);
	let target = SiteMapper::new("example.com").unwrap().local_path_for_url(missing, "text/css").unwrap();
	assert_eq!(std::fs::read_to_string(output.path().join(&target)).unwrap(), body);
	let journal = std::fs::read_to_string(output.path().join(".wayback-state/aliases.jsonl")).unwrap();
	let alias: serde_json::Value = serde_json::from_str(&journal).unwrap();
	assert_eq!(alias["reason"], "static_asset_identical_css_versions");
	assert_eq!(alias["target_path"], target.to_str().unwrap());
	assert_eq!(alias["source_path"], "site.css");
	assert_eq!(alias["referred_from"], "index.html");
}

/// A legacy query parser can throw after static rewriting. Install a fallback
/// only for saved same-document pages, and only once across resumed crawls.
#[tokio::test]
async fn legacy_query_paging_preserves_static_click_and_keyboard_destinations() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let ts = "20130504000000";
	let page = "http://example.com/collection/";
	let script = "http://example.com/controls.js";
	let next = format!("{page}?page=2");
	let mut records = String::new();
	for url in [page, &next, "http://example.com/collection/?view=2", "http://example.com/other/?page=2"] {
		records.push_str(&format!("{ts} {url} text/html 200 PAGE 200\n"));
	}
	records.push_str(&format!("{ts} {script} application/javascript 200 SCRIPT 120\n"));
	mock_cdx(&server, "example.com", "host", &records).await;
	for url in [&next, "http://example.com/collection/?view=2", "http://example.com/other/?page=2"] {
		mock_capture(&server, ts, url, 200, "<title>More exhibits</title>").await;
	}
	mock_capture(&server, ts, page, 200, r#"<html><body>
		<a href="?page=2" id="next">Next</a>
		<a href="?page=3">Missing</a>
		<a href="?view=2">Other view</a>
		<a href="/other/?page=2">Other page</a>
		<a href="?page=2" target="_blank">New window</a>
		<a href="?page=2#details">Fragment</a>
		<script src="/controls.js"></script></body></html>"#).await;
	mock_capture(&server, ts, script, 200, r#"var a = document.getElementById('next');
		a.onclick = function () { return this.href.split('?')[1].split('&')[0]; };"#).await;
	let config = options(output.path(), None);
	crawl_example_host(&server, config.clone()).await;
	let read = || std::fs::read_to_string(output.path().join("collection/index.html")).unwrap();
	let html = read();
	assert_eq!(html.matches("data-wayback-page=\"\"").count(), 1, "{html}");
	assert_eq!(html.matches("<script data-wayback-paging>").count(), 1);
	assert!(html.contains("href=\"index__q_") && html.contains("location.assign(href)"));
	crawl_example_host(&server, config).await;
	assert_eq!(read(), html);
}

/// Use a thumbnail only when its album link points to the exact page with the missing image.
/// The original must remain missing in validation and replace the preview on a later run.
#[tokio::test]
async fn gallery_shows_confirmed_jxl_thumbnail_until_the_photo_is_recovered() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let stamp = "20150607000000";
	let home = "http://example.com/";
	let page = "http://example.com/album/frame/";
	let image = "http://cdn.example.com/photos/band.jpg";
	let thumb = "http://cdn.example.com/photos/thumbs/band.jpg";
	let records = format!(
		"{stamp} {home} text/html 200 - 100\n{stamp} {page} text/html 200 - 100\n{stamp} {thumb} image/jpeg 200 - 4777\n"
	);
	Mock::given(path("/cdx/search/cdx"))
		.and(query_param("url", "example.com"))
		.respond_with(ResponseTemplate::new(200).set_body_string(&records))
		.up_to_n_times(1).mount(&server).await;
	mock_cdx(&server, "example.com", "host", &format!("{records}{stamp} {image} image/jpeg 200 - 4777\n")).await;
	Mock::given(path("/cdx/search/cdx"))
		.and(query_param("matchType", "exact"))
		.respond_with(ResponseTemplate::new(200).set_body_string(""))
		.mount(&server).await;
	mock_capture(&server, stamp, home, 200, &format!(
		"<html><head></head><body><a href='{page}'><img src='{thumb}' width='150'></a></body></html>"
	)).await;
	mock_capture(&server, stamp, page, 200, &format!(
		"<html><head></head><body><img src='{image}' alt='Band' width='800' height='533'></body></html>"
	)).await;
	for url in [image, thumb] {
		Mock::given(path(format!("/web/{stamp}id_/{url}")))
			.respond_with(ResponseTemplate::new(200).set_body_raw(include_bytes!("fixtures/pattern.jpg").to_vec(), "image/jpeg"))
			.mount(&server).await;
	}
	let config = options(output.path(), Some(u64::MAX));
	let first = crawl_example_host(&server, config.clone()).await;
	let html_path = output.path().join("album/frame/index.html");
	let report = output.path().join(".wayback-state/missing-assets.jsonl");
	let target = "_hosts/cdn.example.com/photos/band.jpg";
	assert_eq!(first.unique_missing_targets, 1);
	assert_eq!(first.unavailable_static_assets, 1);
	assert!(!output.path().join(target).exists());
	let entry: serde_json::Value = serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
	assert_eq!(entry["local_path"], target);
	assert_eq!(entry["reason"], "no_matching_capture");
	assert!(entry["urls"].as_array().unwrap().iter().any(|url| url == image));
	let html = std::fs::read_to_string(&html_path).unwrap();
	assert!(html.contains("srcset=\"../../_hosts/cdn.example.com/photos/thumbs/band.jpg.jxl 1x\""), "{html}");
	assert_eq!(html.matches("Full-size image unavailable").count(), 1);
	let second = crawl_example_host(&server, config).await;
	assert_eq!(second.unique_missing_targets, 0);
	assert_eq!(std::fs::read_to_string(report).unwrap(), "");
	let html = std::fs::read_to_string(html_path).unwrap();
	assert!(html.contains("photos/band.jpg.jxl"), "{html}");
	assert!(!html.contains("srcset") && !html.contains("Full-size image unavailable"), "{html}");
}

/// Missing detail pages must remain visible to validation while visitors can
/// open the best archived image. A later crawl must undo only our changes.
#[tokio::test]
async fn gallery_navigation_recovers_missing_pages_and_preserves_their_original_links() {
	let server = MockServer::start().await;
	let output = tempfile::tempdir().unwrap();
	let stamp = "20150607000000";
	let home = "http://example.com/";
	let mut album = String::from("<html><head></head><body>");
	let mut first = format!("{stamp} {home} text/html 200 - 100\n");
	let mut later = String::new();
	for photo in ["one", "two", "three"] {
		let page = format!("{home}album/{photo}/");
		let thumb = format!("http://cdn.example.com/media/album/thumbs/{photo}.jpg");
		let image = format!("http://cdn.example.com/media/album/{photo}.jpg");
		album.push_str(&format!(r#"<a href="{page}"><img src="{thumb}" width="150" title="Band &amp; friends"></a>"#));
		later.push_str(&format!("{stamp} {page} text/html 200 - 100\n"));
		mock_capture(&server, stamp, &page, 200, &format!("<html><body><img src='{image}'></body></html>")).await;
		for (url, available) in [(&thumb, photo != "three"), (&image, photo != "one")] {
			let records = if available { &mut first } else { &mut later };
			records.push_str(&format!("{stamp} {url} image/jpeg 200 - 4777\n"));
			Mock::given(path(format!("/web/{stamp}id_/{url}")))
				.respond_with(ResponseTemplate::new(200).set_body_raw(include_bytes!("fixtures/pattern.jpg").to_vec(), "image/jpeg"))
				.mount(&server).await;
		}
	}
	album.push_str("</body></html>");
	mock_capture(&server, stamp, home, 200, &album).await;
	Mock::given(path("/cdx/search/cdx"))
		.and(query_param("url", "example.com"))
		.respond_with(ResponseTemplate::new(200).set_body_string(&first))
		.up_to_n_times(2).mount(&server).await;
	mock_cdx(&server, "example.com", "host", &format!("{first}{later}")).await;

	let config = options(output.path(), None);
	let report = crawl_example_host(&server, config.clone()).await;
	let album_file = output.path().join("index.html");
	let saved = std::fs::read_to_string(&album_file).unwrap();
	assert_eq!(report.failed, 0);
	assert_eq!(saved.matches("data-wayback-detail-href=").count(), 3, "{saved}");
	assert!(saved.contains(r#"<a data-wayback-detail-href="album/one/index.html">"#), "{saved}");
	assert_eq!(saved.matches("Original photograph unavailable in this archive.").count(), 1);
	for photo in ["two", "three"] {
		let image = format!("_hosts/cdn.example.com/media/album/{photo}.jpg.jxl");
		assert!(saved.contains(&format!(r#"href="{image}""#)) && output.path().join(image).is_file());
	}
	assert!(saved.contains(r#"srcset="_hosts/cdn.example.com/media/album/three.jpg.jxl 1x""#), "{saved}");
	let validation = webarchive_downloader_rust::link_validation::validate_local_links(output.path()).unwrap();
	assert_eq!(validation.unique_missing_targets(), 4);
	for photo in ["one", "two", "three"] {
		let page = format!("album/{photo}/index.html");
		assert!(validation.missing.iter().any(|link| link.href == page));
		assert!(!output.path().join(page).exists());
	}
	assert_eq!(crawl_example_host(&server, config.clone()).await.downloaded, 0);
	assert_eq!(std::fs::read_to_string(&album_file).unwrap(), saved);

	let resumed = crawl_example_host(&server, config).await;
	assert_eq!(resumed.unique_missing_targets, 0);
	let restored = std::fs::read_to_string(&album_file).unwrap();
	assert!(!restored.contains("data-wayback-") && !restored.contains("srcset="), "{restored}");
	assert_eq!(restored.matches(r#"title="Band &amp; friends""#).count(), 3);
	for photo in ["one", "two", "three"] {
		assert!(restored.contains(&format!(r#"href="album/{photo}/index.html""#)), "{restored}");
	}
}

/// Original-only albums have no saved thumbnails to trigger the preview pass.
/// Check plain JPEG output, the public-view opt-out and the original link audit.
#[tokio::test]
async fn gallery_direct_link_only_in_public_view_when_no_thumbnail_survives() {
	use webarchive_downloader_rust::downloader::{PreservationOptions, download_site_with_preservation};

	let server = MockServer::start().await;
	let stamp = "20150607000000";
	let home = "http://example.com/";
	let original = "http://example.com/trip/frame.jpg";
	mock_cdx(&server, "example.com", "host", &format!(
		"{stamp} {home} text/html 200 - 100\n{stamp} {original} image/jpeg 200 - 4777\n"
	)).await;
	mock_capture(&server, stamp, home, 200,
		r#"<html><body><a href="trip/frame.html"><img width="120" src="trip/thumbs/frame.jpg"></a></body></html>"#
	).await;
	Mock::given(path(format!("/web/{stamp}id_/{original}")))
		.respond_with(ResponseTemplate::new(200).set_body_raw(include_bytes!("fixtures/pattern.jpg").to_vec(), "image/jpeg"))
		.mount(&server).await;

	for no_museum in [false, true] {
		let output = tempfile::tempdir().unwrap();
		let report = download_site_with_preservation(
			build_client("gallery-test", Duration::from_secs(5), Vec::new()).unwrap(),
			SiteMapper::new("example.com").unwrap(),
			CdxQuery::new("example.com".into(), MatchType::Host, SnapshotStrategy::Latest, Url::parse(&server.uri()).unwrap()),
			options(output.path(), None),
			PreservationOptions { no_museum, jpeg_xl: false, ..PreservationOptions::default() },
		).await.unwrap();
		assert_eq!(report.unique_missing_targets, 2);
		let html = std::fs::read_to_string(output.path().join("index.html")).unwrap();
		assert!(html.contains(r#"src="trip/thumbs/frame.jpg""#), "{html}");
		assert_eq!(html.contains(r#" href="trip/frame.html""#), no_museum, "{html}");
		assert_eq!(html.contains(r#" href="trip/frame.jpg""#), !no_museum, "{html}");
		assert_eq!(html.contains("data-wayback-detail-href"), !no_museum, "{html}");
	}
}
