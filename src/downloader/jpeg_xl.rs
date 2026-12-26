//! Recompress captured JPEGs with JPXL, then retire originals only after link rewriting.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use ring::digest::{Context as Digest, SHA256};

use super::{CancellationFlag, apply_late_path_remappings, is_html_path, write_bytes_atomic};
use crate::link_validation::collect_candidate_files;
use crate::pathmap::normalize_lookup_url;
use crate::recovery::RecoveryState;
use crate::text_encoding::TextDocumentKind;

const MANIFEST: &str = ".wayback-state/jpeg-xl.json";
// Keep conversion bounded on untrusted captures. The ordinary streaming download
// path can still preserve much larger images as JPEG.
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PIXELS: u64 = 32 * 1024 * 1024;

/// Counts JPEGs processed in this run. Previously published files are excluded.
#[derive(Clone, Debug, Default)]
pub struct JpegXlReport {
    /// Smaller JPEG XL replacements whose source JPEGs have been removed.
    pub replaced: usize,
    /// Original JPEGs retained because conversion or safe removal was impossible.
    pub kept: usize,
    /// Difference between the replaced JPEGs and their verified replacements.
    pub bytes_saved: u64,
}

/// One verified pair. Retain evidence to detect changes between publication and cleanup.
struct Replacement {
    original_hash: String,
    saved: u64,
}

/// The manifest identifies our own output on resume. Never infer ownership from a suffix.
pub(super) struct Conversion {
    root: PathBuf,
    published: BTreeMap<PathBuf, String>,
    links: HashMap<PathBuf, PathBuf>,
    existing: HashSet<PathBuf>,
    attempted: HashSet<PathBuf>,
    pending: HashMap<PathBuf, Replacement>,
    computed_extensions: Option<HashSet<String>>,
}

