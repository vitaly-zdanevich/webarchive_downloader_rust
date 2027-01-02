mod placeholders;
mod post_anchors;

pub use post_anchors::PostFragmentMismatch;
pub(crate) use post_anchors::PostAnchorIndex;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, anyhow};
use lol_html::{HtmlRewriter, Settings, element, end_tag, text};
use url::Url;

use crate::html_attrs::decoded_attribute;
use crate::text_encoding::TextDocumentKind;

macro_rules! collect_attr {
    ($selector:literal, $attr:literal, $references:ident, $origin:expr) => {{
        let references = Rc::clone(&$references);
        element!($selector, move |element| {
            if let Some(value) = decoded_attribute(element, $attr) {
                references.borrow_mut().push(ExtractedReference {
                    value,
                    origin: $origin,
                });
            }
            Ok(())
        })
    }};
}

macro_rules! collect_srcset_attr {
    ($selector:literal, $attr:literal, $references:ident) => {{
        let references = Rc::clone(&$references);
        element!($selector, move |element| {
            if let Some(value) = decoded_attribute(element, $attr) {
                references.borrow_mut().extend(
                    parse_srcset_references(&value)
                        .into_iter()
                        .map(|value| ExtractedReference {
                            value,
                            origin: ReferenceOrigin::EmbeddedSubresource,
                        }),
                );
            }
            Ok(())
        })
    }};
}

macro_rules! collect_javascript_attr {
    ($selector:literal, $attr:literal, $references:ident) => {{
        let references = Rc::clone(&$references);
        element!($selector, move |element| {
            if let Some(value) = decoded_attribute(element, $attr) {
                references
                    .borrow_mut()
                    .extend(extract_javascript_string_references(&value));
            }
            Ok(())
        })
    }};
}

