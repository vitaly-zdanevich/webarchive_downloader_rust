//! Adapt simple gallery links only after the downloader has finished looking
//! for their detail pages. Keep the original local URL for validation and resume.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use lol_html::{
    HtmlRewriter, RewriteStrSettings, Settings, element, html_content::Element, rewrite_str, text,
};

use super::{Gallery, original_for_thumbnail};
use crate::downloader::{image_recovery::raster_path, is_html_path};
use crate::html_attrs::{decoded_attribute, set_decoded_attribute};
use crate::link_validation::resolve_local_reference;
use crate::pathmap::relative_link;

const DETAIL: &str = "data-wayback-detail-href";
const TITLE: &str = "data-wayback-thumbnail-title";
const SOURCE: &str = "data-wayback-thumbnail-srcset";
const UNAVAILABLE: &str = "Original photograph unavailable in this archive.";

/// A second pass can change the opening tag only after inspecting the entire
/// anchor. Its ordinal distinguishes plain thumbnails from text links to the
/// same page, including links that were disabled during an earlier run.
#[derive(Default)]
struct Anchor {
    href: Option<String>,
    src: Option<String>,
    annotated: bool,
    complex: bool,
}

/// Preserve interactive controls. Image load and error handlers are common
/// in older galleries and do not by themselves make an image clickable.
fn interactive(el: &Element<'_, '_>) -> bool {
    el.has_attribute("role")
        || el.attributes().iter().any(|attr| {
            let name = attr.name();
            name.starts_with("on") && !matches!(name.as_str(), "onload" | "onerror")
        })
}

/// Only empty-space text and one direct image child qualify for a link change.
fn anchors(html: &str) -> Result<Vec<Anchor>> {
    let items = RefCell::new(Vec::new());
    let settings = Settings {
        element_content_handlers: vec![
            element!("a", |el| {
                let detail = decoded_attribute(el, DETAIL);
                items.borrow_mut().push(Anchor {
                    annotated: detail.is_some(),
                    href: detail.or_else(|| decoded_attribute(el, "href")),
                    complex: interactive(el) || el.has_attribute("download"),
                    ..Anchor::default()
                });
                Ok(())
            }),
            element!("template a, picture a", |_| {
                if let Some(a) = items.borrow_mut().last_mut() {
                    a.complex = true;
                }
                Ok(())
            }),
            element!("a > *", |el| {
                if let Some(a) = items.borrow_mut().last_mut() {
                    if el.tag_name() != "img" || a.src.is_some() {
                        a.complex = true;
                    } else {
                        a.src = decoded_attribute(el, "src");
                        a.complex |= a.src.is_none()
                            || interactive(el)
                            || el.has_attribute("sizes")
                            || el.has_attribute("usemap")
                            || el.has_attribute("ismap")
                            || (!a.annotated
                                && (el.has_attribute(TITLE) || el.has_attribute(SOURCE)))
                            || (el.has_attribute("srcset") && !el.has_attribute(SOURCE));
                    }
                }
                Ok(())
            }),
            text!("a", |chunk| {
                if !chunk.as_str().trim().is_empty()
                    && let Some(a) = items.borrow_mut().last_mut()
                {
                    a.complex = true;
                }
                Ok(())
            }),
        ],
        ..Settings::default()
    };
    let mut parser = HtmlRewriter::new(settings, |_: &[u8]| {});
    parser.write(html.as_bytes())?;
    parser.end()?;
    Ok(items.into_inner())
}

/// A page that was never saved cannot corroborate a filename with its own
/// image tag. Require the album and photo names in both independent paths.
fn matches_detail(page: &Path, original: &Path) -> bool {
    let Some(parent) = page.parent() else {
        return false;
    };
    let (album, photo) = if page
        .file_stem()
        .is_some_and(|s| s.eq_ignore_ascii_case("index"))
    {
        (parent.parent(), parent.file_name())
    } else {
        (Some(parent), page.file_stem())
    };
    photo == original.file_stem()
        && album.and_then(Path::file_name) == original.parent().and_then(Path::file_name)
}