impl Conversion {
    /// Read the previous build's conversion evidence without touching the archived files.
    pub(super) fn open(root: &Path) -> Result<Self> {
        let published = match fs::read(root.join(MANIFEST)) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("invalid JPEG XL manifest")?,
            Err(e) if e.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            root: root.canonicalize()?,
            published,
            links: HashMap::new(),
            existing: HashSet::new(),
            attempted: HashSet::new(),
            pending: HashMap::new(),
            computed_extensions: None,
        })
    }

    /// Reuse verified output for both primary and linked captures. A native Wayback
    /// capture at the generated URL takes precedence over the derived file.
    pub(super) fn resume(
        &mut self,
        paths: &mut HashMap<String, PathBuf>,
        recovery: &RecoveryState,
        no_clobber: bool,
    ) -> Result<()> {
        if !no_clobber {
            return Ok(());
        }
        // A journal entry can outlive the original download. Respect local edits
        // and the normal no-clobber rule for JPEGs already present on disk.
        recovery.visit_saved(|event| {
            if is_jpeg(&event.local_path) {
                self.existing.insert(event.local_path.clone());
            }
        });
        self.existing
            .retain(|source| regular_file(&self.root, source).unwrap_or(true));
        if self.published.is_empty() {
            return Ok(());
        }
        let reserved: HashSet<_> = paths.values().collect();
        for (source, expected) in &self.published {
            let target = source.with_added_extension("jxl");
            if !reserved.contains(&target)
                && is_jpeg(source)
                && regular_file(&self.root, &target)?
                && !self.root.join(source).try_exists()?
                && fingerprint(&self.root.join(&target))? == *expected
            {
                self.links.insert(source.clone(), target);
            }
        }
        if !self.links.is_empty() {
            recovery.visit_saved(|event| {
                if let Some(target) = self.links.get(&event.local_path) {
                    paths
                        .entry(normalize_lookup_url(&event.record.original))
                        .or_insert_with(|| target.clone());
                }
            });
            self.update_paths(paths);
        }
        Ok(())
    }

    /// Use the normal script renderer so document-relative URLs, variants and SRI stay in sync.
    fn update_paths(&self, paths: &mut HashMap<String, PathBuf>) {
        for path in paths.values_mut() {
            if let Some(target) = self.links.get(path) {
                path.clone_from(target);
            }
        }
    }

    /// Only consider successful archived captures, never arbitrary files in the output tree.
    /// A second pass picks up late recovery without attempting earlier images again.
    pub(super) async fn prepare(
        &mut self,
        paths: &mut HashMap<String, PathBuf>,
        recovery: &RecoveryState,
        cancellation: &CancellationFlag,
    ) -> Result<()> {
        let mut candidates = Vec::new();
        recovery.visit_saved(|event| {
            let path = &event.local_path;
            if event.outcome == "downloaded"
                && is_jpeg(path)
                && !self.existing.contains(path)
                && !self.links.contains_key(path)
                && !self.attempted.contains(path)
            {
                candidates.push(path.clone());
            }
        });
        if candidates.is_empty() {
            return Ok(());
        }
        if self.computed_extensions.is_none() {
            self.computed_extensions = Some(computed_extensions(&self.root)?);
        }
        let before = self.pending.len();
        let reserved: HashSet<_> = paths.values().collect();
        candidates.sort();
        let total = candidates.len();
        for (index, source) in candidates.into_iter().enumerate() {
            if cancellation.is_cancelled() {
                break;
            }
            if total >= 100 && index.is_multiple_of(100) {
                println!("checking JPEG XL savings: {}/{}", index + 1, total);
            }
            if !regular_file(&self.root, &source)? {
                continue;
            }
            self.attempted.insert(source.clone());
            // Keep the full original filename to distinguish e.g. portrait.jpg and portrait.jpeg.
            let target = source.with_added_extension("jxl");
            if reserved.contains(&target)
                || self.computed_extensions.as_ref().is_some_and(|extensions| {
                    source
                        .extension()
                        .is_some_and(|ext| extensions.iter().any(|e| ext.eq_ignore_ascii_case(e)))
                })
            {
                continue;
            }
            let input = self.root.join(&source);
            let output = self.root.join(&target);
            let previous = self.published.get(&source).cloned();
            let result =
                tokio::task::spawn_blocking(move || convert(&input, &output, previous.as_deref()))
                    .await
                    .unwrap_or_else(|error| Err(error.into()));
            match result {
                Ok(Some((replacement, hash))) => {
                    self.published.insert(source.clone(), hash);
                    self.links.insert(source.clone(), target);
                    self.pending.insert(source, replacement);
                }
                Ok(None) => {}
                Err(error) => eprintln!("JPEG XL kept {}: {error:#}", source.display()),
            }
        }
        if self.pending.len() > before {
            write_bytes_atomic(
                &self.root.join(MANIFEST),
                &serde_json::to_vec(&self.published)?,
            )
            .await?;
        }
        self.update_paths(paths);
        Ok(())
    }

    /// Only a newly published replacement needs a final check for references to its source.
    pub(super) fn has_replacements(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Scan aliases as well as downloaded documents. The ordinary remapper also
    /// covers inline CSS, srcset, event handlers and JavaScript embedded in HTML.
    pub(super) async fn rewrite_documents(&self) -> Result<()> {
        if self.links.is_empty() {
            return Ok(());
        }
        let mut files = Vec::new();
        collect_candidate_files(&self.root, &mut files)?;
        let documents = files
            .into_iter()
            .filter_map(|file| {
                let path = file.strip_prefix(&self.root).ok()?;
                let kind = if is_html_path(path) {
                    TextDocumentKind::Html
                } else if path.extension()?.eq_ignore_ascii_case("css") {
                    TextDocumentKind::Css
                } else {
                    return None;
                };
                Some((path.to_owned(), kind))
            })
            .collect::<Vec<_>>();
        apply_late_path_remappings(&self.root, &documents, &self.links, &HashMap::new()).await?;
        Ok(())
    }

    /// A remaining static link, even in a legacy page we cannot edit, vetoes deletion.
    pub(super) fn protect(&mut self, path: &Path) {
        self.pending.remove(path);
    }

    /// Commit removals last. A failed conversion, interrupted rewrite or failed
    /// validation therefore cannot leave a link pointing at a deleted source.
    pub(super) fn finish(self, cancellation: &CancellationFlag) -> Result<JpegXlReport> {
        let mut report = JpegXlReport::default();
        for (source, replacement) in self.pending {
            if cancellation.is_cancelled() {
                break;
            }
            let target = &self.links[&source];
            if regular_file(&self.root, target)?
                && regular_file(&self.root, &source)?
                && fingerprint(&self.root.join(target))? == self.published[&source]
                && fingerprint(&self.root.join(&source))? == replacement.original_hash
            {
                fs::remove_file(self.root.join(&source))?;
                report.replaced += 1;
                report.bytes_saved += replacement.saved;
            }
        }
        report.kept = self.attempted.len() - report.replaced;
        Ok(report)
    }
}