macro_rules! collect_guarded_attr {
    ($selector:literal, $attr:literal, $references:ident, $origin:expr) => {{
        let references = Rc::clone(&$references);
        element!($selector, move |element| {
            if let Some(value) = decoded_attribute(element, $attr)
                && looks_like_url_reference_or_file(&value)
            {
                references.borrow_mut().push(ExtractedReference {
                    value,
                    origin: $origin,
                });
            }
            Ok(())
        })
    }};
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// A local reference whose rewritten target does not exist in the output tree.
pub struct MissingLocalLink {
    /// HTML, CSS, or JavaScript file that contains the missing reference.
    pub source: PathBuf,
    /// Reference text as it appeared in the source file.
    pub href: String,
    /// Resolved local filesystem target expected by the reference.
    pub target: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// An image element that has neither `src` nor `srcset`.
pub struct MissingImageSource {
    /// HTML file that contains the image element.
    pub source: PathBuf,
    /// Compact description of the image attributes useful for locating it.
    pub descriptor: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
/// Result of scanning generated local files for preservation defects.
pub struct LinkValidationReport {
    /// Number of local URL references checked for an existing target.
    pub checked: usize,
    /// Local URL references whose target does not exist.
    pub missing: Vec<MissingLocalLink>,
    /// Image elements that cannot render because no source attribute exists.
    pub missing_image_sources: Vec<MissingImageSource>,
    /// Explicitly empty decorative slots in hidden, inert controls.
    pub hidden_image_placeholders: usize,
    /// Distinct source/URL pairs still loading remote content, excluding trackers.
    pub remote_assets: BTreeSet<(PathBuf, String)>,
    /// Remote resources on known analytics, advertising and counter hosts.
    pub remote_trackers: BTreeSet<(PathBuf, String)>,
    /// Root-relative or traversing HTML/CSS links outside a project deployment.
    pub escaping_document_links: BTreeSet<(PathBuf, String)>,
	/// Existing HTML files recognized as redirects or missing-content/error placeholders.
	pub unusable_html: Vec<PathBuf>,
	/// Static script URLs that resolve outside a project mounted below the origin root.
	pub escaping_script_links: BTreeSet<(PathBuf, String)>,
	/// Distinct topic/fragment pairs with a proven alternative on the same page.
	pub mismatched_post_fragments: BTreeSet<PostFragmentMismatch>,
}

impl LinkValidationReport {
    /// Separate remote dependencies and hidden controls from missing local files.
    pub fn print_deployment_diagnostics(&self, root: &Path) {
        println!("hidden image placeholders: {}", self.hidden_image_placeholders);
        println!("remote assets: {}; remote trackers: {}", self.remote_assets.len(), self.remote_trackers.len());
        println!("document links escaping the project: {}", self.escaping_document_links.len());
        for (source, href) in self.remote_assets.iter().take(20) {
            println!("remote asset: {} -> {href}", source.strip_prefix(root).unwrap_or(source).display());
        }
        for (source, href) in self.escaping_document_links.iter().take(20) {
            println!("document link escapes project: {} -> {href}", source.strip_prefix(root).unwrap_or(source).display());
        }
    }

    /// External navigation is intentional. Only embedded HTTP(S) dependencies
    /// require network access for presentation, including protocol-relative URLs.
    fn record_remote_asset(&mut self, source: &Path, reference: &ExtractedReference) {
        if reference.origin == ReferenceOrigin::Navigation { return; }
        let href = reference.value.trim();
        let parsed = if href.starts_with("//") {
            Url::parse(&format!("https:{href}"))
        } else if href.contains(':') {
            Url::parse(href)
        } else { return };
        let Ok(url) = parsed else { return };
        if !matches!(url.scheme(), "http" | "https") { return; }
        let Some(host) = url.host_str() else { return };
        let entries = if crate::noise::is_external_tracker_or_ad_host(host) {
            &mut self.remote_trackers
        } else {
            &mut self.remote_assets
        };
        entries.insert((source.to_owned(), href.to_owned()));
    }

	/// Prints distinct target fragments separately from missing files eligible for Wayback recovery.
	pub fn print_post_fragment_mismatches(&self, root: &Path) {
		if !self.mismatched_post_fragments.is_empty() {
			println!("repairable phpBB post fragments: {}", self.mismatched_post_fragments.len());
			for mismatch in self.mismatched_post_fragments.iter().take(20) {
				let target = mismatch.target.strip_prefix(root).unwrap_or(&mismatch.target);
				println!("phpBB post fragment: {}#{} -> #{}", target.display(), mismatch.requested, mismatch.actual);
			}
		}
	}

	/// Prints script locations separately from missing files that Wayback can recover.
	pub fn print_escaping_script_links(&self, root: &Path) {
		for (script, href) in self.escaping_script_links.iter().take(20) {
			println!("script link escapes project: {} -> {href}", script.strip_prefix(root).unwrap_or(script).display());
		}
	}

	/// Counts distinct missing paths independently of how many pages reference them.
	pub fn unique_missing_targets(&self) -> usize {
		self.missing.iter().map(|link| &link.target).collect::<HashSet<_>>().len()
	}
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReferenceOrigin {
    Navigation,
    EmbeddedSubresource,
    /// A module specifier or a URL explicitly resolved against import.meta.url.
    ScriptRelative,
    /// Frames navigate to documents but also make automatic requests.
    Frame,
    /// Computed requests are diagnostic evidence, never complete download targets.
    Runtime,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExtractedReference {
    pub value: String,
    pub origin: ReferenceOrigin,
}

/// Reuses the validation parser to discover archived HTML, CSS, and JavaScript dependencies
/// along with whether each reference is navigational or an embedded page subresource.
pub(crate) fn extract_typed_document_references(
	input: &str,
	kind: TextDocumentKind,
) -> Result<Vec<ExtractedReference>> {
	let mut references = match kind {
		TextDocumentKind::Html => extract_html_references(input)?.references,
		TextDocumentKind::Css => extract_css_url_references(input)
			.into_iter()
			.map(|value| ExtractedReference {
				value,
				origin: ReferenceOrigin::EmbeddedSubresource,
			})
			.collect(),
		TextDocumentKind::JavaScript => extract_javascript_string_references(input),
	};
	references.retain(|r| r.origin != ReferenceOrigin::Runtime);
	for reference in &mut references {
		if reference.origin == ReferenceOrigin::Frame {
			reference.origin = ReferenceOrigin::Navigation;
		}
	}
	Ok(references)
}

/// Validates local references in generated HTML, CSS, and standalone JavaScript.
///
/// The scan checks ordinary attributes, `srcset`, inline CSS, CSS files, common
/// JavaScript string references, legacy applet/object attributes, meta refresh
/// targets, phpBB post fragment spellings, and images missing both `src` and `srcset`.
/// Validation is read-only; unresolved references remain intact for future recovery.
pub fn validate_local_links(root: &Path) -> Result<LinkValidationReport> {
    validate_with_targets(root, &mut |_| {})
}

/// Also visit resolved, site-relative targets so a publishing pass can protect files
/// still in use, including URLs in scripts resolved against each loading page.
pub(crate) fn validate_with_targets(
    root: &Path,
    visit: &mut dyn FnMut(&Path),
) -> Result<LinkValidationReport> {
    let root = normalize_path(root);
    let root = if root.as_os_str().is_empty() { std::env::current_dir()? } else { root };
    let mut files = Vec::new();
    collect_candidate_files(&root, &mut files)?;
    files.sort();

    let mut report = LinkValidationReport::default();
    let mut post_anchors = PostAnchorIndex::new(&files);
    let mut scripts: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
    for file in files {
        if is_script_file(&file) {
            scripts.entry(file).or_default();
            continue;
        }
        let input = read_lossy(&file)?;
        let references =
            if is_html_file(&file) {
				if crate::soft_redirect::is_unusable_html_capture(&input) {
					report.unusable_html.push(file.clone());
				}
                let html_report = extract_html_references(&input)
                    .with_context(|| format!("failed to parse {}", file.display()))?;
                for href in html_report.post_links {
                    if let Some(mismatch) = post_anchors.mismatch(&root, &file, &href)? {
                        report.mismatched_post_fragments.insert(mismatch);
                    }
                }
                for src in &html_report.scripts {
                    if let Some(script) = resolve_local_reference(&root, &file, src) {
                        scripts.entry(script).or_default().insert(file.clone());
                    }
                }
                report.missing_image_sources.extend(
                    html_report
                        .missing_image_sources
                        .into_iter()
                        .map(|descriptor| MissingImageSource {
                            source: file.clone(),
                            descriptor,
                        }),
                );
                report.hidden_image_placeholders += html_report.hidden_image_placeholders;
                html_report.references
            } else {
                extract_typed_document_references(&input, TextDocumentKind::Css)?
            };
        let mut seen_in_file = HashSet::new();
        for reference in references {
            report.record_remote_asset(&file, &reference);
            if reference.origin == ReferenceOrigin::Runtime {
                if reference.value.starts_with('/') && !reference.value.starts_with("//") {
                    report.checked += usize::from(report.escaping_document_links.insert((file.clone(), reference.value)));
                }
                continue;
            }
            let href = reference.value;
            if !seen_in_file.insert(href.clone()) { continue; }
            let trimmed = href.trim();
            let target = resolve_local_reference(&root, &file, &href);
            if !should_skip_reference(trimmed) && !has_external_url_scheme(trimmed)
                && !strip_query_and_fragment(trimmed).is_empty()
                && (trimmed.starts_with('/') || (target.is_none() && Url::parse(trimmed).is_err()))
            {
                report.escaping_document_links.insert((file.clone(), href.clone()));
                report.checked += usize::from(target.is_none());
            }
            if let Some(target) = target {
                visit(target.strip_prefix(&root)?);
                check_target(&mut report, &file, &href, target);
            }
        }
    }
    validate_script_links(&root, scripts, &mut report, visit)?;
    Ok(report)
}

/// A script's DOM URLs resolve against each loading document. At a subpath, a leading slash
/// or a traversal above the output root escapes the project even if a namesake file exists.
fn validate_script_links(
	root: &Path, scripts: BTreeMap<PathBuf, BTreeSet<PathBuf>>, report: &mut LinkValidationReport,
	visit: &mut dyn FnMut(&Path),
) -> Result<()> {
	let canonical_root = root.canonicalize()?;
	for (script, pages) in scripts {
		if !script.is_file() || !script.canonicalize()?.starts_with(&canonical_root) {
			continue;
		}
		let bytes = fs::read(&script)?;
		let Ok(input) = crate::text_encoding::decode_text(&bytes, None, TextDocumentKind::JavaScript) else { continue };
		let references = extract_javascript_string_references(&input);
		let mut seen = HashSet::new();
		let mut directories = HashSet::new();
		let document_bases: Vec<&Path> = pages.iter().map(PathBuf::as_path)
			.filter(|page| directories.insert(page.parent())).collect();
		for reference in references {
			report.record_remote_asset(&script, &reference);
			let href = reference.value;
			if href.starts_with("//") || should_skip_reference(&href) || Url::parse(&href).is_ok() {
				continue;
			}
			if href.starts_with('/') {
				report.checked += usize::from(report.escaping_script_links.insert((script.clone(), href)));
				continue;
			}
			let script_base = [script.as_path()];
			let bases = if reference.origin == ReferenceOrigin::ScriptRelative {
				&script_base[..]
			} else { &document_bases };
			for page in bases {
				if let Some(target) = resolve_local_reference(root, page, &href) {
					if seen.insert((href.clone(), target.clone())) {
						visit(target.strip_prefix(root)?);
						check_target(report, &script, &href, target);
					}
				} else if !strip_query_and_fragment(&href).is_empty() {
					report.checked += usize::from(report.escaping_script_links.insert((script.clone(), href.clone())));
				}
			}
		}
	}
	Ok(())
}

/// Records a resolved archive path without following an external URL.
fn check_target(report: &mut LinkValidationReport, source: &Path, href: &str, target: PathBuf) {
	report.checked += 1;
	if !target_exists_for_static_host(&target) {
		report.missing.push(MissingLocalLink { source: source.to_owned(), href: href.to_owned(), target });
	}
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct HtmlReferenceReport {
    references: Vec<ExtractedReference>,
    missing_image_sources: Vec<String>,
    hidden_image_placeholders: usize,
    /// Sources of executable script elements, for checking document-relative script URLs.
    scripts: Vec<String>,
    /// Anchor and area links with fragments on pages whose URL base is known.
    post_links: Vec<String>,
}

fn is_embedded_subresource_link(element: &lol_html::html_content::Element<'_, '_>) -> bool {
    let Some(rel) = element.get_attribute("rel") else {
        return false;
    };
    rel.split_whitespace().any(|token| {
        matches!(
            token.to_ascii_lowercase().as_str(),
            "stylesheet"
                | "icon"
                | "shortcut"
                | "apple-touch-icon"
                | "apple-touch-icon-precomposed"
                | "mask-icon"
                | "manifest"
                | "preload"
                | "modulepreload"
                | "prefetch"
        )
    })
}

fn extract_html_references(input: &str) -> Result<HtmlReferenceReport> {
    let references = Rc::new(RefCell::new(Vec::new()));
    let missing_image_sources = Rc::new(RefCell::new(Vec::new()));
    let hidden_image_placeholders = Cell::new(0);
    let scope = Rc::new(Cell::new(placeholders::Scope::default()));
    let scripts = RefCell::new(Vec::new());
    let post_links = RefCell::new(Vec::new());
    let has_base = Cell::new(false);
    {
        let script_text_references = Rc::clone(&references);
        let style_attr_references = Rc::clone(&references);
        let style_text_references = Rc::clone(&references);
        let missing_image_sources_handler = Rc::clone(&missing_image_sources);
		let javascript_script = Rc::new(Cell::new(true));
		let mut script_text = String::new();
        let settings = Settings {
            element_content_handlers: vec![
				element!("script", {
					let javascript_script = Rc::clone(&javascript_script);
				let scripts = &scripts;
					move |element| {
						javascript_script.set(crate::javascript::is_javascript_element(element));
					if javascript_script.get() && let Some(src) = decoded_attribute(element, "src") {
						scripts.borrow_mut().push(src);
					}
						Ok(())
					}
				}),
                // The original detail page remains a recovery and validation target
                // even when the album displays a non-link or opens the image directly.
                collect_attr!("a[data-wayback-detail-href]", "data-wayback-detail-href", references, ReferenceOrigin::Navigation),
                element!("*[href]", {
                    let references = Rc::clone(&references);
                    let post_links = &post_links;
                    let has_base = &has_base;
                    move |element| {
                        let tag = element.tag_name();
                        if tag == "base" {
                            has_base.set(true);
                        } else if let Some(value) = decoded_attribute(element, "href") {
                            if matches!(tag.as_str(), "a" | "area") && value.contains('#') {
                                post_links.borrow_mut().push(value.clone());
                            }
                            let origin = if tag.eq_ignore_ascii_case("link")
                                && is_embedded_subresource_link(element)
                            {
                                ReferenceOrigin::EmbeddedSubresource
                            } else {
                                ReferenceOrigin::Navigation
                            };
                            references
                                .borrow_mut()
                                .push(ExtractedReference { value, origin });
                        }
                        Ok(())
                    }
                }),
                element!("*[src]", {
                    let references = Rc::clone(&references);
                    move |element| {
                        if let Some(value) = decoded_attribute(element, "src") {
                            let tag = element.tag_name();
                            let origin = if tag.eq_ignore_ascii_case("frame")
                                || tag.eq_ignore_ascii_case("iframe")
                            {
                                ReferenceOrigin::Frame
                            } else {
                                ReferenceOrigin::EmbeddedSubresource
                            };
                            references
                                .borrow_mut()
                                .push(ExtractedReference { value, origin });
                        }
                        Ok(())
                    }
                }),
                collect_attr!("blockquote[cite]", "cite", references, ReferenceOrigin::Navigation),
                collect_attr!("q[cite]", "cite", references, ReferenceOrigin::Navigation),
                collect_attr!("del[cite]", "cite", references, ReferenceOrigin::Navigation),
                collect_attr!("ins[cite]", "cite", references, ReferenceOrigin::Navigation),
                element!("form[action]", {
                    let references = Rc::clone(&references);
                    move |element| {
                        if let Some(value) = decoded_attribute(element, "action")
                            && !is_selectorless_query_required_form_action(&value)
                        {
                            references.borrow_mut().push(ExtractedReference {
                                value,
                                origin: ReferenceOrigin::Navigation,
                            });
                        }
                        Ok(())
                    }
                }),
                collect_attr!("object[data]", "data", references, ReferenceOrigin::EmbeddedSubresource),
                collect_guarded_attr!("object[codebase]", "codebase", references, ReferenceOrigin::Navigation),
                collect_guarded_attr!("applet[code]", "code", references, ReferenceOrigin::EmbeddedSubresource),
                collect_guarded_attr!("option[value]", "value", references, ReferenceOrigin::Navigation),
                element!("param[value]", {
                    let references = Rc::clone(&references);
                    move |element| {
                        if let Some(value) = decoded_attribute(element, "value")
                            && looks_like_url_reference_or_file(&value)
                        {
                            let origin = if looks_like_static_subresource_reference(&value) {
                                ReferenceOrigin::EmbeddedSubresource
                            } else {
                                ReferenceOrigin::Navigation
                            };
                            references
                                .borrow_mut()
                                .push(ExtractedReference { value, origin });
                        }
                        Ok(())
                    }
                }),
                collect_attr!("video[poster]", "poster", references, ReferenceOrigin::EmbeddedSubresource),
                collect_attr!("*[background]", "background", references, ReferenceOrigin::EmbeddedSubresource),
                collect_srcset_attr!("*[srcset]", "srcset", references),
                element!("applet[archive]", {
                    let references = Rc::clone(&references);
                    move |element| {
                        if let Some(value) = decoded_attribute(element, "archive") {
                            references.borrow_mut().extend(
                                value
                                    .split(',')
                                    .map(str::trim)
                                    .filter(|value| looks_like_url_reference_or_file(value))
                                    .map(|value| ExtractedReference {
                                        value: value.to_owned(),
                                        origin: ReferenceOrigin::EmbeddedSubresource,
                                    }),
                            );
                        }
                        Ok(())
                    }
                }),
                element!("meta[http-equiv][content]", {
                    let references = Rc::clone(&references);
                    move |element| {
                        if element
                            .get_attribute("http-equiv")
                            .is_some_and(|value| value.trim().eq_ignore_ascii_case("refresh"))
                            && let Some(value) = decoded_attribute(element, "content")
                            && let Some(reference) = extract_meta_refresh_reference(&value)
                        {
                            references.borrow_mut().push(ExtractedReference {
                                value: reference,
                                origin: ReferenceOrigin::Navigation,
                            });
                        }
                        Ok(())
                    }
                }),
                collect_javascript_attr!("*[onclick]", "onclick", references),
                collect_javascript_attr!("*[onfocus]", "onfocus", references),
                collect_javascript_attr!("*[onblur]", "onblur", references),
                collect_javascript_attr!("*[onchange]", "onchange", references),
                collect_javascript_attr!("*[onload]", "onload", references),
                collect_javascript_attr!("*[onmousedown]", "onmousedown", references),
                collect_javascript_attr!("*[onmouseout]", "onmouseout", references),
                collect_javascript_attr!("*[onmouseover]", "onmouseover", references),
                collect_javascript_attr!("*[onmouseup]", "onmouseup", references),
                element!("a, [style], [hidden]", {
                    let scope = Rc::clone(&scope);
                    move |element| {
                        if element.can_have_content() {
                            let outer = scope.get();
                            let inner = outer.inside(element);
                            if inner != outer {
                                scope.set(inner);
                                let scope = Rc::clone(&scope);
                                element.on_end_tag(end_tag!(move |_| {
                                    scope.set(outer);
                                    Ok(())
                                }))?;
                            }
                        }
                        Ok(())
                    }
                }),
                element!("img", {
                    let placeholders = &hidden_image_placeholders;
                    move |element| {
                        if element
                            .get_attribute("src")
                            .is_none_or(|value| value.trim().is_empty())
                            && element
                                .get_attribute("srcset")
                                .is_none_or(|value| value.trim().is_empty())
                        {
                            if scope.get().inside(element).is_empty_slot(element) {
                                placeholders.set(placeholders.get() + 1);
                            } else {
                                missing_image_sources_handler.borrow_mut().push(describe_img_without_source(element));
                            }
                        }
                        Ok(())
                    }
                }),
                element!("*[style]", move |element| {
                    if let Some(value) = decoded_attribute(element, "style") {
                        style_attr_references.borrow_mut().extend(
                            extract_css_url_references(&value)
                                .into_iter()
                                .map(|value| ExtractedReference {
                                    value,
                                    origin: ReferenceOrigin::EmbeddedSubresource,
                                }),
                        );
                    }
                    Ok(())
                }),
                text!("style", move |chunk| {
                    style_text_references.borrow_mut().extend(
                        extract_css_url_references(chunk.as_str())
                            .into_iter()
                            .map(|value| ExtractedReference {
                                value,
                                origin: ReferenceOrigin::EmbeddedSubresource,
                            }),
                    );
                    Ok(())
                }),
                text!("script", move |chunk| {
					script_text.push_str(chunk.as_str());
					if chunk.last_in_text_node() {
						if javascript_script.get() {
							script_text_references.borrow_mut().extend(extract_javascript_string_references(&script_text));
						}
						script_text.clear();
					}
                    Ok(())
                }),
            ],
            ..Settings::default()
        };

        let mut rewriter = HtmlRewriter::new(settings, |_chunk: &[u8]| {});
        rewriter.write(input.as_bytes())?;
        rewriter.end()?;
    }

    let references = Rc::try_unwrap(references)
        .map_err(|_| anyhow!("HTML reference collector still has outstanding references"))
        .map(RefCell::into_inner)?;
    let missing_image_sources = Rc::try_unwrap(missing_image_sources)
        .map_err(|_| anyhow!("HTML image-source collector still has outstanding references"))
        .map(RefCell::into_inner)?;

    Ok(HtmlReferenceReport {
        post_links: if has_base.get() { Vec::new() } else { post_links.into_inner() },
        scripts: scripts.into_inner(),
        references,
        missing_image_sources,
        hidden_image_placeholders: hidden_image_placeholders.get(),
    })
}

fn describe_img_without_source(element: &lol_html::html_content::Element<'_, '_>) -> String {
    let mut parts = Vec::new();
    for attr in ["id", "name", "alt", "width", "height", "class"] {
        if let Some(value) = element.get_attribute(attr) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                parts.push(format!("{attr}={trimmed:?}"));
            }
        }
    }
    if parts.is_empty() {
        "img".to_owned()
    } else {
        format!("img {}", parts.join(" "))
    }
}

pub(crate) fn extract_meta_refresh_reference(input: &str) -> Option<String> {
    let lower = input.to_ascii_lowercase();
    let url_marker = lower.find("url=")?;
    let value_start = url_marker + 4;
    let leading_ws = input[value_start..]
        .chars()
        .take_while(|character| character.is_whitespace())
        .map(char::len_utf8)
        .sum::<usize>();
    let value_start = value_start + leading_ws;
    let rest = &input[value_start..];
    if let Some(quote) = rest.chars().next().filter(|c| *c == '\'' || *c == '"') {
        let quoted_start = value_start + quote.len_utf8();
        let relative_end = input[quoted_start..].find(quote)?;
        Some(input[quoted_start..quoted_start + relative_end].to_owned())
    } else {
        let end = rest
            .find(|character: char| character == ';' || character.is_whitespace())
            .unwrap_or(rest.len());
        (!rest[..end].is_empty()).then(|| rest[..end].to_owned())
    }
}

fn extract_css_url_references(input: &str) -> Vec<String> {
	crate::css_refs::references(input)
		.into_iter()
		.map(|reference| reference.value)
		.filter(|value| !strip_query_and_fragment(value.trim()).ends_with('/'))
		.collect()
}

fn parse_srcset_references(input: &str) -> Vec<String> {
    input
        .split(',')
        .filter_map(|candidate| candidate.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

/// Discovers decoded URL strings and generated HTML dependencies using the same JS parser as rewriting.
fn extract_javascript_string_references(input: &str) -> Vec<ExtractedReference> {
	let mut references: Vec<_> = crate::javascript::network_prefixes(input)
		.map(|value| ExtractedReference { value, origin: ReferenceOrigin::Runtime }).collect();
	for literal in crate::javascript::strings(input) {
		if literal.is_bare_specifier() { continue; }
		if literal.base != crate::javascript::LiteralBase::Document {
			references.push(ExtractedReference { value: literal.value, origin: ReferenceOrigin::ScriptRelative });
		} else if !literal.is_concatenated && looks_like_javascript_url_reference(&literal.value) {
			let origin = if looks_like_static_subresource_reference(&literal.value) {
				ReferenceOrigin::EmbeddedSubresource
			} else {
				ReferenceOrigin::Navigation
			};
			references.push(ExtractedReference {
				value: literal.value,
				origin,
			});
		} else if literal.value.contains('<') && literal.value.contains('>')
			&& let Ok(fragment) = extract_html_references(&literal.value)
		{
			references.extend(fragment.references);
		}
	}

	references
}

fn looks_like_static_subresource_reference(value: &str) -> bool {
	let path = strip_query_and_fragment(value.trim());
	let Some(file_name) = path.rsplit('/').next() else {
		return false;
	};
	let Some((_, extension)) = file_name.rsplit_once('.') else {
		return false;
	};
	matches!(
		extension.to_ascii_lowercase().as_str(),
		"avif"
			| "bmp"
			| "css"
			| "eot"
			| "gif"
			| "ico"
			| "jpe"
			| "jpeg"
			| "jpg"
			| "jxl"
			| "js"
			| "m4a"
			| "mid"
			| "midi"
			| "mjs"
			| "mov"
			| "mp3"
			| "mp4"
			| "ogg"
			| "otf"
			| "png"
			| "svg"
			| "swf"
			| "ttf"
			| "wav"
			| "webm"
			| "webp"
			| "woff"
			| "woff2"
	)
}

fn looks_like_javascript_url_reference(value: &str) -> bool {
	if !looks_like_url_reference_or_file(value) {
		return false;
	}
	let trimmed = value.trim();
	let lower = trimmed.to_ascii_lowercase();
	// Exclude bare path delimiters and directory prefixes (`"/"`, `"./"`, `"../"`, `"/img/"`)
	// common in JS string splitting/prefix code; full `http(s)://.../` URLs remain allowed.
	if !lower.starts_with("http://")
		&& !lower.starts_with("https://")
		&& strip_query_and_fragment(trimmed).ends_with('/')
	{
		return false;
	}
	true
}

fn looks_like_url_reference_or_file(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && trimmed == value
        && !trimmed.contains('\\')
        && !trimmed.contains(char::is_whitespace)
        && !should_skip_reference(trimmed)
        && !is_dynamic_action_reference(trimmed)
        && ((trimmed.starts_with('/') && !trimmed.starts_with("//"))
            || trimmed.starts_with("./")
            || trimmed.starts_with("../")
            || trimmed.starts_with("http://")
            || trimmed.starts_with("https://")
            || looks_like_file_reference(trimmed))
}

fn is_dynamic_action_reference(value: &str) -> bool {
    let path = strip_query_and_fragment(value).to_ascii_lowercase();
    path == "/cgi-bin" || path.starts_with("/cgi-bin/") || path.contains("/cgi-bin/")
}

fn looks_like_file_reference(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed != value
        || trimmed.contains('\\')
        || trimmed.contains(char::is_whitespace)
        || should_skip_reference(trimmed)
    {
        return false;
    }

    let path = strip_query_and_fragment(trimmed);
    let Some(file_name) = path.rsplit('/').next() else {
        return false;
    };
    let Some((_, extension)) = file_name.rsplit_once('.') else {
        return false;
    };
    is_common_reference_extension(extension)
}

fn is_common_reference_extension(extension: &str) -> bool {
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "7z" | "avi"
            | "avif"
            | "bmp"
            | "class"
            | "css"
            | "exe"
            | "gif"
            | "gz"
            | "htm"
            | "html"
            | "ico"
            | "jar"
            | "jpe"
            | "jpeg"
            | "jpg"
            | "jxl"
            | "js"
            | "mid"
            | "midi"
            | "mov"
            | "mp3"
            | "mp4"
            | "msi"
            | "pdf"
            | "png"
            | "rar"
            | "svg"
            | "swf"
            | "tar"
            | "tgz"
            | "txt"
            | "wav"
            | "webp"
            | "woff"
            | "woff2"
            | "zip"
    )
}

/// Enumerate regular documents and scripts without following symlinks.
pub(crate) fn collect_candidate_files(root: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(root).with_context(|| format!("failed to read {}", root.display()))? {
        let entry = entry.with_context(|| format!("failed to read entry in {}", root.display()))?;
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to read file type for {}", entry.path().display()))?;
        let path = entry.path();

        if file_type.is_dir() {
            collect_candidate_files(&path, files)?;
        } else if file_type.is_file() && is_candidate_file(&path) {
            files.push(path);
        }
    }
    Ok(())
}

/// Collects regular HTML files without following directory or file symlinks.
pub(crate) fn collect_html_files(root: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(root).with_context(|| format!("failed to read {}", root.display()))? {
        let entry = entry.with_context(|| format!("failed to read entry in {}", root.display()))?;
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to read file type for {}", entry.path().display()))?;
        let path = entry.path();

        if file_type.is_dir() {
            collect_html_files(&path, files)?;
        } else if file_type.is_file() && is_html_file(&path) {
            files.push(path);
        }
    }
    Ok(())
}

/// Repairs only proven, local HTML-suffix navigation links, preserving other bytes.
///
/// This intentionally does not rerun archive URL rewriting on already mapped URLs.
/// Pages with a base URL, forms, meaningful queries and missing destinations stay intact.
pub(crate) fn repair_local_navigation_html(
	root: &Path,
	file: &Path,
	input: &[u8],
) -> Result<(Vec<u8>, usize)> {
	rewrite_navigation_hrefs(input, |href| Ok(existing_html_navigation_target(root, file, href)))
}

/// Applies a change to an anchor or area's HTML attribute value, preserving pages with a base URL.
fn rewrite_navigation_hrefs(
	input: &[u8],
	mut replacement: impl FnMut(&str) -> Result<Option<String>>,
) -> Result<(Vec<u8>, usize)> {
	let mut output = Vec::with_capacity(input.len());
	let repaired = Cell::new(0);
	let has_base = Cell::new(false);
	{
		let settings = Settings {
			element_content_handlers: vec![
				element!("base[href]", |_| { has_base.set(true); Ok(()) }),
				element!("a[href], area[href]", |element| {
					if let Some(href) = element.get_attribute("href")
						&& let Some(replacement) = replacement(&href)? {
						element.set_attribute("href", &replacement)?;
						repaired.set(repaired.get() + 1);
					}
					Ok(())
				}),
			],
			..Settings::default()
		};
		let mut rewriter = HtmlRewriter::new(settings, |chunk: &[u8]| output.extend_from_slice(chunk));
		rewriter.write(input)?;
		rewriter.end()?;
	}
	if has_base.get() { return Ok((Vec::new(), 0)); }
	Ok((output, repaired.get()))
}

/// Resolves a missing relative dynamic-page link only to its existing HTML counterpart.
fn existing_html_navigation_target(root: &Path, file: &Path, href: &str) -> Option<String> {
	let decoded = html_escape::decode_html_entities(href);
	let href = decoded.trim();
	let target = resolve_local_reference(root, file, href)?;
	if target_exists_for_static_host(&target) { return None; }
	let extension = target.extension()?.to_str()?.to_ascii_lowercase();
	if !matches!(extension.as_str(), "php" | "cgi" | "asp" | "aspx" | "jsp" | "cfm") {
		return None;
	}
	let url = Url::parse("https://local-repair.invalid/").ok()?.join(href).ok()?;
	if url
		.query_pairs()
		.any(|(key, value)| !crate::pathmap::is_volatile_query_param(&key, &value))
	{
		return None;
	}
	let candidate = target.with_file_name(format!("{}.html", target.file_name()?.to_str()?));
	let canonical = candidate.canonicalize().ok()?;
	if !canonical.starts_with(root) { return None; }
	let metadata = fs::metadata(&canonical).ok()?;
	if !metadata.is_file() || metadata.len() == 0 { return None; }
	// A repaired origin-root URL must also work below a project subdirectory.
	let mut replacement = if href.starts_with('/') {
		crate::pathmap::relative_link(file, &candidate)
	} else {
		format!("{}.html", strip_query_and_fragment(href))
	};
	if let Some((_, fragment)) = href.split_once('#') {
		replacement.push('#');
		replacement.push_str(fragment);
	}
	Some(replacement)
}

/// Resolves a relative reference inside the output tree without following symlinks.
pub(crate) fn resolve_local_reference(root: &Path, from_file: &Path, href: &str) -> Option<PathBuf> {
    let trimmed = href.trim();
    if trimmed.is_empty()
        || should_skip_reference(trimmed)
        || has_external_url_scheme(trimmed)
        || Url::parse(trimmed).is_ok()
    {
        return None;
    }

    let path = strip_query_and_fragment(trimmed);
    if path.is_empty() {
        return None;
    }

    let decoded = percent_decode(path);
    let target = if decoded.starts_with('/') {
        root.join(decoded.trim_start_matches('/'))
    } else {
        from_file.parent().unwrap_or(root).join(decoded)
    };
    let target = normalize_path(&target);
    if target.starts_with(root) {
        Some(target)
    } else {
        None
    }
}

fn is_selectorless_query_required_form_action(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(base) = Url::parse("http://local.invalid/forums/") else {
        return false;
    };
    let Ok(url) = base.join(&crate::pathmap::unwrap_wayback_url(trimmed)) else {
        return false;
    };
    let path = url.path().to_ascii_lowercase();
    (path.ends_with("/viewforum.php") || path.ends_with("/viewtopic.php"))
        && crate::pathmap::canonical_query_without_volatile_params(&url).is_none()
}

fn has_external_url_scheme(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("ftp://")
        || lower.starts_with("irc://")
        || lower.starts_with("news:")
        || lower.starts_with("aim:")
        || lower.starts_with("callto:")
        || lower.starts_with("skype:")
}

fn target_exists_for_static_host(target: &Path) -> bool {
    target.is_file() || target.join("index.html").is_file() || target.join("index.htm").is_file()
}

fn strip_query_and_fragment(value: &str) -> &str {
    let query = value.find('?');
    let fragment = value.find('#');
    match (query, fragment) {
        (Some(query), Some(fragment)) => &value[..query.min(fragment)],
        (Some(index), None) | (None, Some(index)) => &value[..index],
        (None, None) => value,
    }
}

fn should_skip_reference(value: &str) -> bool {
    value.starts_with('#')
        || value.starts_with("//")
        || value.starts_with("mailto:")
        || value.starts_with("tel:")
        || value.starts_with("javascript:")
        || value.starts_with("data:")
        || value.starts_with("blob:")
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
        }
    }
    normalized
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            output.push(high * 16 + low);
            index += 3;
        } else {
            output.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn read_lossy(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn is_candidate_file(path: &Path) -> bool {
    is_html_file(path) || is_css_file(path) || is_script_file(path)
}

/// Identifies conventional external scripts, including ECMAScript modules.
fn is_script_file(path: &Path) -> bool {
	path.extension().and_then(|ext| ext.to_str())
		.is_some_and(|ext| ext.eq_ignore_ascii_case("js") || ext.eq_ignore_ascii_case("mjs"))
}

fn is_html_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("html")
                || extension.eq_ignore_ascii_case("htm")
                || extension.eq_ignore_ascii_case("xhtml")
        })
}

fn is_css_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("css"))
}

