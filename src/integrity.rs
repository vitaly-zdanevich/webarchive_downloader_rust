//! Integrity checks on original replay bodies, before text rewriting or publication.

use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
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

/// Performs strict format-level verification on an image file to distinguish genuine
/// legacy Wayback ARC captures (whose historical CDX SHA-1 may disagree with replay bytes)
/// from truncated, corrupted, or HTML-error payloads.
pub(crate) async fn verify_complete_image(temporary: &Path, mimetype: &str) -> Result<bool> {
    let base_mime = mimetype
        .split_once(';')
        .map_or(mimetype, |(base, _)| base)
        .trim()
        .to_ascii_lowercase();
    let check: fn(File) -> io::Result<bool> = match base_mime.as_str() {
        "image/avif" => verify_avif,
        "image/gif" => verify_gif,
        "image/jpeg" | "image/jpg" => verify_jpeg,
        "image/png" => verify_png,
        "image/bmp" | "image/x-ms-bmp" => verify_bmp,
        "image/webp" => verify_webp,
        _ => return Ok(false),
    };
    let temporary = temporary.to_owned();
    tokio::task::spawn_blocking(move || match check(File::open(&temporary)?) {
        Ok(valid) => Ok(valid),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error.into()),
    })
    .await?
}

fn read_byte<R: Read>(reader: &mut R) -> io::Result<u8> {
    let mut byte = [0u8; 1];
    reader.read_exact(&mut byte)?;
    Ok(byte[0])
}

fn skip_exact<R: Read>(reader: &mut R, mut count: u64) -> io::Result<()> {
    let mut buffer = [0u8; 4096];
    while count > 0 {
        let to_read = (count as usize).min(buffer.len());
        reader.read_exact(&mut buffer[..to_read])?;
        count -= to_read as u64;
    }
    Ok(())
}

fn skip_gif_sub_blocks<R: Read>(reader: &mut R) -> io::Result<()> {
    loop {
        let len = read_byte(reader)?;
        if len == 0 {
            return Ok(());
        }
        skip_exact(reader, u64::from(len))?;
    }
}

/// Walks GIF87a/GIF89a header, color tables, extensions, and image descriptors through the `0x3B` trailer.
fn verify_gif(file: File) -> io::Result<bool> {
    let mut reader = BufReader::new(file);
    let mut header = [0u8; 13];
    reader.read_exact(&mut header)?;
    if !matches!(&header[..6], b"GIF87a" | b"GIF89a") {
        return Ok(false);
    }
    let width = u16::from_le_bytes([header[6], header[7]]);
    let height = u16::from_le_bytes([header[8], header[9]]);
    if width == 0 || height == 0 {
        return Ok(false);
    }
    let packed = header[10];
    if packed & 0x80 != 0 {
        let gct_entries = 1u64 << ((packed & 0x07) + 1);
        skip_exact(&mut reader, gct_entries * 3)?;
    }

    let mut image_count = 0usize;
    loop {
        match read_byte(&mut reader)? {
            0x3B => return Ok(image_count > 0),
            0x21 => {
                let _label = read_byte(&mut reader)?;
                skip_gif_sub_blocks(&mut reader)?;
            }
            0x2C => {
                let mut desc = [0u8; 9];
                reader.read_exact(&mut desc)?;
                let img_w = u16::from_le_bytes([desc[4], desc[5]]);
                let img_h = u16::from_le_bytes([desc[6], desc[7]]);
                if img_w == 0 || img_h == 0 {
                    return Ok(false);
                }
                let local_packed = desc[8];
                if local_packed & 0x80 != 0 {
                    let lct_entries = 1u64 << ((local_packed & 0x07) + 1);
                    skip_exact(&mut reader, lct_entries * 3)?;
                }
                let min_code_size = read_byte(&mut reader)?;
                if !(2..=12).contains(&min_code_size) {
                    return Ok(false);
                }
                skip_gif_sub_blocks(&mut reader)?;
                image_count += 1;
            }
            0x00 if image_count > 0 => continue,
            _ => return Ok(false),
        }
    }
}

/// Walks JPEG SOI, SOF, segments, and entropy-coded SOS scans through the `0xFF 0xD9` EOI marker.
fn verify_jpeg(file: File) -> io::Result<bool> {
    verify_jpeg_stream(BufReader::new(file), None)
}