/// Only local relative document links may ever be restored from an attribute.
fn detail_path(root: &Path, file: &Path, href: &str) -> Option<PathBuf> {
    if href.trim_start().starts_with('/')
        || href.contains(['\\', '?', '#', ':'])
        || href.chars().any(char::is_control)
    {
        return None;
    }
    let path = resolve_local_reference(root, file, href)?;
    is_html_path(&path).then_some(path)
}

/// One occurrence of a detail link, identified within its source album.
struct Link {
    file: PathBuf,
    index: usize,
    annotated: bool,
}

/// All occurrences of the same detail URL must agree on one thumbnail.
struct Destination {
    thumb: PathBuf,
    conflicting: bool,
    links: Vec<Link>,
}

/// Delay changes until later albums have had a chance to contradict a match.
#[derive(Default)]
pub(super) struct Navigation {
    targets: HashMap<PathBuf, Destination>,
}

impl Navigation {
    /// Collect both the existing detail-page previews and missing-page links
    /// in a single read of the original album.
    pub(super) fn collect(
        &mut self,
        root: &Path,
        file: &Path,
        html: &str,
        gallery: &Gallery,
        evidence: &mut super::Evidence,
    ) -> Result<()> {
        for (index, anchor) in anchors(html)?.into_iter().enumerate() {
            let (Some(href), Some(src)) = (&anchor.href, &anchor.src) else {
                continue;
            };
            let Some(thumb) = resolve_local_reference(root, file, src) else {
                continue;
            };
            if let Some(original) = gallery.thumbnails.get(&thumb)
                && !gallery.originals.contains_key(original)
                && !original.try_exists()?
                && let Some(page) = resolve_local_reference(root, file, href)
            {
                super::record_preview(evidence, page, original, &thumb);
            }
            let Some(page) = detail_path(root, file, href) else {
                continue;
            };
            if !raster_path(&thumb) || original_for_thumbnail(&thumb).is_none() {
                continue;
            }
            let dest = self.targets.entry(page).or_insert_with(|| Destination {
                thumb: thumb.clone(),
                conflicting: false,
                links: Vec::new(),
            });
            dest.conflicting |= dest.thumb != thumb;
            if !anchor.complex {
                dest.links.push(Link {
                    file: file.into(),
                    index,
                    annotated: anchor.annotated,
                });
            }
        }
        Ok(())
    }

    /// A recovered detail page always takes precedence over an image link.
    pub(super) fn changes(self, gallery: &Gallery) -> Result<HashMap<PathBuf, Changes>> {
        let mut changes = HashMap::<PathBuf, Changes>::new();
        for (page, dest) in self.targets {
            let fallback = dest.fallback(&page, gallery)?;
            for link in dest.links {
                let change = match fallback {
                    Some(Fallback::Photo { image, show_image }) => Change::Open {
                        href: relative_link(&link.file, image),
                        show_image,
                    },
                    Some(Fallback::Thumbnail) => Change::Disable,
                    None if link.annotated => Change::Restore,
                    None => continue,
                };
                changes
                    .entry(link.file)
                    .or_default()
                    .insert(link.index, change);
            }
        }
        Ok(changes)
    }
}

/// A full image can fill an empty thumbnail slot as well as serve as the link destination.
enum Fallback<'a> {
    Photo { image: &'a Path, show_image: bool },
    Thumbnail,
}

impl Destination {
    /// Recover the original filename from the journal for converted thumbnails.
    /// If only the original survived, use the missing thumbnail's exact path.
    fn fallback<'a>(&self, page: &Path, gallery: &'a Gallery) -> Result<Option<Fallback<'a>>> {
        if self.conflicting || self.links.is_empty() || page.try_exists()? {
            return Ok(None);
        }
        let saved = gallery.thumbnails.get(&self.thumb);
        let Some(original) = saved
            .cloned()
            .or_else(|| original_for_thumbnail(&self.thumb))
        else {
            return Ok(None);
        };
        if !matches_detail(page, &original) || (saved.is_none() && self.thumb.try_exists()?) {
            return Ok(None);
        }
        if let Some(image) = gallery.originals.get(&original) {
            return Ok(Some(Fallback::Photo {
                image,
                show_image: saved.is_none(),
            }));
        }
        Ok((saved.is_some() && !original.try_exists()?).then_some(Fallback::Thumbnail))
    }
}

