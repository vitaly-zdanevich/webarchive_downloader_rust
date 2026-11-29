//! Integrity checks on original replay bodies, before text rewriting or publication.

use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result};
use data_encoding::{BASE32_NOPAD, HEXUPPER};
use object::read::{ReadCache, pe};
use ring::digest::{self, SHA1_FOR_LEGACY_USE_ONLY};
use zip::result::ZipError;

/// A contradiction in the capture itself. Filesystem failures must not trigger a different snapshot.
#[derive(Clone, Debug)]
pub(crate) enum InvalidPayload {
    Content(String),
    DigestMismatch { expected: String, received: String },
}

impl fmt::Display for InvalidPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "capture integrity check failed: ")?;
        match self {
            Self::Content(message) => f.write_str(message),
            Self::DigestMismatch { expected, received } => {
                write!(f, "CDX SHA-1 {expected}, received {received}")
            }
        }
    }
}

impl std::error::Error for InvalidPayload {}

impl InvalidPayload {
    /// Recognizes an HTML document served for an indexed image, recording, or other binary resource.
    pub(crate) fn unexpected_html() -> Self {
        Self::Content("received an HTML document in place of the indexed binary resource".into())
    }
}

/// A full-file GET may use HTTP 206 only if the response covers the entire original object.
fn complete_range_length(range: Option<&str>) -> Result<u64, InvalidPayload> {
    range
        .and_then(|range| range.split_once(' '))
        .filter(|(unit, _)| unit.eq_ignore_ascii_case("bytes"))
        .and_then(|(_, range)| range.strip_prefix("0-"))
        .and_then(|range| range.split_once('/'))
        .and_then(|(end, total)| Some((end.parse::<u64>().ok()?, total.parse::<u64>().ok()?)))
        .filter(|(end, total)| end.checked_add(1) == Some(*total))
        .map(|(_, total)| total)
        .ok_or_else(|| {
            InvalidPayload::Content(format!(
                "incomplete HTTP 206 replay ({})",
                range.unwrap_or("missing Content-Range")
            ))
        })
}