/// Check dimensions before an optional transcode can allocate coefficient buffers.
/// Oversized originals remain valid for ordinary download and publication.
pub(crate) fn jpeg_fits_conversion(bytes: &[u8], max_pixels: u64) -> bool {
    verify_jpeg_stream(bytes, Some(max_pixels)).unwrap_or(false)
}

/// Inspect each frame header and scan through the end of image marker.
fn verify_jpeg_stream(mut reader: impl Read, max_pixels: Option<u64>) -> io::Result<bool> {
    let mut soi = [0u8; 2];
    reader.read_exact(&mut soi)?;
    if soi != [0xFF, 0xD8] {
        return Ok(false);
    }

    let mut seen_sof = false;
    let mut seen_sos = false;
    let mut pending_marker: Option<u8> = None;

    loop {
        let marker = if let Some(marker) = pending_marker.take() {
            marker
        } else {
            if read_byte(&mut reader)? != 0xFF {
                return Ok(false);
            }
            let mut next = read_byte(&mut reader)?;
            while next == 0xFF {
                next = read_byte(&mut reader)?;
            }
            next
        };

        match marker {
            0x00 | 0xD8 => return Ok(false),
            0xD9 => return Ok(seen_sof && seen_sos),
            0x01 | 0xD0..=0xD7 => continue,
            0xDA => {
                let mut len_bytes = [0u8; 2];
                reader.read_exact(&mut len_bytes)?;
                let seg_len = u16::from_be_bytes(len_bytes);
                if seg_len < 6 {
                    return Ok(false);
                }
                skip_exact(&mut reader, u64::from(seg_len - 2))?;
                seen_sos = true;

                // Scan entropy-coded data until a non-stuffed, non-restart marker appears.
                loop {
                    let byte = read_byte(&mut reader)?;
                    if byte != 0xFF {
                        continue;
                    }
                    let mut next = read_byte(&mut reader)?;
                    while next == 0xFF {
                        next = read_byte(&mut reader)?;
                    }
                    if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                        continue;
                    }
                    pending_marker = Some(next);
                    break;
                }
            }
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => {
                let mut len_bytes = [0u8; 2];
                reader.read_exact(&mut len_bytes)?;
                let seg_len = u16::from_be_bytes(len_bytes);
                if seg_len < 8 {
                    return Ok(false);
                }
                let mut sof = [0u8; 5];
                reader.read_exact(&mut sof)?;
                let precision = sof[0];
                let height = u16::from_be_bytes([sof[1], sof[2]]);
                let width = u16::from_be_bytes([sof[3], sof[4]]);
                if precision == 0 || width == 0 || max_pixels.is_some_and(|limit| {
                    height == 0 || u64::from(width) * u64::from(height) > limit
                }) {
                    return Ok(false);
                }
                skip_exact(&mut reader, u64::from(seg_len - 7))?;
                seen_sof = true;
            }
            _ => {
                let mut len_bytes = [0u8; 2];
                reader.read_exact(&mut len_bytes)?;
                let seg_len = u16::from_be_bytes(len_bytes);
                if seg_len < 2 {
                    return Ok(false);
                }
                skip_exact(&mut reader, u64::from(seg_len - 2))?;
            }
        }
    }
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    crc
}