#[cfg(test)]
mod tests {
    use super::*;

	/// Validation reports missing targets without changing references or source encoding.
	#[test]
	fn preserves_unresolved_references_and_original_bytes() {
		let directory = tempfile::tempdir().unwrap();
		let root = directory.path();
		let mut html = br#"<a href="missing.html">Page</a><a href="game.zip">Download</a><img src="missing.gif"><script src="missing.js"></script><link href="missing.css" rel="stylesheet"><a style="background: url(inline.gif)" onmouseover="swap('hover.gif')">Hover</a><style>body { background: url(style.gif); }</style><script>var image = 'script.gif';</script>"#.to_vec();
		html.push(0xe9);
		let css = br#"body { background: url("background.gif"); }"#;
		fs::write(root.join("index.html"), &html).unwrap();
		fs::write(root.join("style.css"), css).unwrap();

		let report = validate_local_links(root).unwrap();

		assert_eq!(report.checked, 10);
		assert_eq!(report.missing.len(), 10);
		assert!(report.missing_image_sources.is_empty());
		assert_eq!(fs::read(root.join("index.html")).unwrap(), html);
		assert_eq!(fs::read(root.join("style.css")).unwrap(), css);
	}

    #[test]
    fn validates_existing_local_links() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::create_dir_all(root.join("about")).unwrap();
        fs::create_dir_all(root.join("img")).unwrap();
        fs::write(
            root.join("index.html"),
            r#"<a href="about/">About</a><img src="img/logo.png"><link href="style.css" rel="stylesheet">"#,
        )
        .unwrap();
        fs::write(root.join("about/index.html"), "about").unwrap();
        fs::write(root.join("img/logo.png"), "png").unwrap();
        fs::write(root.join("style.css"), "body { color: black; }").unwrap();

