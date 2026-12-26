//! Verifies the HTTP representation indexed by Wayback while streaming decoded files to the mirror.

use std::io;

use anyhow::Result;
use async_compression::tokio::bufread::{BrotliDecoder, GzipDecoder, ZlibDecoder};
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt, stream::BoxStream};
use reqwest::{Response, StatusCode, header::CONTENT_ENCODING};
use tokio::io::{AsyncBufRead, BufReader};
use tokio_util::io::{ReaderStream, StreamReader};

use crate::capture_cache::{Entry, Pending};
use crate::integrity::{InvalidPayload, PayloadDigest, verify_length};

/// HTTP codings supported by the replay client, in the order the origin applied them.
enum ContentCoding {
    Gzip,
    Brotli,
    Deflate,
}

/// A byte count and optional CDX digest for one representation of a capture.
struct Representation {
    length: u64,
    digest: Option<PayloadDigest>,
}

impl Representation {
    /// Starts an independent byte count and hash for this version of the payload.
    fn new(indexed_digest: &str) -> Self {
        Self {
            length: 0,
            digest: PayloadDigest::from_cdx(indexed_digest),
        }
    }

    /// Includes a chunk before it passes to the next stage of the pipeline.
    fn update(&mut self, bytes: &[u8]) {
        self.length += bytes.len() as u64;
        if let Some(digest) = &mut self.digest {
            digest.update(bytes);
        }
    }

    /// Both the origin length and the digest must describe the same bytes.
    fn verify(self, length: Option<u64>) -> Result<(), InvalidPayload> {
        verify_length(length, self.length)?;
        self.digest.map_or(Ok(()), PayloadDigest::verify)
    }
}

/// An origin-compressed capture and a replay compressed only in transit have different CDX digests.
pub(super) struct ReplayBody {
    codings: Vec<ContentCoding>,
    encoded: Option<Representation>,
    decoded: Representation,
    length: Option<u64>,
    partial: bool,
    cache: Option<Pending>,
}

impl ReplayBody {
    /// Reads content codings before the HTTP client can discard them during automatic decompression.
    pub fn new(
        response: &Response,
        length: Option<u64>,
        digest: &str,
        entry: Option<Entry>,
    ) -> Result<Self> {
        let mut codings = Vec::new();
        for header in response.headers().get_all(CONTENT_ENCODING) {
            let value = header
                .to_str()
                .map_err(|_| InvalidPayload::Content("invalid Content-Encoding".into()))?;
            for coding in value.split(',').map(|s| s.trim().to_ascii_lowercase()) {
                match coding.as_str() {
                    "" | "identity" => {}
                    "gzip" | "x-gzip" => codings.push(ContentCoding::Gzip),
                    "br" => codings.push(ContentCoding::Brotli),
                    "deflate" => codings.push(ContentCoding::Deflate),
                    _ => {
                        return Err(InvalidPayload::Content(format!(
                            "unsupported replay Content-Encoding: {coding}"
                        ))
                        .into());
                    }
                }
            }
        }
        Ok(Self {
            encoded: (!codings.is_empty()).then(|| Representation::new(digest)),
            codings,
            decoded: Representation::new(digest),
            length,
            cache: entry
                .map(|entry| entry.begin(response))
                .transpose()?
                .flatten(),
            partial: response.status() == StatusCode::PARTIAL_CONTENT,
        })
    }

    /// The HTTP length predicts the published size only for an unencoded replay.
    pub fn decoded_content_length(&self, response: &Response) -> Option<u64> {
        if self.encoded.is_none() {
            response.content_length()
        } else {
            None
        }
    }

    /// Hashes bytes on both sides of decompression using bounded buffers and a single HTTP request.
    pub fn stream(&mut self, response: Response) -> BoxStream<'_, Result<Bytes>> {
        let cache = &mut self.cache;
        let raw = response.bytes_stream().inspect_ok(move |chunk| {
            if let Some(pending) = cache
                && let Err(err) = pending.append(chunk)
            {
                eprintln!("could not write capture cache entry: {err}");
                *cache = None;
            }
        });
        let stream = if let Some(encoded) = &mut self.encoded {
            let wire = raw
                .inspect_ok(|chunk| encoded.update(chunk))
                .map_err(io::Error::other);
            let mut reader: Box<dyn AsyncBufRead + Unpin + Send> =
                Box::new(StreamReader::new(wire));
            for coding in self.codings.iter().rev() {
                // Consume the entire entity, including concatenated members and their trailers.
                reader = match coding {
                    ContentCoding::Gzip => {
                        let mut decoder = GzipDecoder::new(reader);
                        decoder.multiple_members(true);
                        Box::new(BufReader::new(decoder))
                    }
                    ContentCoding::Brotli => {
                        let mut decoder = BrotliDecoder::new(reader);
                        decoder.multiple_members(true);
                        Box::new(BufReader::new(decoder))
                    }
                    ContentCoding::Deflate => {
                        let mut decoder = ZlibDecoder::new(reader);
                        decoder.multiple_members(true);
                        Box::new(BufReader::new(decoder))
                    }
                };
            }
            ReaderStream::new(reader)
                .map_err(|error| match error.downcast::<reqwest::Error>() {
                    Ok(transport) => transport.into(),
                    Err(error) => {
                        InvalidPayload::Content(format!("invalid compressed replay: {error}"))
                            .into()
                    }
                })
                .boxed()
        } else {
            raw.map_err(anyhow::Error::from).boxed()
        };
        stream
            .inspect_ok(|chunk| self.decoded.update(chunk))
            .boxed()
    }

    /// A complete HTTP range always describes the wire bytes. Origin metadata may match either representation.
    pub fn verify(self) -> Result<Option<Pending>, InvalidPayload> {
        let length = if self.partial {
            let wire = self.encoded.as_ref().unwrap_or(&self.decoded);
            verify_length(self.length, wire.length)?;
            None
        } else {
            self.length
        };
        let decoded = self.decoded.verify(length);
        if decoded.is_ok() {
            return Ok(self.cache);
        }
        if let Some(encoded) = self.encoded {
            match encoded.verify(length) {
                Ok(()) => return Ok(self.cache),
                Err(mismatch @ InvalidPayload::DigestMismatch { .. }) => return Err(mismatch),
                Err(_) => {}
            }
        }
        decoded.map(|_| self.cache)
    }
}