/// Validates PNG signature, IHDR/IDAT/IEND chunk framing, and every chunk's IEEE CRC-32.
fn verify_png(file: File) -> io::Result<bool> {
    let mut reader = BufReader::new(file);
    let mut sig = [0u8; 8];
    reader.read_exact(&mut sig)?;
    if sig != *b"\x89PNG\r\n\x1a\n" {
        return Ok(false);
    }

    let mut seen_ihdr = false;
    let mut seen_idat = false;
    let mut buf = [0u8; 4096];

    loop {
        let mut header = [0u8; 8];
        reader.read_exact(&mut header)?;
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let chunk_type = [header[4], header[5], header[6], header[7]];
        if !seen_ihdr {
            if chunk_type != *b"IHDR" || len != 13 {
                return Ok(false);
            }
            let mut ihdr = [0u8; 13];
            reader.read_exact(&mut ihdr)?;
            let width = u32::from_be_bytes([ihdr[0], ihdr[1], ihdr[2], ihdr[3]]);
            let height = u32::from_be_bytes([ihdr[4], ihdr[5], ihdr[6], ihdr[7]]);
            if width == 0 || height == 0 {
                return Ok(false);
            }
            let mut crc = crc32_update(0xFFFF_FFFF, &chunk_type);
            crc = !crc32_update(crc, &ihdr);
            let mut expected_crc = [0u8; 4];
            reader.read_exact(&mut expected_crc)?;
            if crc != u32::from_be_bytes(expected_crc) {
                return Ok(false);
            }
            seen_ihdr = true;
            continue;
        }

        let mut crc = crc32_update(0xFFFF_FFFF, &chunk_type);
        let mut remaining = u64::from(len);
        while remaining > 0 {
            let to_read = (remaining as usize).min(buf.len());
            reader.read_exact(&mut buf[..to_read])?;
            crc = crc32_update(crc, &buf[..to_read]);
            remaining -= to_read as u64;
        }
        crc = !crc;
        let mut expected_crc = [0u8; 4];
        reader.read_exact(&mut expected_crc)?;
        if crc != u32::from_be_bytes(expected_crc) {
            return Ok(false);
        }

        if chunk_type == *b"IDAT" {
            seen_idat = true;
        } else if chunk_type == *b"IEND" {
            return Ok(len == 0 && seen_idat);
        }
    }
}

fn verify_bmp(mut file: File) -> io::Result<bool> {
    let actual_len = file.metadata()?.len();
    if actual_len < 26 {
        return Ok(false);
    }
    let mut header = [0u8; 14];
    file.read_exact(&mut header)?;
    if &header[..2] != b"BM" {
        return Ok(false);
    }
    let declared_size = u64::from(u32::from_le_bytes([
        header[2], header[3], header[4], header[5],
    ]));
    let pixel_offset = u64::from(u32::from_le_bytes([
        header[10], header[11], header[12], header[13],
    ]));
    Ok(declared_size >= 26 && declared_size <= actual_len && pixel_offset >= 26 && pixel_offset < actual_len)
}

fn verify_webp(mut file: File) -> io::Result<bool> {
    let actual_len = file.metadata()?.len();
    if actual_len < 12 {
        return Ok(false);
    }
    let mut header = [0u8; 12];
    file.read_exact(&mut header)?;
    if &header[..4] != b"RIFF" || &header[8..12] != b"WEBP" {
        return Ok(false);
    }
    let riff_size = u64::from(u32::from_le_bytes([
        header[4], header[5], header[6], header[7],
    ]));
    Ok(riff_size >= 4 && riff_size + 8 <= actual_len)
}

