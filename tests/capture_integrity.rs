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
