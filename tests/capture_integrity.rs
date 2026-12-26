//! End-to-end preservation checks against a mock CDX index and identity replay server.

use std::io::{Cursor, Write};
use std::path::Path;

use data_encoding::BASE32_NOPAD;
use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use serde_json::Value;
use wiremock::matchers::{path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const NEW: &str = "20070101000000";
const OLD: &str = "20060101000000";

/// Computes the digest of the archived content independently of the downloader's verifier.
fn sha1(bytes: &[u8]) -> String {
    BASE32_NOPAD.encode(digest(&SHA1_FOR_LEGACY_USE_ONLY, bytes).as_ref())
}

/// Constructs a small historical DOS executable header with a correctly sized image.
fn dos_image() -> Vec<u8> {
    let mut body = vec![0; 48];
    body[..10].copy_from_slice(&[b'M', b'Z', 48, 0, 1, 0, 0, 0, 2, 0]);
    body
}

/// Builds a ZIP with a stored member whose data may be corrupted independently of its CRC.
fn game_zip() -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.start_file("manual.txt", options).unwrap();
    zip.write_all(b"historic game manual").unwrap();
    zip.finish().unwrap().into_inner()
}

/// Generates an origin's HTTP representation for a mock identity replay.
async fn encode_http_body(coding: &str, body: &[u8]) -> Vec<u8> {
    use async_compression::tokio::write::{BrotliEncoder, GzipEncoder, ZlibEncoder};
    use tokio::io::{AsyncWrite, AsyncWriteExt};
    let mut bytes = Vec::new();
    let mut encoder: Box<dyn AsyncWrite + Unpin + '_> = match coding {
        "br" => Box::new(BrotliEncoder::new(&mut bytes)),
        "gzip" => Box::new(GzipEncoder::new(&mut bytes)),
        "deflate" => Box::new(ZlibEncoder::new(&mut bytes)),
        _ => unreachable!(),
    };
    encoder.write_all(body).await.unwrap();
    encoder.shutdown().await.unwrap();
    drop(encoder);
    bytes
}