/// Validates ISO BMFF box framing for AVIF: an initial `ftyp` box declaring an `avif` or `avis`
/// brand followed by complete top-level boxes through exact EOF, including `meta` and `mdat`.
fn verify_avif(file: File) -> io::Result<bool> {
    let actual_len = file.metadata()?.len();
    if actual_len < 16 {
        return Ok(false);
    }
    let mut reader = BufReader::new(file);
    let mut pos = 0u64;
    let mut seen_ftyp = false;
    let mut seen_meta = false;
    let mut seen_mdat = false;

    while pos < actual_len {
        if actual_len - pos < 8 {
            return Ok(false);
        }
        let mut header = [0u8; 8];
        reader.read_exact(&mut header)?;
        let raw_size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let box_type = [header[4], header[5], header[6], header[7]];
        let (box_size, header_len) = match raw_size {
            0 => (actual_len - pos, 8u64),
            1 => {
                if actual_len - pos < 16 {
                    return Ok(false);
                }
                let mut ext = [0u8; 8];
                reader.read_exact(&mut ext)?;
                (u64::from_be_bytes(ext), 16u64)
            }
            size => (u64::from(size), 8u64),
        };
        if box_size < header_len || box_size > actual_len - pos {
            return Ok(false);
        }
        let payload_len = box_size - header_len;
        if !seen_ftyp {
            if box_type != *b"ftyp" || payload_len < 8 || !payload_len.is_multiple_of(4) || payload_len > 4096 {
                return Ok(false);
            }
            let mut ftyp = vec![0u8; payload_len as usize];
            reader.read_exact(&mut ftyp)?;
            let major = &ftyp[0..4];
            let has_avif_brand = matches!(major, b"avif" | b"avis")
                || ftyp[8..]
                    .chunks_exact(4)
                    .any(|brand| matches!(brand, b"avif" | b"avis"));
            if !has_avif_brand {
                return Ok(false);
            }
            seen_ftyp = true;
        } else {
            if box_type == *b"meta" {
                seen_meta = true;
            } else if box_type == *b"mdat" {
                seen_mdat = true;
            }
            skip_exact(&mut reader, payload_len)?;
        }
        pos += box_size;
    }

    Ok(seen_ftyp && seen_meta && seen_mdat && pos == actual_len)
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

    #[test]
    fn verifies_complete_gif_jpeg_png_bmp_and_webp_and_rejects_truncated_or_html() {
        let gif =
            b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;";
        assert!(verify_gif(input_file(gif)).unwrap());
        assert!(!verify_gif(input_file(&gif[..gif.len() - 1])).unwrap_or(false));
        assert!(!verify_gif(input_file(b"<html>not a gif</html>")).unwrap());

        // Minimal valid baseline JPEG: SOI + SOF0 (1x1) + SOS (with stuffed 0xFF 0x00) + EOI
        let jpeg: &[u8] = &[
            0xFF, 0xD8, // SOI
            0xFF, 0xE0, 0x00, 0x06, b'J', b'F', b'I', b'F', // APP0
            0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00, // SOF0
            0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, // SOS
            0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56, // entropy with byte-stuff + RST0
            0xFF, 0xD9, // EOI
        ];
        assert!(verify_jpeg(input_file(jpeg)).unwrap());
        assert!(!verify_jpeg(input_file(&jpeg[..jpeg.len() - 2])).unwrap_or(false));
        assert!(!verify_jpeg(input_file(b"<html>not a jpeg</html>")).unwrap());

        // Minimal valid 1x1 PNG with exact chunk CRCs
        let mut png = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
        let append_chunk = |out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            let crc = !crc32_update(crc32_update(0xFFFF_FFFF, kind), data);
            out.extend_from_slice(&crc.to_be_bytes());
        };
        append_chunk(&mut png, b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
        append_chunk(&mut png, b"IDAT", &[0x78, 0x9C, 0x63, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01]);
        append_chunk(&mut png, b"IEND", &[]);
        assert!(verify_png(input_file(&png)).unwrap());
        let mut bad_crc = png.clone();
        let last = bad_crc.len() - 1;
        bad_crc[last] ^= 0xFF;
        assert!(!verify_png(input_file(&bad_crc)).unwrap());
        assert!(!verify_png(input_file(&png[..png.len() - 4])).unwrap_or(false));

        let mut bmp = vec![0u8; 30];
        bmp[..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&30u32.to_le_bytes());
        bmp[10..14].copy_from_slice(&26u32.to_le_bytes());
        assert!(verify_bmp(input_file(&bmp)).unwrap());
        assert!(!verify_bmp(input_file(&bmp[..20])).unwrap());

        let mut webp = vec![0u8; 20];
        webp[..4].copy_from_slice(b"RIFF");
        webp[4..8].copy_from_slice(&12u32.to_le_bytes());
        webp[8..12].copy_from_slice(b"WEBP");
        assert!(verify_webp(input_file(&webp)).unwrap());
        assert!(!verify_webp(input_file(&webp[..16])).unwrap());

        let append_box = |out: &mut Vec<u8>, kind: &[u8; 4], payload: &[u8]| {
            out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
        };
        let mut avif = Vec::new();
        append_box(&mut avif, b"ftyp", b"avif\0\0\0\0mif1avif");
        append_box(&mut avif, b"meta", &[0, 0, 0, 0]);
        append_box(&mut avif, b"mdat", &[1, 2, 3, 4]);
        assert!(verify_avif(input_file(&avif)).unwrap());
        assert!(!verify_avif(input_file(&avif[..avif.len() - 1])).unwrap());
        let mut mp4 = Vec::new();
        append_box(&mut mp4, b"ftyp", b"isom\0\0\0\0isommp41");
        append_box(&mut mp4, b"meta", &[0, 0, 0, 0]);
        append_box(&mut mp4, b"mdat", &[1, 2, 3, 4]);
        assert!(!verify_avif(input_file(&mp4)).unwrap());
    }
}
