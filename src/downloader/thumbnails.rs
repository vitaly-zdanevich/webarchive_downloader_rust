//! Present surviving gallery images and keep missing pages and originals
//! visible to validation and recovery. Only adapt corroborated album links.

mod navigation;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::Result;
use lol_html::{RewriteStrSettings, element, end_tag, html_content::ContentType, rewrite_str};

use super::{CancellationFlag, jpeg_xl, museum, write_bytes_atomic};
use crate::html_attrs::{decoded_attribute, set_decoded_attribute};
use crate::link_validation::{collect_html_files, resolve_local_reference};
use crate::pathmap::relative_link;
use crate::recovery::RecoveryState;

const MARKER: &str = "data-wayback-thumbnail";
const SIZE: &str = "width:auto;height:auto;max-width:100%";
const LABEL: &str = r#"<small data-wayback-thumbnail-label lang="en" style="display:block">Archived thumbnail. Full-size image unavailable.</small>"#;

/// Path evidence is deliberately narrow. A thumbnail cannot stand in for a
/// different filename, another album or the same path on another host.
fn original_for_thumbnail(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    let name = parent.file_name()?.to_str()?.to_ascii_lowercase();
    if !matches!(
        name.as_str(),
        "thumb" | "thumbs" | "thumbnail" | "thumbnails"
    ) {
        return None;
    }
    Some(parent.parent()?.join(path.file_name()?))
}

/// Match the published path, including reversible JPEG XL conversions, to
/// its original journal name. Never select an alias or leftover as a photo.
#[derive(Default)]
struct Gallery {
    thumbnails: HashMap<PathBuf, PathBuf>,
    originals: HashMap<PathBuf, PathBuf>,
}

impl Gallery {
    /// Collect the journal paths first so no filesystem work holds its lock.
    fn available(
        root: &Path,
        state: &RecoveryState,
        images: Option<&jpeg_xl::Conversion>,
    ) -> Result<Option<Self>> {
        let mut candidates = Vec::new();
        let mut has_thumbnails = false;
        state.visit_saved(|event| {
            // Include referenced thumbnails even when only the full image survived.
            if !has_thumbnails {
                has_thumbnails = event
                    .references
                    .iter()
                    .any(|url| url.to_ascii_lowercase().contains("/thumb"));
            }
            if event.outcome == "downloaded" && event.record.mimetype.starts_with("image/") {
                has_thumbnails |= original_for_thumbnail(&event.local_path).is_some();
                candidates.push(event.local_path.clone());
            }
        });
        if !has_thumbnails {
            return Ok(None);
        }
        let mut gallery = Gallery::default();
        for source in candidates {
            let published = images.map_or(source.as_path(), |xl| xl.published_path(&source));
            if !super::regular_file(root, published)? || root.join(published).metadata()?.len() == 0
            {
                continue;
            }
            if let Some(original) = original_for_thumbnail(&source) {
                gallery
                    .thumbnails
                    .insert(root.join(published), root.join(original));
            } else if super::image_recovery::raster_path(&source) {
                gallery
                    .originals
                    .insert(root.join(&source), root.join(published));
            }
        }
        Ok(Some(gallery))
    }
}

/// Map each linked detail page and expected full image to an unambiguous preview.
type Evidence = HashMap<PathBuf, HashMap<PathBuf, Option<PathBuf>>>;

/// Repeated links must agree on which thumbnail belongs to the full image.
fn record_preview(evidence: &mut Evidence, page: PathBuf, original: &Path, thumb: &Path) {
    evidence
        .entry(page)
        .or_default()
        .entry(original.to_owned())
        .and_modify(|prior| {
            if prior.as_deref() != Some(thumb) {
                *prior = None;
            }
        })
        .or_insert_with(|| Some(thumb.to_owned()));
}

/// A single 1x candidate avoids requesting the missing file while leaving src
/// intact for validation and resume. Rebuild our own annotations on each pass.
fn render(root: &Path, page: &Path, html: &str, evidence: &Evidence) -> Result<(String, usize)> {
    let mut count = 0;
    let excluded = Rc::new(Cell::new(0usize));
    let output = rewrite_str(
        html,
        RewriteStrSettings {
            element_content_handlers: vec![
                element!("picture, template", |el| {
                    if el.can_have_content() {
                        let depth = Rc::clone(&excluded);
                        depth.set(depth.get() + 1);
                        el.on_end_tag(end_tag!(move |_| {
                            depth.set(depth.get() - 1);
                            Ok(())
                        }))?;
                    }
                    Ok(())
                }),
                element!("small[data-wayback-thumbnail-label]", |el| {
                    el.remove();
                    Ok(())
                }),
                element!("img[src]", |el| {
                    if el.has_attribute(MARKER) {
                        el.remove_attribute(MARKER);
                        el.remove_attribute("srcset");
                        if el.get_attribute("style").as_deref() == Some(SIZE) {
                            el.remove_attribute("style");
                        }
                    }
                    if excluded.get() == 0
                        && !el.has_attribute("srcset")
                        && !el.has_attribute("sizes")
                        && let Some(src) = decoded_attribute(el, "src")
                        && let Some(original) = resolve_local_reference(root, page, &src)
                        && let Some(Some(thumb)) =
                            evidence.get(page).and_then(|links| links.get(&original))
                    {
                        let link = relative_link(page, thumb).replace(',', "%2C");
                        set_decoded_attribute(el, "srcset", &format!("{link} 1x"))?;
                        el.set_attribute(MARKER, "")?;
                        if !el.has_attribute("style") {
                            el.set_attribute("style", SIZE)?;
                        }
                        el.after(LABEL, ContentType::Html);
                        count += 1;
                    }
                    Ok(())
                }),
            ],
            ..RewriteStrSettings::default()
        },
    )?;
    Ok((output, count))
}