/// Selects a length for the delivered representation. Origin lengths for compressed or
/// transfer-coded bodies may describe different bytes from those Wayback replays.
pub(crate) fn replay_length(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> Result<Option<u64>, InvalidPayload> {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    if status == reqwest::StatusCode::PARTIAL_CONTENT {
        return complete_range_length(header("content-range")).map(Some);
    }
    for name in [
        "x-archive-orig-content-encoding",
        "x-archive-orig-transfer-encoding",
    ] {
        if header(name).is_some_and(|value| !value.eq_ignore_ascii_case("identity")) {
            return Ok(None);
        }
    }
    Ok(header("x-archive-orig-content-length").and_then(|value| value.parse().ok()))
}

/// Detects an incomplete archived response even when the replay server served its shorter body successfully.
pub(crate) fn verify_length(expected: Option<u64>, received: u64) -> Result<(), InvalidPayload> {
    if let Some(expected) = expected
        && expected != received
    {
        return Err(InvalidPayload::Content(format!(
            "expected {expected} replay bytes, received {received}"
        )));
    }
    Ok(())
}

/// A date with no indexed digest cannot establish a replacement for bytes that failed an indexed check.
pub(crate) fn require_comparable_digest(
    previous: Option<&anyhow::Error>,
    candidate: &str,
) -> Result<(), InvalidPayload> {
    if matches!(
        previous.and_then(|error| error.downcast_ref::<InvalidPayload>()),
        Some(InvalidPayload::DigestMismatch { .. })
    ) && PayloadDigest::from_cdx(candidate).is_none()
    {
        return Err(InvalidPayload::Content(
            "alternate capture has no comparable CDX SHA-1".into(),
        ));
    }
    Ok(())
}

/// Accumulates the SHA-1 in a recognizable Wayback CDX digest field, when available.
pub(crate) struct PayloadDigest {
    expected: Vec<u8>,
    hash: digest::Context,
}

impl PayloadDigest {
    /// Wayback normally returns unpadded Base32. Some indexes include an algorithm prefix or hex digest.
    pub(crate) fn from_cdx(value: &str) -> Option<Self> {
        let value = value.trim().to_ascii_uppercase();
        let value = value.strip_prefix("SHA1:").unwrap_or(&value);
        let expected = match value.len() {
            32 => BASE32_NOPAD.decode(value.as_bytes()).ok()?,
            40 => HEXUPPER.decode(value.as_bytes()).ok()?,
            _ => return None,
        };
        Some(Self {
            expected,
            hash: digest::Context::new(&SHA1_FOR_LEGACY_USE_ONLY),
        })
    }

    /// Hashes the bytes delivered by the identity replay before any local transformations.
    pub(crate) fn update(&mut self, bytes: &[u8]) {
        self.hash.update(bytes);
    }

    /// Compares with the digest of this particular capture, including a fallback capture.
    pub(crate) fn verify(self) -> Result<(), InvalidPayload> {
        let actual = self.hash.finish();
        if actual.as_ref() != self.expected {
            return Err(InvalidPayload::DigestMismatch {
                expected: BASE32_NOPAD.encode(&self.expected),
                received: BASE32_NOPAD.encode(actual.as_ref()),
            });
        }
        Ok(())
    }
}

/// Checks known file structures using the temporary file, so large installers stay on disk.
pub(crate) async fn verify_file_structure(temporary: &Path, destination: &Path) -> Result<()> {
    let extension = destination
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    let check: fn(File) -> Result<()> = if extension.eq_ignore_ascii_case("exe") {
        verify_executable
    } else if extension.eq_ignore_ascii_case("zip") {
        verify_zip
    } else {
        return Ok(());
    };
    let temporary = temporary.to_owned();
    tokio::task::spawn_blocking(move || check(File::open(&temporary)?)).await?
}

/// Checks the DOS image size and, for PE32/PE32+, the headers and on-disk section ranges.
/// Historical DOS and OS/2 or 16-bit Windows programs can also legitimately have an EXE suffix.
fn verify_executable(mut file: File) -> Result<()> {
    let length = file.metadata()?.len();
    let mut header = [0; 64];
    let read = length.min(header.len() as u64) as usize;
    file.read_exact(&mut header[..read])?;
    if read < 28 || !matches!(&header[..2], b"MZ" | b"ZM") {
        return Err(
            InvalidPayload::Content("missing or incomplete DOS executable header".into()).into(),
        );
    }
    let word = |offset| u16::from_le_bytes([header[offset], header[offset + 1]]) as u64;
    let header_size = word(8) * 16;
    let pages = word(4);
    let last_page = word(2);
    if !(28..=length).contains(&header_size) {
        return Err(InvalidPayload::Content("DOS header extends outside the file".into()).into());
    }
    if read == 64 && header_size >= 64 {
        let offset = u32::from_le_bytes(header[60..64].try_into().unwrap()) as u64;
        if offset >= 64 && offset + 4 <= length {
            let mut magic = [0; 4];
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut magic)?;
            if magic == *b"PE\0\0" {
                let data = ReadCache::new(file);
                let sections = match pe::optional_header_magic(&data) {
                    Ok(object::pe::IMAGE_NT_OPTIONAL_HDR32_MAGIC) => {
                        pe::PeFile32::parse(&data).map(|pe| pe.section_table())
                    }
                    Ok(object::pe::IMAGE_NT_OPTIONAL_HDR64_MAGIC) => {
                        pe::PeFile64::parse(&data).map(|pe| pe.section_table())
                    }
                    _ => {
                        return Err(
                            InvalidPayload::Content("invalid PE optional header".into()).into()
                        );
                    }
                }
                .map_err(|error| InvalidPayload::Content(format!("invalid PE headers: {error}")))?;
                for section in sections.iter() {
                    let size = u64::from(section.size_of_raw_data.get(object::LittleEndian));
                    let offset = u64::from(section.pointer_to_raw_data.get(object::LittleEndian));
                    if size != 0 && offset + size > length {
                        return Err(InvalidPayload::Content(
                            "PE section extends past the end of the file".into(),
                        )
                        .into());
                    }
                }
                return Ok(());
            }
        } else if offset >= 64 && word(24) == 64 {
            return Err(
                InvalidPayload::Content("extended executable header is truncated".into()).into(),
            );
        }
    }
    if pages > 0
        && (last_page > 511
            || (pages - 1) * 512 + if last_page == 0 { 512 } else { last_page } > length)
    {
        return Err(
            InvalidPayload::Content("DOS image is shorter than its declared size".into()).into(),
        );
    }
    Ok(())
}

/// Validates ZIP directory and member bounds. Reading supported unencrypted members checks their CRCs.
fn verify_zip(file: File) -> Result<()> {
    let mut archive = match zip::ZipArchive::new(file) {
        Ok(archive) => archive,
        Err(ZipError::UnsupportedArchive(_)) => return Ok(()),
        Err(error) => return Err(zip_error(error)),
    };
    let directory = archive.central_directory_start();
    for index in 0..archive.len() {
        let member = archive.by_index_raw(index).map_err(zip_error)?;
        let start = member
            .data_start()
            .context("ZIP reader did not locate member data")?;
        if start > directory || member.compressed_size() > directory - start {
            return Err(InvalidPayload::Content(format!(
                "ZIP member {index} extends into the central directory"
            ))
            .into());
        }
        if member.encrypted()
            || !matches!(
                member.compression(),
                zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated
            )
        {
            continue;
        }
        let expected = member.size();
        drop(member);
        let member = archive.by_index(index).map_err(zip_error)?;
        let size = io::copy(
            &mut member.take(expected.saturating_add(1)),
            &mut io::sink(),
        )
        .map_err(|error| zip_error(ZipError::Io(error)))?;
        if size != expected {
            return Err(InvalidPayload::Content(format!(
                "ZIP member {index} has {size} bytes, expected {expected}"
            ))
            .into());
        }
    }
    Ok(())
}