/// A gallery can assemble a URL such as `directory + id + '.jpg'` at runtime.
/// Changing the suffix in code would also affect images that were kept as JPEG.
/// Conservatively preserve that extension across the site when the base is unknown.
fn computed_extensions(root: &Path) -> Result<HashSet<String>> {
    let mut files = Vec::new();
    collect_candidate_files(root, &mut files)?;
    let mut protected = HashSet::new();
    for file in files {
        if file
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("css"))
        {
            continue;
        }
        let mut data = fs::read(file)?;
        data.make_ascii_lowercase();
        let text = String::from_utf8_lossy(&data);
        for (offset, _) in text.match_indices(".jp") {
            let prefix = text[..offset].trim_end();
            if prefix.ends_with('}')
                || prefix
                    .strip_suffix(['\'', '"', '`'])
                    .is_some_and(|left| left.trim_end().ends_with('+'))
            {
                let suffix = text[offset + 1..]
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .next()
                    .unwrap_or("");
                if matches!(suffix, "jpg" | "jpeg" | "jpe") {
                    protected.insert(suffix.to_owned());
                }
            }
        }
    }
    Ok(protected)
}

/// Restrict codecs to conventional JPEG filenames, including query-hashed names.
fn is_jpeg(path: &Path) -> bool {
    path.extension().is_some_and(|ext| {
        ["jpg", "jpeg", "jpe"]
            .iter()
            .any(|name| ext.eq_ignore_ascii_case(name))
    })
}