/// One update to a plain anchor and its only child.
pub(super) enum Change {
    Restore,
    Disable,
    Open { href: String, show_image: bool },
}

pub(super) type Changes = HashMap<usize, Change>;

/// Keep authored image titles and source URLs across repeated builds.
fn update_image(img: &mut Element<'_, '_>, change: &Change) -> Result<()> {
    if let Some(title) = decoded_attribute(img, TITLE) {
        img.remove_attribute(TITLE);
        if title.is_empty() {
            img.remove_attribute("title");
        } else {
            set_decoded_attribute(img, "title", &title)?;
        }
    }
    if img.has_attribute(SOURCE) {
        img.remove_attribute(SOURCE);
        img.remove_attribute("srcset");
    }
    match change {
        Change::Disable => {
            let title = decoded_attribute(img, "title").unwrap_or_default();
            set_decoded_attribute(img, TITLE, &title)?;
            let tooltip = if title.is_empty() {
                UNAVAILABLE.to_owned()
            } else {
                format!("{title} — {UNAVAILABLE}")
            };
            set_decoded_attribute(img, "title", &tooltip)?;
        }
        Change::Open {
            href,
            show_image: true,
        } => {
            set_decoded_attribute(img, "srcset", &format!("{} 1x", href.replace(',', "%2C")))?;
            img.set_attribute(SOURCE, "")?;
        }
        _ => {}
    }
    Ok(())
}