/// The archive can index the origin's encoded payload or a payload compressed only during replay.
#[tokio::test]
async fn publishes_decoded_files_when_the_index_matches_the_encoded_or_decoded_representation() {
    let server = MockServer::start().await;
    let output = tempfile::tempdir().unwrap();
    let mut discovery = String::new();
    let css = "body { color: teal; }\n".repeat(20);
    let binary = dos_image();
    for (name, mime, plain, coding, indexed_encoded) in [
        ("album.css", "text/css", css.as_bytes(), "gzip", true),
        (
            "setup.exe",
            "application/octet-stream",
            binary.as_slice(),
            "br",
            true,
        ),
        (
            "manual.bin",
            "application/octet-stream",
            css.as_bytes(),
            "deflate",
            false,
        ),
    ] {
        let encoded = encode_http_body(coding, plain).await;
        let indexed = if indexed_encoded {
            encoded.as_slice()
        } else {
            plain
        };
        let origin_length = indexed.len().to_string();
        let url = format!("http://example.com/{name}");
        let row = format!("{NEW} {url} {mime} 200 {} -\n", sha1(indexed));
        discovery += &row;
        Mock::given(path("/cdx/search/cdx"))
            .and(query_param("url", &url))
            .and(query_param("matchType", "exact"))
            .respond_with(ResponseTemplate::new(200).set_body_string(row))
            .mount(&server)
            .await;
        Mock::given(path(format!("/web/{NEW}id_/{url}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(encoded)
                    .insert_header("content-type", mime)
                    .insert_header("content-encoding", coding)
                    .insert_header("x-archive-orig-content-length", origin_length),
            )
            .mount(&server)
            .await;
    }
    let result = download(&server, output.path(), discovery).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        std::fs::read(output.path().join("album.css")).unwrap(),
        css.as_bytes()
    );
    assert_eq!(
        std::fs::read(output.path().join("setup.exe")).unwrap(),
        binary
    );
    assert_eq!(
        std::fs::read(output.path().join("manual.bin")).unwrap(),
        css.as_bytes()
    );
}

/// Invalid compression, conflicting metadata and incomplete ranges must all try an older capture.
#[tokio::test]
async fn retries_invalid_encoded_captures_without_publishing_partial_data() {
    let server = MockServer::start().await;
    let output = tempfile::tempdir().unwrap();
    let plain = b"the original album description".repeat(32);
    let encoded = encode_http_body("gzip", &plain).await;
    let old = b"older surviving capture";
    let mut discovery = String::new();
    for (name, mime, status, payload, indexed, origin_length) in [
        // The compressed bytes match CDX, but the gzip trailer is incomplete.
        (
            "truncated.html",
            "text/html",
            200,
            &encoded[..encoded.len() - 6],
            &encoded[..encoded.len() - 6],
            encoded.len() - 6,
        ),
        // Length and SHA-1 describe two different representations.
        (
            "inconsistent.bin",
            "application/octet-stream",
            200,
            &encoded[..],
            &encoded[..],
            plain.len(),
        ),
        // Content-Range must cover all wire bytes even when the decoded bytes have the expected length.
        (
            "partial.bin",
            "application/octet-stream",
            206,
            &encoded[..],
            &plain[..],
            plain.len(),
        ),
    ] {
        discovery += &captures(
            &server,
            name,
            mime,
            &[
                (NEW, sha1(indexed), status, payload),
                (OLD, sha1(old), 200, old),
            ],
        )
        .await;
        let mut response = ResponseTemplate::new(status)
            .set_body_bytes(payload)
            .insert_header("content-encoding", "gzip")
            .insert_header("x-archive-orig-content-length", origin_length.to_string());
        if status == 206 {
            response = response.insert_header(
                "content-range",
                format!("bytes 0-{}/{}", plain.len() - 1, plain.len()),
            );
        }
        Mock::given(path(format!("/web/{NEW}id_/http://example.com/{name}")))
            .respond_with(response)
            .with_priority(1)
            .mount(&server)
            .await;
    }
    let result = download(&server, output.path(), discovery).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    for name in ["inconsistent.bin", "partial.bin"] {
        assert_eq!(std::fs::read(output.path().join(name)).unwrap(), old);
    }
    let html = std::fs::read_to_string(output.path().join("truncated.html")).unwrap();
    assert!(
        html.contains(OLD) && html.ends_with("older surviving capture"),
        "{html}"
    );
}

/// Registers exact CDX and replay responses and returns the selected host-discovery row.
async fn captures(
    server: &MockServer,
    name: &str,
    mime: &str,
    rows: &[(&str, String, u16, &[u8])],
) -> String {
    let url = format!("http://example.com/{name}");
    let mut cdx = String::new();
    for (date, hash, status, body) in rows {
        cdx.push_str(&format!("{date} {url} {mime} 200 {hash} -\n"));
        Mock::given(path(format!("/web/{date}id_/{url}")))
            .respond_with(ResponseTemplate::new(*status).set_body_bytes(body.to_vec()))
            .mount(server)
            .await;
    }
    Mock::given(path("/cdx/search/cdx"))
        .and(query_param("url", &url))
        .and(query_param("matchType", "exact"))
        .and(query_param("from", "2000"))
        .and(query_param("to", "2010"))
        .respond_with(ResponseTemplate::new(200).set_body_string(cdx.clone()))
        .mount(server)
        .await;
    format!("{}\n", cdx.lines().next().unwrap())
}

/// Runs the normal CLI in a fresh directory and constrains all lookups to the configured dates.
async fn download(server: &MockServer, root: &Path, discovery: String) -> std::process::Output {
    Mock::given(path("/cdx/search/cdx"))
        .and(query_param("matchType", "host"))
        .respond_with(ResponseTemplate::new(200).set_body_string(discovery))
        .expect(1)
        .mount(server)
        .await;
    let root = root.to_owned();
    let uri = server.uri();
    tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_webarchive-downloader-rust"))
            .args([
                "example.com",
                "--archive-root",
                &uri,
                "--match-type",
                "host",
                "--from",
                "2000",
                "--to",
                "2010",
                "--max-extra-download-size-mib",
                "0",
                "--output",
            ])
            .arg(root)
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}

/// Verifies both same-digest and different-version replacements, raw text before rewriting,
/// and a filename whose original publication was malformed even though its digest matches.
#[tokio::test]
async fn fresh_download_recovers_verified_payloads_and_journals_the_actual_capture() {
    let server = MockServer::start().await;
    let output = tempfile::tempdir().unwrap();
    let exe = dos_image();
    let html = b"<html><body>historical text</body></html>";
    let mut discovery = captures(
        &server,
        "setup.EXE",
        "application/octet-stream",
        &[
            (NEW, sha1(&exe), 200, b"truncated during replay"),
            ("20060601000000", "-".into(), 200, &exe),
            (OLD, sha1(&exe), 200, &exe),
        ],
    )
    .await;
    discovery += &captures(
        &server,
        "manual.html",
        "text/html",
        &[
            (NEW, sha1(b"newer manual"), 200, b"incorrect capture"),
            (OLD, sha1(html), 200, html),
        ],
    )
    .await;
    let zip = game_zip();
    let mut broken = zip.clone();
    let start = broken.windows(8).position(|w| w == b"historic").unwrap();
    broken[start] ^= 1;
    discovery += &captures(
        &server,
        "download.zip",
        "application/zip",
        &[
            (NEW, sha1(&broken), 200, &broken),
            (OLD, sha1(&zip), 200, &zip),
        ],
    )
    .await;
    discovery += &captures(
        &server,
        "legacy.exe",
        "application/octet-stream",
        &[
            (NEW, "-".into(), 200, b"<html>object missing</html>"),
            (OLD, "-".into(), 200, &exe),
        ],
    )
    .await;
    discovery += &captures(
        &server,
        "opaque.dat",
        "application/octet-stream",
        &[(NEW, "-".into(), 200, b"unindexed bytes")],
    )
    .await;
    discovery += &captures(
        &server,
        "partial.dat",
        "application/octet-stream",
        &[
            (NEW, "-".into(), 206, b"incomplete range"),
            (OLD, "-".into(), 200, b"all data"),
        ],
    )
    .await;
    let gif =
        b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;";
    let missing = b"<html>Image missing</html>";
    discovery += &captures(
        &server,
        "badge.gif",
        "image/gif",
        &[
            (NEW, sha1(missing), 200, missing),
            (OLD, "-".into(), 200, gif),
        ],
    )
    .await;
    let result = download(&server, output.path(), discovery).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(std::fs::read(output.path().join("setup.EXE")).unwrap(), exe);
    assert_eq!(
        std::fs::read(output.path().join("legacy.exe")).unwrap(),
        exe
    );
    assert_eq!(
        std::fs::read(output.path().join("download.zip")).unwrap(),
        zip
    );
    assert_eq!(
        std::fs::read(output.path().join("opaque.dat")).unwrap(),
        b"unindexed bytes"
    );
    assert_eq!(
        std::fs::read(output.path().join("partial.dat")).unwrap(),
        b"all data"
    );
    assert_eq!(std::fs::read(output.path().join("badge.gif")).unwrap(), gif);
    let page = std::fs::read_to_string(output.path().join("manual.html")).unwrap();
    assert!(page.contains("historical text") && page.contains(OLD));
    let journal =
        std::fs::read_to_string(output.path().join(".wayback-state/captures.jsonl")).unwrap();
    let entries: Vec<Value> = journal
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for name in [
        "setup.EXE",
        "manual.html",
        "download.zip",
        "legacy.exe",
        "partial.dat",
        "badge.gif",
    ] {
        assert!(
            entries.iter().any(|e| e["local_path"] == name
                && e["outcome"] == "downloaded"
                && e["record"]["timestamp"] == OLD),
            "{name}: {journal}"
        );
    }
}

/// An unavailable final alternative must not hide the failed verification or publish partial bytes.
#[tokio::test]
async fn exhausting_invalid_captures_fails_run_and_keeps_the_destination_empty() {
    let server = MockServer::start().await;
    let output = tempfile::tempdir().unwrap();
    let row = captures(
        &server,
        "data.bin",
        "application/octet-stream",
        &[
            (NEW, sha1(b"expected"), 200, b"wrong"),
            (OLD, sha1(b"alternate"), 404, b"gone"),
        ],
    )
    .await;
    let result = download(&server, output.path(), row).await;
    assert_eq!(
        result.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        String::from_utf8_lossy(&result.stdout).contains("downloads failing integrity checks: 1")
    );
    assert!(!output.path().join("data.bin").exists());
    assert!(std::fs::read_dir(output.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".webarchive-")
    }));
    let journal =
        std::fs::read_to_string(output.path().join(".wayback-state/captures.jsonl")).unwrap();
    assert!(journal.contains("CDX SHA-1") && journal.contains(&sha1(b"wrong")));
}