/// Use the final published URLs and restrict changes to public-view documents.
/// Retire a previous preview if the original has since been recovered.
pub(super) async fn publish(
    root: &Path,
    state: &RecoveryState,
    images: Option<&jpeg_xl::Conversion>,
    cancel: &CancellationFlag,
) -> Result<usize> {
    let root = root.canonicalize()?;
    let Some(gallery) = Gallery::available(&root, state, images)? else {
        return Ok(0);
    };
    let mut navigation = navigation::Navigation::default();
    let mut evidence = Evidence::new();
    let mut pages = HashSet::new();
    let mut files = Vec::new();
    collect_html_files(&root, &mut files)?;
    for file in files {
        if cancel.is_cancelled() {
            return Ok(0);
        }
        let Ok(html) = String::from_utf8(tokio::fs::read(&file).await?) else {
            continue;
        };
        if !html.contains(museum::POLICY) {
            continue;
        }
        if html.to_ascii_lowercase().contains("thumb") {
            navigation.collect(&root, &file, &html, &gallery, &mut evidence)?;
        }
        if html.contains(MARKER) {
            pages.insert(file);
        }
    }
    let changes = navigation.changes(&gallery)?;
    pages.extend(changes.keys().cloned());
    let mut total = 0;
    pages.extend(evidence.keys().cloned());
    for page in &pages {
        if cancel.is_cancelled() {
            break;
        }
        if !super::is_html_path(page) || !super::regular_file(&root, page.strip_prefix(&root)?)? {
            continue;
        }
        let Ok(html) = String::from_utf8(tokio::fs::read(page).await?) else {
            continue;
        };
        if !html.contains(museum::POLICY) {
            continue;
        }
        let (mut output, count) = render(&root, page, &html, &evidence)?;
        if let Some(links) = changes.get(page) {
            output = navigation::render(&output, links)?;
        }
        if html != output {
            write_bytes_atomic(page, output.as_bytes()).await?;
        }
        total += count;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A link to the wrong photo, a matching filename on a different host,
    /// an ambiguous pair and an author-supplied responsive image must all be left alone.
    #[test]
    fn preview_requires_unique_link_and_path_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let album = root.join("index.html");
        let page = root.join("detail/index.html");
        let original = root.join("media/one.jpg");
        let candidates = Gallery {
            thumbnails: HashMap::from([
                (root.join("media/thumbs/one.jpg"), original.clone()),
                (root.join("media/thumbnails/one.jpg"), original.clone()),
            ]),
            ..Gallery::default()
        };
        let mut navigation = navigation::Navigation::default();
        let mut links = Evidence::new();
        let img = r#"<img src="../media/one.jpg" alt="Photo">"#;
        for source in [
            r#"<a href="else.html"><img src="media/thumbs/one.jpg"></a>"#,
            r#"<a href="detail/index.html"></a><img src="media/thumbs/one.jpg">"#,
            r#"<a href="detail/index.html"><img src="other/thumbs/one.jpg"></a>"#,
            r#"<a href="detail/index.html"><img src="https://example.org/media/thumbs/one.jpg"></a>"#,
        ] {
            navigation
                .collect(root, &album, source, &candidates, &mut links)
                .unwrap();
            assert_eq!(
                render(root, &page, img, &links).unwrap(),
                (img.to_owned(), 0)
            );
        }
        let source = r#"<a href="detail/index.html"><img src="media/thumbs/one.jpg"></a>"#;
        navigation
            .collect(root, &album, source, &candidates, &mut links)
            .unwrap();
        let responsive = r#"<img src="../media/one.jpg" srcset="photo.webp 2x">"#;
        assert_eq!(
            render(root, &page, responsive, &links).unwrap().0,
            responsive
        );
        for tag in ["picture", "template"] {
            let html = format!("<{tag}>{img}</{tag}>");
            assert_eq!(render(root, &page, &html, &links).unwrap().0, html);
        }
        let (preview, count) = render(root, &page, img, &links).unwrap();
        assert_eq!(count, 1);
        assert!(preview.contains("../media/thumbs/one.jpg 1x"));
        assert_eq!(render(root, &page, &preview, &links).unwrap().0, preview);
        assert_eq!(
            render(root, &page, &preview, &Evidence::new()).unwrap().0,
            img
        );
        navigation
            .collect(
                root,
                &album,
                &source.replace("thumbs", "thumbnails"),
                &candidates,
                &mut links,
            )
            .unwrap();
        assert_eq!(render(root, &page, img, &links).unwrap().0, img);
    }
}