        let report = validate_local_links(root).unwrap();

        assert_eq!(report.checked, 3);
        assert!(report.missing.is_empty());
    }

    #[test]
    fn reports_missing_local_links_and_ignores_external_links() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(
            root.join("index.html"),
            r##"<a href="missing.html#topic">Missing</a><img src="https://example.com/logo.png"><a href="#top">Top</a>"##,
        )
        .unwrap();

        let report = validate_local_links(root).unwrap();

        assert_eq!(report.checked, 1);
        assert_eq!(report.missing.len(), 1);
        assert_eq!(report.missing[0].href, "missing.html#topic");
        assert_eq!(report.missing[0].target, root.join("missing.html"));
    }

    #[test]
    fn validates_css_url_references() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::create_dir_all(root.join("img")).unwrap();
        fs::write(
            root.join("style.css"),
            r#"body { background: URL("img/bg.png"); }"#,
        )
        .unwrap();

        let report = validate_local_links(root).unwrap();

        assert_eq!(report.checked, 1);
        assert_eq!(report.missing.len(), 1);
        assert_eq!(report.missing[0].href, "img/bg.png");

        fs::write(root.join("img/bg.png"), "png").unwrap();
        let report = validate_local_links(root).unwrap();
        assert_eq!(report.checked, 1);
        assert!(report.missing.is_empty());
    }

    #[test]
    fn validates_root_relative_and_percent_decoded_links() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("docs/page one.html"), "page").unwrap();
        fs::write(
            root.join("index.html"),
            r#"<a href="/docs/page%20one.html">Page</a>"#,
        )
        .unwrap();

        let report = validate_local_links(root).unwrap();

        assert_eq!(report.checked, 1);
        assert!(report.missing.is_empty());
    }

    #[test]
    fn validates_dropdown_srcset_meta_refresh_and_legacy_references() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::create_dir_all(root.join("pc/game")).unwrap();
        fs::create_dir_all(root.join("img")).unwrap();
        fs::create_dir_all(root.join("java")).unwrap();
        fs::write(root.join("pc/game/index.htm"), "game").unwrap();
        fs::write(root.join("about.html"), "about").unwrap();
        fs::write(root.join("img/small.png"), "small").unwrap();
        fs::write(root.join("img/large.png"), "large").unwrap();
        fs::write(root.join("movie.swf"), "movie").unwrap();
        fs::write(root.join("java/game.jar"), "jar").unwrap();
        fs::write(
            root.join("index.html"),
            r#"<select><option value="/pc/game/index.htm">Game</option><option value="Action">Action</option></select><img srcset="img/small.png 1x, img/large.png 2x"><meta http-equiv="refresh" content="0; url=about.html"><param value="movie.swf"><applet archive="java/game.jar"></applet>"#,
        )
        .unwrap();

        let report = validate_local_links(root).unwrap();

        assert_eq!(report.checked, 6);
        assert!(report.missing.is_empty(), "{:?}", report.missing);
        assert!(report.missing_image_sources.is_empty());
    }

    #[test]
    fn reports_images_without_sources() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(
            root.join("index.html"),
            r#"<img name="webgames" alt="Web games"><img src="ok.gif">"#,
        )
        .unwrap();
        fs::write(root.join("ok.gif"), "gif").unwrap();

        let report = validate_local_links(root).unwrap();

        assert_eq!(report.checked, 1);
        assert!(report.missing.is_empty());
        assert_eq!(report.missing_image_sources.len(), 1);
        assert_eq!(
            report.missing_image_sources[0].source,
            root.join("index.html")
        );
        assert!(
            report.missing_image_sources[0]
                .descriptor
                .contains(r#"name="webgames""#)
        );
    }

    #[test]
    fn validates_javascript_event_image_references() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(
            root.join("index.html"),
            r#"<a onmouseover="swap('button', 'images/button_on.gif')">Button</a>"#,
        )
        .unwrap();

        let report = validate_local_links(root).unwrap();

        assert_eq!(report.checked, 1);
        assert_eq!(report.missing.len(), 1);
        assert_eq!(report.missing[0].href, "images/button_on.gif");
    }

    #[test]
    fn validates_script_string_references_without_treating_text_as_links() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::create_dir_all(root.join("images")).unwrap();
        fs::write(root.join("images/button.gif"), "gif").unwrap();
        fs::write(
            root.join("index.html"),
            r#"<script>var ok = "images/button.gif"; var text = "SmallRockets.com";</script>"#,
        )
        .unwrap();

        let report = validate_local_links(root).unwrap();

        assert_eq!(report.checked, 1);
        assert!(report.missing.is_empty());
    }

    #[test]
    fn ignores_javascript_dynamic_action_paths_without_static_extensions() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(
            root.join("index.html"),
            r#"<script>location.href = "/cgi-bin/login2.cgi?action=signin";</script>"#,
        )
        .unwrap();

        let report = validate_local_links(root).unwrap();

        assert_eq!(report.checked, 0);
        assert!(report.missing.is_empty());
    }

    /// Malformed external `http://` links with spaces, empty-variable CSS directory
    /// `url(templates/subSilver/images/)` references, and GET jumpbox `<form action="viewforum.php">`
    /// actions must not be reported as missing local files.
    #[test]
    fn ignores_malformed_external_urls_directory_css_urls_and_jumpbox_form_actions() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::create_dir_all(root.join("forums/templates/subSilver/images")).unwrap();
        fs::write(
            root.join("forums/viewtopic.html"),
            r#"<style>th { background-image: url(templates/subSilver/images/); }</style>
               <a href="http://online-schools.usabestlink.info - Online Schools">Spam signature</a>
               <form method="get" name="jumpbox" action="viewforum.php"><select name="f"><option value="1">General</option></select></form>
               <form method="get" name="jumpbox2" action="./viewforum.php?sid=abcdef"></form>"#,
        )
        .unwrap();

        let report = validate_local_links(root).unwrap();

        assert_eq!(report.checked, 0);
        assert!(report.missing.is_empty(), "{:?}", report.missing);
    }
}