/// Legacy ARC image captures whose historical CDX SHA-1 disagrees with the replay body
/// must still be saved when no alternate date matches SHA-1, `x-archive-orig-content-length`
/// matches the delivered byte count, and full image structure verification passes.
/// An alternate date with a matching SHA-1 must still take precedence, and truncated images
/// must still be rejected.
#[tokio::test]
async fn accepts_structurally_verified_legacy_image_fallback_after_exhausting_sha1_matches() {
    let server = MockServer::start().await;
    let output = tempfile::tempdir().unwrap();
    let gif =
        b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;";
    let jpeg: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x06, b'J', b'F', b'I', b'F', 0xFF, 0xC0, 0x00, 0x0B, 0x08,
        0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00, 0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00,
        0x00, 0x3F, 0x00, 0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD9,
    ];
    let gif_alt =
        b"GIF89a\x01\0\x01\0\x80\0\0\xff\0\0\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;";

    // 1. Single capture with legacy CDX SHA-1 mismatch, exact origin length, valid JPEG -> accepted.
    let single_url = "http://example.com/legacy.jpg";
    let single_row = format!("{NEW} {single_url} image/jpeg 200 {} -\n", sha1(b"arc-header+body"));
    Mock::given(path("/cdx/search/cdx"))
        .and(query_param("url", single_url))
        .and(query_param("matchType", "exact"))
        .respond_with(ResponseTemplate::new(200).set_body_string(&single_row))
        .mount(&server)
        .await;
    Mock::given(path(format!("/web/{NEW}id_/{single_url}")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/jpeg")
                .insert_header("x-archive-orig-content-length", jpeg.len().to_string())
                .set_body_bytes(jpeg.to_vec()),
        )
        .mount(&server)
        .await;

    // 2. Two captures: NEW has legacy mismatch + valid GIF, OLD has exact SHA-1 match -> OLD wins.
    let preferred_url = "http://example.com/prefer-sha1.gif";
    let preferred_cdx = format!(
        "{NEW} {preferred_url} image/gif 200 {} -\n{OLD} {preferred_url} image/gif 200 {} -\n",
        sha1(b"wrong-new-digest"),
        sha1(gif_alt)
    );
    Mock::given(path("/cdx/search/cdx"))
        .and(query_param("url", preferred_url))
        .and(query_param("matchType", "exact"))
        .respond_with(ResponseTemplate::new(200).set_body_string(&preferred_cdx))
        .mount(&server)
        .await;
    Mock::given(path(format!("/web/{NEW}id_/{preferred_url}")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/gif")
                .insert_header("x-archive-orig-content-length", gif.len().to_string())
                .set_body_bytes(gif.to_vec()),
        )
        .mount(&server)
        .await;
    Mock::given(path(format!("/web/{OLD}id_/{preferred_url}")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/gif")
                .insert_header("x-archive-orig-content-length", gif_alt.len().to_string())
                .set_body_bytes(gif_alt.to_vec()),
        )
        .mount(&server)
        .await;

    let discovery = format!(
        "{single_row}{NEW} {preferred_url} image/gif 200 {} -\n",
        sha1(b"wrong-new-digest")
    );
    let result = download(&server, output.path(), discovery).await;
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(std::fs::read(output.path().join("legacy.jpg")).unwrap(), jpeg);
    assert_eq!(
        std::fs::read(output.path().join("prefer-sha1.gif")).unwrap(),
        gif_alt
    );
    assert!(std::fs::read_dir(output.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".webarchive-")
    }));
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("accepted structurally verified image despite CDX SHA-1 mismatch"),
        "{stderr}"
    );
    let journal =
        std::fs::read_to_string(output.path().join(".wayback-state/captures.jsonl")).unwrap();
    assert!(journal.contains("accepted structurally verified image"), "{journal}");

    // 3. A truncated JPEG with matching origin length and wrong CDX SHA-1 must still fail.
    let truncated_server = MockServer::start().await;
    let truncated_output = tempfile::tempdir().unwrap();
    let truncated = &jpeg[..jpeg.len() - 2];
    let bad_url = "http://example.com/truncated.jpg";
    let bad_row = format!("{NEW} {bad_url} image/jpeg 200 {} -\n", sha1(jpeg));
    Mock::given(path("/cdx/search/cdx"))
        .and(query_param("url", bad_url))
        .and(query_param("matchType", "exact"))
        .respond_with(ResponseTemplate::new(200).set_body_string(&bad_row))
        .mount(&truncated_server)
        .await;
    Mock::given(path(format!("/web/{NEW}id_/{bad_url}")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/jpeg")
                .insert_header("x-archive-orig-content-length", truncated.len().to_string())
                .set_body_bytes(truncated.to_vec()),
        )
        .mount(&truncated_server)
        .await;
    let bad_result = download(&truncated_server, truncated_output.path(), bad_row).await;
    assert_eq!(bad_result.status.code(), Some(1));
    assert!(!truncated_output.path().join("truncated.jpg").exists());
}

