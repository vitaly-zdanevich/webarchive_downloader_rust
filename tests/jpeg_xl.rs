//! Reversible JPEG XL publishing against a mock CDX inventory and identity replays.
use std::fs;
use std::path::Path;
use std::process::Command;

use data_encoding::BASE32_NOPAD;
use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use wiremock::matchers::{path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

// Synthetic JPEGs encoded with cjpeg. A 96x96 RGB pattern benefits from
// recompression, while container overhead makes the solid 32x32 image larger.
const PATTERN: &[u8] = include_bytes!("fixtures/pattern.jpg");
const BLACK: &[u8] = include_bytes!("fixtures/black.jpg");

/// Serve real JPEG bytes and CDX digests so every conversion follows replay verification.
async fn site(records: &[(&str, &str, &[u8])]) -> MockServer {
    let server = MockServer::start().await;
    let timestamp = "20070101000000";
    let mut rows = String::new();
    for &(name, mime, bytes) in records {
        let url = format!("http://example.com/{name}");
        let sha = BASE32_NOPAD.encode(digest(&SHA1_FOR_LEGACY_USE_ONLY, bytes).as_ref());
        rows.push_str(&format!(
            "{timestamp} {url} {mime} 200 {sha} {}\n",
            bytes.len()
        ));
        Mock::given(path(format!("/web/{timestamp}id_/{url}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(bytes.to_vec())
                    .insert_header("content-type", mime),
            )
            .mount(&server)
            .await;
    }
    Mock::given(path("/cdx/search/cdx"))
        .and(query_param("url", "example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_string(rows))
        .mount(&server)
        .await;
    server
}

/// Run the public CLI and fail the test if any recognized reference is broken.
async fn download(server: &MockServer, root: &Path, flags: &[&str]) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_webarchive-downloader-rust"));
    command
        .args(["example.com", "--archive-root", &server.uri(), "--output"])
        .arg(root)
        .args(["--max-extra-download-size-mib", "0"])
        .args(flags);
    if !flags.contains(&"--no-validate-links") && !flags.contains(&"--no-rewrite") {
        command.arg("--strict-validate-links");
    }
    let output = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

/// Check the public file and every static reference. No JPEG replay is needed on resume.
#[tokio::test]
async fn defaults_to_smaller_reversible_images_and_resumes_without_redownloading() {
    let html = br##"<link rel="stylesheet" href="/css/main.css">
        <a href="/photos/P.JPEG#detail">Full</a>
        <picture><source type="image/jpeg" srcset="/photos/P.JPEG 2x">
        <img src="/photos/P.JPEG" srcset="/tiny.jpg 1x, /photos/P.JPEG 2x"
          style="background:url(/photos/P.JPEG)" onmouseover="this.src='/photos/P.JPEG'"></picture>
        <script>const photo = '/photos/P.JPEG';</script><script src="/js/gallery.js"></script>
        <a href="https://elsewhere.test/photos/P.JPEG">Original</a>"##;
    let server = site(&[
        ("album/index.html", "text/html", html),
        ("photos/P.JPEG", "image/jpeg", PATTERN),
        ("tiny.jpg", "image/jpeg", BLACK),
        (
            "css/main.css",
            "text/css",
            b"body { background:url(/photos/P.JPEG) }",
        ),
        (
            "js/gallery.js",
            "text/javascript",
            b"new Image().src = '/photos/P.JPEG';",
        ),
    ])
    .await;
    let output = tempfile::tempdir().unwrap();
    let root = output.path();
    let log = download(&server, root, &[]).await;
    let jxl = fs::read(root.join("photos/P.JPEG.jxl")).unwrap();
    assert!(jxl.len() < PATTERN.len());
    assert_eq!(
        jpxl_decode::reconstruct_jpeg(&jxl, &Default::default()).unwrap(),
        PATTERN
    );
    assert!(
        log.contains(&format!(
            "1 replaced, 1 kept, {} bytes saved",
            PATTERN.len() - jxl.len()
        )),
        "{log}"
    );
    assert!(!root.join("photos/P.JPEG").exists());
    assert_eq!(fs::read(root.join("tiny.jpg")).unwrap(), BLACK);
    assert!(!root.join("tiny.jpg.jxl").exists());
    let page = fs::read_to_string(root.join("album/index.html")).unwrap();
    assert!(page.contains("../photos/P.JPEG.jxl#detail"), "{page}");
    assert!(
        page.contains("../tiny.jpg 1x, ../photos/P.JPEG.jxl 2x"),
        "{page}"
    );
    assert!(
        page.contains("https://elsewhere.test/photos/P.JPEG"),
        "{page}"
    );
    assert_eq!(page.matches("../photos/P.JPEG.jxl").count(), 7, "{page}");
    assert!(page.contains("type=\"image/jxl\""), "{page}");
    for name in ["css/main.css", "js/gallery.js"] {
        let file = fs::read_to_string(root.join(name)).unwrap();
        assert!(file.contains("../photos/P.JPEG.jxl"), "{file}");
    }
    download(&server, root, &[]).await;
    assert_eq!(
        page,
        fs::read_to_string(root.join("album/index.html")).unwrap()
    );
    assert_eq!(jxl, fs::read(root.join("photos/P.JPEG.jxl")).unwrap());
    assert!(!root.join("photos/P.JPEG").exists());
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.url.path().ends_with("/photos/P.JPEG"))
            .count(),
        1
    );
}

/// Neither a raw nor an explicitly compatible build may publish a converted file.
#[tokio::test]
async fn raw_and_opted_out_downloads_keep_original_jpeg_bytes() {
    let server = site(&[
        ("", "text/html", br#"<img src="/photo.jpg">"#),
        ("photo.jpg", "image/jpeg", PATTERN),
    ])
    .await;
    for flag in ["--no-jpeg-xl", "--no-rewrite"] {
        let output = tempfile::tempdir().unwrap();
        let root = output.path();
        download(&server, root, &[flag]).await;
        assert_eq!(fs::read(root.join("photo.jpg")).unwrap(), PATTERN);
        assert!(!root.join("photo.jpg.jxl").exists());
        assert!(
            !fs::read_to_string(root.join("index.html"))
                .unwrap()
                .contains(".jxl")
        );
    }
}

/// The original cache can produce a compatible build even when the public JPEG was removed.
#[tokio::test]
async fn conversion_leaves_cached_replays_and_unrelated_files_alone() {
    let server = site(&[
        (
            "",
            "text/html",
            br#"<img src="/a.jpg"><img src="/b.jpg"><img src="/c.jpe">"#,
        ),
        ("a.jpg", "image/jpeg", PATTERN),
        ("b.jpg", "image/jpeg", PATTERN),
        ("c.jpe", "image/jpeg", b"\xff\xd8\xfftruncated"),
    ])
    .await;
    let output = tempfile::tempdir().unwrap();
    let root = output.path();
    let cache = tempfile::tempdir().unwrap();
    let directory = cache.path().to_str().unwrap();
    fs::write(root.join("a.jpg.jxl"), b"historical asset").unwrap();
    fs::write(root.join("other.jpg"), PATTERN).unwrap();
    download(
        &server,
        root,
        &["--capture-cache", directory, "--no-validate-links"],
    )
    .await;
    assert_eq!(
        fs::read(root.join("a.jpg.jxl")).unwrap(),
        b"historical asset"
    );
    assert_eq!(fs::read(root.join("a.jpg")).unwrap(), PATTERN);
    assert_eq!(fs::read(root.join("other.jpg")).unwrap(), PATTERN);
    assert_eq!(
        fs::read(root.join("c.jpe")).unwrap(),
        b"\xff\xd8\xfftruncated"
    );
    assert!(root.join("b.jpg.jxl").is_file());
    assert!(!root.join("b.jpg").exists());
    let second = tempfile::tempdir().unwrap();
    download(
        &server,
        second.path(),
        &["--capture-cache", directory, "--no-jpeg-xl"],
    )
    .await;
    assert_eq!(fs::read(second.path().join("b.jpg")).unwrap(), PATTERN);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.url.path().ends_with("/b.jpg"))
            .count(),
        1
    );
}

/// Runtime paths have no single target to rewrite. Keep their extensions and
/// continue converting independent static images with other extensions.
#[tokio::test]
async fn protects_computed_gallery_names_and_handles_mixed_image_types() {
    let html =
        br#"<script>let slide = 'gallery/' + id + '.jpg'; let icon = `icon${n}.jpe`;</script>
    <picture><source type="image/jpeg" srcset="gallery/1.jpg 1x, gallery/full.jpeg 2x">
    <img src="gallery/1.jpg" data-src="gallery/full.jpeg"></picture>"#;
    let server = site(&[
        ("", "text/html", html),
        ("gallery/1.jpg", "image/jpeg", PATTERN),
        ("icon1.jpe", "image/jpeg", PATTERN),
        ("gallery/full.jpeg", "image/jpeg", PATTERN),
    ])
    .await;
    let output = tempfile::tempdir().unwrap();
    let root = output.path();
    download(&server, root, &[]).await;
    assert_eq!(fs::read(root.join("gallery/1.jpg")).unwrap(), PATTERN);
    assert_eq!(fs::read(root.join("icon1.jpe")).unwrap(), PATTERN);
    assert!(!root.join("gallery/1.jpg.jxl").exists());
    let index = fs::read_to_string(root.join("index.html")).unwrap();
    assert!(
        index.contains("gallery/1.jpg 1x, gallery/full.jpeg.jxl 2x"),
        "{index}"
    );
    assert!(
        index.contains("data-src=\"gallery/full.jpeg.jxl\""),
        "{index}"
    );
    assert!(!index.contains("type=\"image/jpeg\""), "{index}");
}

/// The default conversion must respect a JPEG skipped under normal resume rules,
/// even when a previous download left valid capture evidence in the journal.
#[tokio::test]
async fn resume_does_not_remove_an_edited_jpeg() {
    let server = site(&[
        ("", "text/html", br#"<img src="/photo.jpg">"#),
        ("photo.jpg", "image/jpeg", BLACK),
    ])
    .await;
    let output = tempfile::tempdir().unwrap();
    let root = output.path();
    download(&server, root, &["--no-jpeg-xl"]).await;
    fs::write(root.join("photo.jpg"), PATTERN).unwrap();
    download(&server, root, &[]).await;
    assert_eq!(fs::read(root.join("photo.jpg")).unwrap(), PATTERN);
    assert!(!root.join("photo.jpg.jxl").exists());
    assert!(
        fs::read_to_string(root.join("index.html"))
            .unwrap()
            .contains("src=\"photo.jpg\"")
    );
}
