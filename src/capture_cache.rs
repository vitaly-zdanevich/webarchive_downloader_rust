//! Optional, private storage for original Wayback HTTP entities, before decoding or rewriting.
//! A hit still passes through the normal size, CDX, representation and file-type checks.
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use data_encoding::HEXLOWER;
use reqwest::{Body, Response};
use ring::digest::{Context as Hash, SHA256};
use tempfile::NamedTempFile;
use tokio_util::io::ReaderStream;
use url::Url;

use crate::cdx::CdxRecord;
use crate::integrity::PayloadDigest;

/// Keep only replay metadata needed for integrity checks, decoding and HTML rejection.
const HEADERS: &[&str] = &[
    "content-type",
    "content-encoding",
    "x-archive-orig-content-type",
    "x-archive-orig-content-encoding",
    "x-archive-orig-transfer-encoding",
    "x-archive-orig-content-length",
];

/// A single atomic entry contains the SHA-256 of the remaining bytes, length-prefixed
/// metadata, and the original wire body. The name also binds the entry to the CDX row.
#[derive(Clone)]
pub(crate) struct CaptureCache(PathBuf);

impl CaptureCache {
    /// Reject overlap in either direction, including symlinks to the publication tree.
    pub fn open(directory: &Path, output: &Path) -> Result<Self> {
        fs::create_dir_all(directory)?;
        let directory = directory.canonicalize()?;
        let output = output.canonicalize()?;
        ensure!(
            !directory.starts_with(&output) && !output.starts_with(&directory),
            "capture cache and published output must be separate directories"
        );
        Ok(Self(directory))
    }

    /// Only indexed payloads with a comparable digest may be reused across downloads.
    pub fn entry(&self, url: &Url, record: &CdxRecord) -> Option<Entry> {
        PayloadDigest::from_cdx(&record.digest)?;
        let key = serde_json::to_vec(&(
            "v1",
            url.as_str(),
            &record.original,
            &record.timestamp,
            &record.digest,
        ))
        .ok()?;
        let id = HEXLOWER.encode(ring::digest::digest(&SHA256, &key).as_ref());
        Some(Entry(self.0.join(&id[..2]).join(id)))
    }
}

/// The name is derived exclusively from a digest, never a user-controlled URL path.
pub(crate) struct Entry(PathBuf);

impl Entry {
    /// Verify the private copy before using it. Corruption is a miss so the network
    /// can supply and atomically replace the damaged file.
    pub async fn load(&self) -> Option<Response> {
        let path = self.0.clone();
        let result = tokio::task::spawn_blocking(move || read_entry(&path))
            .await
            .ok()?;
        match result {
            Ok(response) => Some(response),
            Err(error) => {
                if !error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    eprintln!(
                        "ignoring damaged or unreadable cache entry {}: {error:#}",
                        self.0.display()
                    );
                }
                None
            }
        }
    }

    /// Stage a complete identity replay. Ranges are checked by the downloader but never cached.
    pub fn begin(self, response: &Response) -> Result<Option<Pending>> {
        if response.status() != reqwest::StatusCode::OK {
            return Ok(None);
        }
        let parent = self.0.parent().context("missing cache directory")?;
        fs::create_dir_all(parent)?;
        let mut file = NamedTempFile::new_in(parent)?;
        file.write_all(&[0; 32])?;
        let headers: Vec<_> = HEADERS
            .iter()
            .flat_map(|&name| {
                response
                    .headers()
                    .get_all(name)
                    .iter()
                    .map(move |v| (name, v.as_bytes()))
            })
            .collect();
        let meta = serde_json::to_vec(&headers)?;
        let mut pending = Pending {
            file,
            destination: self.0,
            hash: Hash::new(&SHA256),
        };
        pending.append(&u32::try_from(meta.len())?.to_be_bytes())?;
        pending.append(&meta)?;
        Ok(Some(pending))
    }
}

