//! Display a surviving thumbnail only when both the album link and the image
//! path corroborate its identity. Keep the missing original visible to recovery.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::Result;
use lol_html::{
    HtmlRewriter, RewriteStrSettings, Settings, element, end_tag, html_content::ContentType,
    rewrite_str,
};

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

/// Index only archived images. A guessed alias or a leftover file is insufficient.
fn available(
    root: &Path,
    state: &RecoveryState,
    images: Option<&jpeg_xl::Conversion>,
) -> Result<Option<HashMap<PathBuf, PathBuf>>> {
    let mut candidates = HashMap::new();
    state.visit_saved(|event| {
        if event.outcome == "downloaded"
            && event.record.mimetype.starts_with("image/")
            && let Some(original) = original_for_thumbnail(&event.local_path)
        {
            let thumb = images.map_or(event.local_path.as_path(), |xl| {
                xl.published_path(&event.local_path)
            });
            candidates.insert(thumb.to_owned(), original);
        }
    });
    // Most sites have no thumbnails. Avoid rereading the entire site in that case.
    if candidates.is_empty() {
        return Ok(None);
    }
    let mut available = HashMap::new();
    for (thumb, original) in candidates {
        if super::regular_file(root, &thumb)?
            && root.join(&thumb).metadata()?.len() > 0
            && !root.join(&original).try_exists()?
        {
            available.insert(root.join(thumb), root.join(original));
        }
    }
    Ok(Some(available))
}

/// Map each linked detail page and expected full image to an unambiguous preview.
type Evidence = HashMap<PathBuf, HashMap<PathBuf, Option<PathBuf>>>;

/// The link must enclose the thumbnail. A neighbouring photo, caption or script
/// mentioning the same page is insufficient evidence.
fn collect_links(
    root: &Path,
    file: &Path,
    html: &str,
    available: &HashMap<PathBuf, PathBuf>,
    evidence: &mut Evidence,
) -> Result<()> {
    let anchor = RefCell::new(None);
    let mut parser = HtmlRewriter::new(
        Settings {
            element_content_handlers: vec![
                element!("a[href]", |el| {
                    *anchor.borrow_mut() = decoded_attribute(el, "href")
                        .and_then(|href| resolve_local_reference(root, file, &href));
                    Ok(())
                }),
                element!("a[href] > img[src]", |el| {
                    if let Some(page) = anchor.borrow().as_ref()
                        && let Some(src) = decoded_attribute(el, "src")
                        && let Some(thumb) = resolve_local_reference(root, file, &src)
                        && let Some(original) = available.get(&thumb)
                    {
                        evidence
                            .entry(page.clone())
                            .or_default()
                            .entry(original.clone())
                            .and_modify(|prior| {
                                if prior.as_ref() != Some(&thumb) {
                                    *prior = None;
                                }
                            })
                            .or_insert(Some(thumb));
                    }
                    Ok(())
                }),
            ],
            ..Settings::default()
        },
        |_: &[u8]| {},
    );
    parser.write(html.as_bytes())?;
    parser.end()?;
    Ok(())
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
    let Some(available) = available(&root, state, images)? else {
        return Ok(0);
    };
    let mut evidence = Evidence::new();
    let mut pages = HashSet::new();
    let mut files = Vec::new();
    collect_html_files(&root, &mut files)?;
    for file in files {
        if cancel.is_cancelled() {
            return Ok(0);
        }
        let Ok(html) = String::from_utf8(std::fs::read(&file)?) else {
            continue;
        };
        if !html.contains(museum::POLICY) {
            continue;
        }
        if !available.is_empty() && html.to_ascii_lowercase().contains("thumb") {
            collect_links(&root, &file, &html, &available, &mut evidence)?;
        }
        if html.contains(MARKER) {
            pages.insert(file);
        }
    }
    let mut total = 0;
    pages.extend(evidence.keys().cloned());
    for page in &pages {
        if cancel.is_cancelled() {
            break;
        }
        if !super::is_html_path(page) || !super::regular_file(&root, page.strip_prefix(&root)?)? {
            continue;
        }
        let Ok(html) = String::from_utf8(std::fs::read(page)?) else {
            continue;
        };
        if !html.contains(museum::POLICY) {
            continue;
        }
        let (output, count) = render(&root, page, &html, &evidence)?;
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
        let candidates = HashMap::from([
            (root.join("media/thumbs/one.jpg"), original.clone()),
            (root.join("media/thumbnails/one.jpg"), original.clone()),
        ]);
        let mut links = Evidence::new();
        let img = r#"<img src="../media/one.jpg" alt="Photo">"#;
        for source in [
            r#"<a href="else.html"><img src="media/thumbs/one.jpg"></a>"#,
            r#"<a href="detail/index.html"></a><img src="media/thumbs/one.jpg">"#,
            r#"<a href="detail/index.html"><img src="other/thumbs/one.jpg"></a>"#,
            r#"<a href="detail/index.html"><img src="https://example.org/media/thumbs/one.jpg"></a>"#,
        ] {
            collect_links(root, &album, source, &candidates, &mut links).unwrap();
            assert_eq!(
                render(root, &page, img, &links).unwrap(),
                (img.to_owned(), 0)
            );
        }
        let source = r#"<a href="detail/index.html"><img src="media/thumbs/one.jpg"></a>"#;
        collect_links(root, &album, source, &candidates, &mut links).unwrap();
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
        collect_links(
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