/// An indexed response can change between replays. A late exact retry must discover
/// dependencies and clear the failure, while a repeated mismatch remains unpublished.
#[tokio::test]
async fn rechecks_exact_digest_once_and_discovers_new_dependencies() {
    let server = MockServer::start().await;
    let out = tempfile::tempdir().unwrap();
    let mut index = String::new();
    for (file, mime, expected, recover) in [
        ("index.html", "text/html", "<p>Collection</p><img src='recovered.png'>", true),
        ("media.dat", "application/octet-stream", "audio", true),
        ("broken.dat", "application/octet-stream", "expected", false),
    ] {
        let url = format!("http://example.com/{file}");
        let row = format!("{NEW} {url} {mime} 200 {} -\n", sha1(expected.as_bytes()));
        index.push_str(&row);
        Mock::given(path("/cdx/search/cdx")).and(query_param("url", &url))
            .respond_with(ResponseTemplate::new(200).set_body_string(row)).mount(&server).await;
        let replay = format!("/web/{NEW}id_/{url}");
        Mock::given(path(replay.clone())).respond_with(ResponseTemplate::new(200).set_body_string("wrong"))
            .up_to_n_times(1).expect(1).mount(&server).await;
        Mock::given(path(replay)).respond_with(ResponseTemplate::new(200)
            .set_body_string(if recover { expected } else { "wrong again" }))
            .expect(1).mount(&server).await;
    }
    let image = "http://example.com/recovered.png";
    Mock::given(path("/cdx/search/cdx")).and(query_param("url", "example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_string(index)).mount(&server).await;
    Mock::given(path("/cdx/search/cdx")).and(query_param("url", image))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!("{NEW} {image} image/png 200 {} -\n", sha1(b"png"))))
        .mount(&server).await;
    Mock::given(path(format!("/web/{NEW}id_/{image}"))).respond_with(ResponseTemplate::new(200).set_body_string("png"))
        .expect(1).mount(&server).await;
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_webarchive-downloader-rust"))
        .args(["example.com", "--archive-root", &server.uri(), "--output"]).arg(out.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert_eq!(result.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("downloads failing integrity checks: 1") && stdout.contains("failed: 1"), "{stdout}");
    assert!(stdout.contains("digest mismatches"), "{stdout}");
    assert_eq!(std::fs::read(out.path().join("media.dat")).unwrap(), b"audio");
    assert_eq!(std::fs::read(out.path().join("recovered.png")).unwrap(), b"png");
    assert!(!out.path().join("broken.dat").exists());
}

/// The second build uses the same original responses, even for HTTP-compressed entities.
/// It can opt out of presentation changes without inheriting rewritten bytes from the first.
#[tokio::test]
async fn cached_fresh_build_preserves_raw_captures_and_feed_types() {
    let server = MockServer::start().await;
    let root = tempfile::tempdir().unwrap();
    let cache = root.path().join("private");
    let home = r#"<!doctype html><html><head><link rel="alternate" href="/rss/" type="application/rss+xml"></head>
        <body><script src="/app.js"></script><script>ga('send','pageview');localNav();</script>
        <iframe src="https://social.test/box"></iframe><img src="//counter.yadro.ru/hit">
        <img src="/album.jpg"><form action="/remote"><button>Send</button></form></body></html>"#;
    let js = "function localNav(){};function keepalive(){img.src='/ajax/service/ping?t='+Date.now();}";
    let mut rows = String::new();
    for (file, mime, content) in [
        ("", "text/html", home),
        ("orphan.html", "text/html", "<title>Lost article</title>"),
        ("app.js", "application/javascript", js),
        ("rss/", "application/rss+xml", "<rss version='2.0'></rss>"),
        ("album.jpg", "image/jpeg", "image bytes"),
    ] {
        let original = format!("http://example.com/{file}");
        let encoded = encode_http_body("gzip", content.as_bytes()).await;
        let indexed = if file == "app.js" { content.as_bytes() } else { &encoded };
        rows.push_str(&format!("{NEW} {original} {mime} 200 {} -\n", sha1(indexed)));
        Mock::given(path(format!("/web/{NEW}id_/{original}")))
            .respond_with(ResponseTemplate::new(200).insert_header("content-encoding", "gzip")
                .insert_header("content-type", mime).set_body_bytes(encoded))
            .up_to_n_times(1).expect(1).mount(&server).await;
    }
    Mock::given(path("/cdx/search/cdx")).and(query_param("url", "example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_string(rows)).expect(3).mount(&server).await;
    for (name, option) in [("public", None), ("legacy", Some("--no-museum")), ("raw", Some("--no-rewrite"))] {
        let output = root.path().join(name);
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_webarchive-downloader-rust"))
            .args(["example.com", "--archive-root", &server.uri(), "--max-extra-download-size-mib", "0"])
            .args(option).arg("--capture-cache")
            .arg(&cache).arg("--output").arg(&output).output().unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(result.status.success(), "{stdout}\n{}", String::from_utf8_lossy(&result.stderr));
        if name != "public" { assert_eq!(stdout.matches("verified cache hit").count(), 5, "{stdout}"); }
        let html = std::fs::read_to_string(output.join("index.html")).unwrap();
        let script = std::fs::read_to_string(output.join("app.js")).unwrap();
        assert_eq!(std::fs::read(output.join("album.jpg")).unwrap(), b"image bytes");
        assert_eq!(std::fs::read(output.join("rss/index.xml")).unwrap(), b"<rss version='2.0'></rss>");
        if name == "raw" {
            assert_eq!(html, home);
            assert_eq!(script, js);
        } else {
            assert!(html.contains("rss/index.xml") && html.contains("localNav()"), "{html}");
            assert_eq!(html.contains("Content-Security-Policy"), name == "public");
            for marker in ["ga('send'", "counter.yadro", "social.test"] {
                assert_eq!(html.contains(marker), name == "legacy", "{html}");
            }
            assert!(script.contains("localNav"));
            assert_eq!(script.contains("/ajax/service/ping"), name == "legacy", "{script}");
        }
        let index = output.join("unreachable.html");
        assert_eq!(index.exists(), name != "raw");
        if name != "raw" {
            let contents = std::fs::read_to_string(index).unwrap();
            assert!(contents.contains("Lost article") && !contents.contains("rss/index.xml"));
        }
    }
}