/// Preserves local I/O errors while exposing malformed archives to capture fallback.
fn zip_error(error: ZipError) -> anyhow::Error {
    if let ZipError::Io(inner) = &error
        && !matches!(
            inner.kind(),
            io::ErrorKind::InvalidData
                | io::ErrorKind::InvalidInput
                | io::ErrorKind::UnexpectedEof
                | io::ErrorKind::Other
        )
    {
        return error.into();
    }
    InvalidPayload::Content(format!("invalid ZIP: {error}")).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A 206 covering the whole file is usable. Ranges with unknown or missing bytes need another date.
    #[test]
    fn checks_partial_http_ranges_before_accepting_a_replay() {
        assert_eq!(complete_range_length(Some("bytes 0-9/10")).unwrap(), 10);
        for range in [
            None,
            Some("bytes 0-8/10"),
            Some("bytes 1-9/10"),
            Some("bytes 0-9/*"),
            Some("bytes */10"),
        ] {
            assert!(complete_range_length(range).is_err());
        }
    }

    /// HTTP origin length only checks decoded replay bytes when the original representation is comparable.
    #[test]
    fn compares_origin_length_for_identity_responses() {
        use reqwest::{StatusCode, header::HeaderMap};
        let mut headers = HeaderMap::new();
        headers.insert("x-archive-orig-content-length", "17".parse().unwrap());
        let length = replay_length(StatusCode::OK, &headers).unwrap();
        verify_length(length, 17).unwrap();
        assert!(verify_length(length, 16).is_err());
        headers.insert("x-archive-orig-content-encoding", "gzip".parse().unwrap());
        assert_eq!(replay_length(StatusCode::OK, &headers).unwrap(), None);
        headers.insert("content-range", "bytes 0-19/20".parse().unwrap());
        let length = replay_length(StatusCode::PARTIAL_CONTENT, &headers).unwrap();
        assert!(verify_length(length, 15).is_err());
    }

    /// Uses a fixed external SHA-1 vector, including a split update.
    #[test]
    fn checks_wayback_base32_and_hex_digests() {
        for index in [
            "VGMT4NSHA2AWVOR6EVYXQUGCNSONBWE5",
            "sha1:a9993e364706816aba3e25717850c26c9cd0d89d",
        ] {
            let mut check = PayloadDigest::from_cdx(index).unwrap();
            check.update(b"a");
            check.update(b"bc");
            check.verify().unwrap();
            assert!(PayloadDigest::from_cdx(index).unwrap().verify().is_err());
        }
        for missing in [
            "",
            "-",
            "unknown",
            "sha256:VGMT4NSHA2AWVOR6EVYXQUGCNSONBWE5",
        ] {
            assert!(PayloadDigest::from_cdx(missing).is_none());
        }
    }

    /// Produces just enough PE headers and section data for a structural fixture.
    fn pe_image(is_64: bool) -> Vec<u8> {
        let mut bytes = vec![0; 1024];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[8] = 4;
        bytes[60] = 64;
        bytes[64..68].copy_from_slice(b"PE\0\0");
        let machine: u16 = if is_64 { 0x8664 } else { 0x14c };
        bytes[68..70].copy_from_slice(&machine.to_le_bytes());
        bytes[70] = 1;
        let optional: u16 = if is_64 { 240 } else { 224 };
        bytes[84..86].copy_from_slice(&optional.to_le_bytes());
        let magic: u16 = if is_64 { 0x20b } else { 0x10b };
        bytes[88..90].copy_from_slice(&magic.to_le_bytes());
        let section = 88 + usize::from(optional);
        bytes[section + 16..section + 20].copy_from_slice(&512u32.to_le_bytes());
        bytes[section + 20..section + 24].copy_from_slice(&512u32.to_le_bytes());
        bytes
    }

    /// Provides a seekable payload without invoking its contents.
    fn input_file(bytes: &[u8]) -> File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        file.rewind().unwrap();
        file
    }

    /// Covers truncated section data after valid PE headers as well as truncated optional headers.
    #[test]
    fn checks_pe32_and_pe64_section_bounds() {
        for is_64 in [false, true] {
            let bytes = pe_image(is_64);
            verify_executable(input_file(&bytes)).unwrap();
            for end in [0, 20, 92, 512, 1023] {
                assert!(
                    verify_executable(input_file(&bytes[..end]))
                        .unwrap_err()
                        .is::<InvalidPayload>()
                );
            }
        }
    }

    /// Legacy DOS image length is a lower bound because historical installers may append an overlay.
    #[test]
    fn keeps_dos_overlays_and_rejects_truncated_dos_images() {
        let mut bytes = vec![0; 70];
        bytes[..10].copy_from_slice(&[b'M', b'Z', 48, 0, 1, 0, 0, 0, 2, 0]);
        verify_executable(input_file(&bytes)).unwrap();
        assert!(
            verify_executable(input_file(&bytes[..40]))
                .unwrap_err()
                .is::<InvalidPayload>()
        );
    }
}