/// Journal paths must never traverse a symlink, escape the output or name private state.
fn regular_file(root: &Path, relative: &Path) -> Result<bool> {
    if relative.starts_with(".wayback-state")
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Ok(false);
    }
    let path = root.join(relative);
    match fs::symlink_metadata(&path) {
        Ok(meta) => Ok(meta.is_file() && path.canonicalize()? == path),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Stream the digest so the two verification passes use bounded memory.
fn fingerprint(path: &Path) -> Result<String> {
    let mut file = BufReader::new(File::open(path)?);
    let mut digest = Digest::new(&SHA256);
    loop {
        let bytes = file.fill_buf()?;
        if bytes.is_empty() {
            break;
        }
        digest.update(bytes);
        let n = bytes.len();
        file.consume(n);
    }
    Ok(data_encoding::HEXLOWER.encode(digest.finish().as_ref()))
}

/// Require a strict saving, then compare all bytes including metadata and trailing data.
fn use_replacement(original: &[u8], compressed: &[u8]) -> Result<bool> {
    if compressed.len() >= original.len() {
        return Ok(false);
    }
    let restored = jpxl_decode::reconstruct_jpeg(compressed, &Default::default())?;
    ensure!(restored == original, "JPEG reconstruction differs");
    Ok(true)
}

/// Publish a verified smaller file atomically. Never overwrite foreign or edited content.
fn convert(
    input: &Path,
    output: &Path,
    previous: Option<&str>,
) -> Result<Option<(Replacement, String)>> {
    let parent = input.parent().context("missing JPEG directory")?;
    let replacing = match fs::symlink_metadata(output) {
        Ok(meta) => {
            ensure!(
                meta.is_file() && previous.is_some() && previous == Some(&fingerprint(output)?),
                "destination already exists"
            );
            true
        }
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    let meta = fs::metadata(input)?;
    if meta.len() > MAX_BYTES {
        return Ok(None);
    }
    let original = fs::read(input)?;
    if !crate::integrity::jpeg_fits_conversion(&original, MAX_PIXELS) {
        return Ok(None);
    }
    let compressed = jpxl_encode::recompress_jpeg(&original)?;
    if !use_replacement(&original, &compressed)? {
        return Ok(None);
    }
    let hash = |bytes: &[u8]| {
        data_encoding::HEXLOWER.encode(ring::digest::digest(&SHA256, bytes).as_ref())
    };
    let mut encoded = tempfile::NamedTempFile::new_in(parent)?;
    encoded.write_all(&compressed)?;
    encoded.as_file().set_permissions(meta.permissions())?;
    if replacing {
        encoded.persist(output)?;
    } else {
        encoded.persist_noclobber(output)?;
    }
    Ok(Some((
        Replacement {
            original_hash: hash(&original),
            saved: (original.len() - compressed.len()) as u64,
        },
        hash(&compressed),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATTERN: &[u8] = include_bytes!("../../tests/fixtures/pattern.jpg");

    /// A tie cannot justify changing the public image URL or its browser requirements.
    #[test]
    fn keeps_the_original_on_equal_or_greater_size() {
        assert!(!use_replacement(b"abc", b"123").unwrap());
        assert!(!use_replacement(b"abc", b"1234").unwrap());
        let small = include_bytes!("../../tests/fixtures/black.jpg");
        let compressed = jpxl_encode::recompress_jpeg(small).unwrap();
        assert!(compressed.len() > small.len());
        assert!(!use_replacement(small, &compressed).unwrap());
    }

    /// Validity and a smaller size are insufficient if even one archived byte differs.
    #[test]
    fn rejects_a_different_reconstruction_and_a_broken_container() {
        let compressed = jpxl_encode::recompress_jpeg(PATTERN).unwrap();
        assert!(use_replacement(PATTERN, &compressed).unwrap());
        let mut changed = PATTERN.to_vec();
        changed[10] ^= 1;
        assert!(use_replacement(&changed, &compressed).is_err());
        assert!(use_replacement(PATTERN, &compressed[..12]).is_err());
    }

    /// The allocation guard rejects implausible headers before invoking the codec.
    #[test]
    fn bounds_conversion_by_pixel_count_and_input_size() {
        assert!(crate::integrity::jpeg_fits_conversion(PATTERN, 96 * 96));
        assert!(!crate::integrity::jpeg_fits_conversion(
            PATTERN,
            96 * 96 - 1
        ));
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("huge.jpg");
        File::create(&source)
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();
        let target = source.with_added_extension("jxl");
        assert!(convert(&source, &target, None).unwrap().is_none());
        assert!(!target.exists());
    }

    /// Losing a generated image, editing either file or interrupting publication
    /// must never cause the only intact copy to be removed.
    #[test]
    fn cleanup_respects_remaining_links_interruptions_and_edits() {
        for reason in ["link", "cancel", "source", "target", "missing"] {
            let dir = tempfile::tempdir().unwrap();
            let mut conversion = Conversion::open(dir.path()).unwrap();
            let source = PathBuf::from("original.jpg");
            let target = source.with_added_extension("jxl");
            let jpeg = dir.path().join(&source);
            let jxl = dir.path().join(&target);
            fs::write(&jpeg, PATTERN).unwrap();
            let (replacement, hash) = convert(&jpeg, &jxl, None).unwrap().unwrap();
            conversion.links.insert(source.clone(), target);
            conversion.attempted.insert(source.clone());
            conversion.published.insert(source.clone(), hash);
            conversion.pending.insert(source.clone(), replacement);
            let cancellation = CancellationFlag::new();
            match reason {
                "link" => conversion.protect(&source),
                "cancel" => cancellation.cancel(),
                "source" => fs::write(&jpeg, b"edited").unwrap(),
                "target" => fs::write(&jxl, b"damaged").unwrap(),
                _ => fs::remove_file(&jxl).unwrap(),
            }
            let report = conversion.finish(&cancellation).unwrap();
            assert_eq!(
                (report.replaced, report.kept, report.bytes_saved),
                (0, 1, 0)
            );
            assert!(jpeg.is_file());
        }
    }

    /// No evidence in a local journal can authorize conversion outside the site.
    #[cfg(unix)]
    #[test]
    fn rejects_private_paths_and_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("old.jpg"), PATTERN).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("alias")).unwrap();
        for name in [
            "alias/old.jpg",
            "../old.jpg",
            ".wayback-state/old.jpg",
            "/old.jpg",
        ] {
            assert!(!regular_file(root.path(), Path::new(name)).unwrap());
        }
    }
}