/// Apply the plan to the same document order that supplied the evidence.
pub(super) fn render(html: &str, changes: &Changes) -> Result<String> {
    let current = Cell::new(None);
    let mut anchors = 0;
    Ok(rewrite_str(
        html,
        RewriteStrSettings {
            element_content_handlers: vec![
                element!("a", |el| {
                    current.set(changes.get(&anchors));
                    anchors += 1;
                    let Some(change) = current.get() else {
                        return Ok(());
                    };
                    let Some(detail) =
                        decoded_attribute(el, DETAIL).or_else(|| decoded_attribute(el, "href"))
                    else {
                        return Ok(());
                    };
                    match change {
                        Change::Restore => {
                            el.remove_attribute(DETAIL);
                            set_decoded_attribute(el, "href", &detail)?;
                        }
                        Change::Disable => {
                            set_decoded_attribute(el, DETAIL, &detail)?;
                            el.remove_attribute("href");
                        }
                        Change::Open { href, .. } => {
                            set_decoded_attribute(el, DETAIL, &detail)?;
                            set_decoded_attribute(el, "href", href)?;
                        }
                    }
                    Ok(())
                }),
                element!("a > img", |img| {
                    if let Some(change) = current.get() {
                        update_image(img, change)?;
                    }
                    Ok(())
                }),
            ],
            ..RewriteStrSettings::default()
        },
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link_validation::validate_local_links;
    use std::fs;

    /// Apply the same two passes as publication while using synthetic capture evidence.
    fn apply(root: &Path, gallery: &Gallery, input: &str) -> String {
        let file = root.join("index.html");
        let mut nav = Navigation::default();
        nav.collect(
            root,
            &file,
            input,
            gallery,
            &mut super::super::Evidence::new(),
        )
        .unwrap();
        let changes = nav.changes(gallery).unwrap();
        changes
            .get(&file)
            .map_or_else(|| input.to_owned(), |plan| render(input, plan).unwrap())
    }

    /// Apply the tooltip only to the thumbnail and preserve the author's title
    /// and encoded destination across all three states, with no duplicate markup.
    #[test]
    fn disabled_then_direct_then_restored() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let thumb = root.join("shows/thumbs/rock&roll.jpg");
        let original = root.join("shows/rock&roll.jpg");
        let detail = root.join("shows/rock&roll.html");
        fs::create_dir_all(thumb.parent().unwrap()).unwrap();
        fs::write(&thumb, b"thumb").unwrap();
        let mut gallery = Gallery::default();
        gallery.thumbnails.insert(thumb.clone(), original.clone());
        let album = r#"<a href="shows/rock&amp;roll.html"> <img src="shows/thumbs/rock&amp;roll.jpg" title="A &amp; B" onload="ready()"> </a>"#;
        let disabled = apply(root, &gallery, album);
        assert!(disabled.contains(r#"<a data-wayback-detail-href="shows/rock&amp;roll.html">"#));
        assert!(disabled.contains(&format!("A &amp; B — {UNAVAILABLE}")));
        assert_eq!(apply(root, &gallery, &disabled), disabled);
        fs::write(root.join("index.html"), &disabled).unwrap();
        assert_eq!(
            validate_local_links(root).unwrap().missing[0].target,
            detail
        );

        fs::write(&original, b"image").unwrap();
        gallery.originals.insert(original.clone(), original);
        let direct = apply(root, &gallery, &disabled);
        assert!(
            direct.contains(r#" href="shows/rock&amp;roll.jpg""#),
            "{direct}"
        );
        assert!(!direct.contains(UNAVAILABLE) && !direct.contains("srcset"));
        assert_eq!(apply(root, &gallery, &direct), direct);
        fs::write(&detail, b"<p>Recovered</p>").unwrap();
        assert_eq!(apply(root, &gallery, &direct), album);
        assert_eq!(apply(root, &gallery, &disabled), album);
        assert_eq!(apply(root, &gallery, album), album);
    }

    /// Saved detail URLs follow the same confirmed path corrections as href.
    /// The restored link must point at the actual file discovered on resume.
    #[test]
    fn restores_a_remapped_detail_page() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let album = r#"<a data-wayback-detail-href="trip/frame/index.html"><img src="trip/thumbs/frame.jpg" data-wayback-thumbnail-title="" title="Original photograph unavailable in this archive."></a>"#;
        let page = PathBuf::from("trip/frame.htm");
        fs::create_dir(root.join("trip")).unwrap();
        fs::write(root.join(&page), "<h1>Trip</h1>").unwrap();
        let paths = HashMap::from([(PathBuf::from("trip/frame/index.html"), page)]);
        let remapped = crate::rewrite::remap_local_html_paths(
            album,
            Path::new("index.html"),
            &paths,
            &HashMap::new(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            apply(root, &Gallery::default(), &remapped),
            r#"<a href="trip/frame.htm"><img src="trip/thumbs/frame.jpg"></a>"#
        );
    }

    /// Do not change other image links, mixed content, authored navigation,
    /// alternate image sources, mismatched albums or an unverified local file.
    #[test]
    fn rejects_ambiguous_or_unrelated_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let thumb = root.join("media/trip/thumbs/frame.jpg");
        let original = root.join("media/trip/frame.jpg");
        fs::create_dir_all(thumb.parent().unwrap()).unwrap();
        fs::write(&thumb, b"image").unwrap();
        let mut gallery = Gallery::default();
        let img = r#"<img src="media/trip/thumbs/frame.jpg">"#;
        let link = format!(r#"<a href="trip/frame/index.html">{img}</a>"#);
        assert_eq!(apply(root, &gallery, &link), link);
        gallery.thumbnails.insert(thumb, original);
        for html in [
            link.replace("trip/frame/", "other/frame/"),
            link.replace("trip/frame/", "trip/other/"),
            link.replace("trip/frame/", "https://example.org/trip/frame/"),
            link.replace("trip/frame/", "../trip/frame/"),
            link.replace("index.html", "index.zip"),
            link.replace("index.html", "index.html#section"),
            link.replace("<a ", "<a onclick='go()' "),
            link.replace("<img ", "<img onclick='go()' "),
            link.replace("<img ", "<img srcset='full.jpg 2x' "),
            link.replace("<a ", "<a download "),
            link.replace("</a>", "Read more</a>"),
            link.replace("</a>", &format!("{img}</a>")),
            link.replace(img, &format!("<span>{img}</span>")),
            format!("<template>{link}</template>"),
            format!("{link}{}", link.replace("media/", "others/")),
        ] {
            assert_eq!(apply(root, &gallery, &html), html);
        }
    }
}