/// No URLs, cookies or redirects are read from the cache as network instructions.
fn read_entry(path: &Path) -> Result<Response> {
    let mut file = File::open(path)?;
    let mut expected = [0; 32];
    file.read_exact(&mut expected)?;
    let mut hash = Hash::new(&SHA256);
    let mut buffer = [0; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    ensure!(
        hash.finish().as_ref() == expected,
        "cache checksum mismatch"
    );
    file.seek(SeekFrom::Start(32))?;
    let mut size = [0; 4];
    file.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size) as usize;
    ensure!(size <= 1024 * 1024, "oversized cache metadata");
    let mut meta = vec![0; size];
    file.read_exact(&mut meta)?;
    let mut response = http::Response::builder();
    for (name, value) in serde_json::from_slice::<Vec<(String, Vec<u8>)>>(&meta)? {
        ensure!(HEADERS.contains(&name.as_str()), "unexpected cached header");
        response = response.header(name, value);
    }
    let stream = ReaderStream::new(tokio::fs::File::from_std(file));
    Ok(response.body(Body::wrap_stream(stream))?.into())
}

/// Dropping an unverified or interrupted replay deletes its temporary entry.
pub(crate) struct Pending {
    file: NamedTempFile,
    destination: PathBuf,
    hash: Hash,
}

impl Pending {
    /// Store wire bytes incrementally, even for large streamed downloads.
    pub fn append(&mut self, chunk: &[u8]) -> std::io::Result<()> {
        self.hash.update(chunk);
        self.file.write_all(chunk)
    }

    /// Publish only after the caller has checked the full response.
    pub fn commit(mut self) -> Result<()> {
        self.file.rewind()?;
        self.file.write_all(self.hash.finish().as_ref())?;
        self.file.persist(self.destination)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloader::snapshot_url;

    /// A cache cannot share a directory tree with the publication or silently accept bad bytes.
    #[tokio::test]
    async fn verifies_cache_and_scopes_it_to_original_replay_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("site");
        fs::create_dir(&output).unwrap();
        assert!(CaptureCache::open(tmp.path(), &output).is_err());
        assert!(CaptureCache::open(&output.join("cache"), &output).is_err());
        let cache = CaptureCache::open(&tmp.path().join("cache"), &output).unwrap();
        let record = CdxRecord {
            timestamp: "20000101000000".into(),
            original: "http://example.com/".into(),
            mimetype: "text/html".into(),
            status_code: 200,
            digest: HEXLOWER.encode(
                ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, b"bytes").as_ref(),
            ),
            length: None,
        };
        let archive = Url::parse("https://archive.test/").unwrap();
        let entry = |r: &CdxRecord| cache.entry(&snapshot_url(&archive, r).unwrap(), r).unwrap();
        let response: Response = http::Response::builder()
            .header("content-type", "text/html; charset=windows-1251")
            .header("set-cookie", "unrelated=value")
            .body(Body::from("bytes"))
            .unwrap()
            .into();
        let mut pending = entry(&record).begin(&response).unwrap().unwrap();
        pending.append(b"bytes").unwrap();
        assert!(entry(&record).load().await.is_none());
        pending.commit().unwrap();
        let hit = entry(&record).load().await.unwrap();
        assert_eq!(
            hit.headers()["content-type"],
            "text/html; charset=windows-1251"
        );
        assert!(!hit.headers().contains_key("set-cookie"));
        assert_eq!(hit.bytes().await.unwrap(), "bytes");
        for other in [
            CdxRecord {
                timestamp: "20000102000000".into(),
                ..record.clone()
            },
            CdxRecord {
                original: "http://other.test/".into(),
                ..record.clone()
            },
            CdxRecord {
                digest: "a".repeat(40),
                ..record.clone()
            },
        ] {
            assert!(entry(&other).load().await.is_none());
        }
        fs::write(entry(&record).0, [0; 48]).unwrap();
        assert!(entry(&record).load().await.is_none());
        assert!(
            cache
                .entry(
                    &archive,
                    &CdxRecord {
                        digest: "-".into(),
                        ..record
                    }
                )
                .is_none()
        );
    }
}
