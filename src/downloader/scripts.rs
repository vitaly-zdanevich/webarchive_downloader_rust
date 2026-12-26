//! Publishes static scripts with URLs relative to the HTML documents that execute them.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use lol_html::{RewriteStrSettings, element, rewrite_str};
use ring::digest::{Context as Digest, SHA256};
use tokio::fs;
use url::Url;

use super::{TrackedJsFile, write_bytes_atomic};
use crate::html_attrs::{decoded_attribute, set_decoded_attribute};
use crate::link_validation::resolve_local_reference;
use crate::pathmap::{SiteMapper, relative_link};
use crate::rewrite::{RewriteContext, rewrite_standalone_javascript};
use crate::text_encoding::{TextDocumentKind, decode_text, utf8_bytes};

/// Hashes length-delimited inputs so generated names are stable across machines and runs.
fn fingerprint(parts: &[&[u8]]) -> String {
	let mut digest = Digest::new(&SHA256);
	for part in parts {
		digest.update(&(part.len() as u64).to_be_bytes());
		digest.update(part);
	}
	data_encoding::HEXLOWER.encode(digest.finish().as_ref())
}

/// Associates the archived payload with the exact published bytes. Local edits invalidate the lookup.
fn source_path(root: &Path, script: &Path, published: &[u8]) -> PathBuf {
	let key = fingerprint(&[
		relative_link(Path::new("index.html"), script).as_bytes(),
		published,
	]);
	root.join(".wayback-state/script-sources").join(key)
}

/// Recognizes a generated sibling only when its name matches the identity of an archived script.
pub(super) fn is_variant_of(path: &Path, script: &Path) -> bool {
	path.parent() == script.parent()
		&& path
			.file_name()
			.and_then(|name| name.to_str())
			.is_some_and(|name| name.starts_with(&variant_prefix(script)) && name.ends_with(".js"))
}

/// A path-specific prefix distinguishes editions even when two scripts share a directory.
fn variant_prefix(script: &Path) -> String {
	format!(
		"wayback-script-{}-",
		fingerprint(&[relative_link(Path::new("index.html"), script).as_bytes()])
	)
}

/// Reads the original payload for discovery and rendering, including its original encoding.
pub(super) async fn archived_bytes<'a>(
	root: &Path,
	script: &TrackedJsFile,
	bytes: &'a [u8],
) -> Result<(Cow<'a, [u8]>, bool)> {
	if !script.written_in_this_run {
		let captured = source_path(root, &script.local_path, bytes);
		for (path, original_known) in [
			(captured.clone(), true),
			(captured.with_extension("local"), false),
		] {
			match fs::read(path).await {
				Ok(source) => return Ok((Cow::Owned(source), original_known)),
				Err(error) if error.kind() == ErrorKind::NotFound => {}
				Err(error) => return Err(error.into()),
			}
		}
	}
	Ok((Cow::Borrowed(bytes), script.written_in_this_run))
}

/// The original script and its contextual copies reside in the same directory.
struct ScriptChoice {
	original: PathBuf,
	variant_prefix: String,
	selected: PathBuf,
	trusted_hashes: Arc<Vec<[String; 3]>>,
}

/// Computes the hashes browsers support for a script's Subresource Integrity attribute.
fn integrity_hashes(bytes: &[u8]) -> [String; 3] {
	use ring::digest::{SHA384, SHA512, digest};
	[
		("sha256", &SHA256),
		("sha384", &SHA384),
		("sha512", &SHA512),
	]
	.map(|(name, algorithm)| {
		format!(
			"{name}-{}",
			data_encoding::BASE64.encode(digest(algorithm, bytes).as_ref())
		)
	})
}

/// Updates only integrity tokens that matched the archived or previously published script.
fn rewritten_integrity(
	metadata: &str,
	accepted: &[[String; 3]],
	output: &[String; 3],
) -> Option<String> {
	let mut changed = false;
	let tokens: Vec<_> = metadata
		.split_ascii_whitespace()
		.map(|token| {
			let (hash, options) = token.split_at(token.find('?').unwrap_or(token.len()));
			let Some((algorithm, encoded)) = hash.split_once('-') else {
				return token.to_owned();
			};
			let normalized = format!(
				"{algorithm}-{}",
				encoded
					.trim_end_matches('=')
					.replace('-', "+")
					.replace('_', "/")
			);
			let verified = accepted.iter().find_map(|hashes| {
				hashes
					.iter()
					.position(|value| value.trim_end_matches('=') == normalized)
			});
			match verified {
				Some(index) if normalized != output[index].trim_end_matches('=') => {
					changed = true;
					format!("{}{options}", output[index])
				}
				_ => token.to_owned(),
			}
		})
		.collect();
	changed.then(|| tokens.join(" "))
}

/// Builds one edition per distinct rendering and switches script elements only after publication.
pub(super) async fn rewrite_standalone_scripts(
	root: &Path,
	mapper: &SiteMapper,
	known_paths: &HashMap<String, PathBuf>,
	scripts: &[TrackedJsFile],
	referrers: &HashMap<String, Vec<(PathBuf, Url)>>,
	public_view: bool,
) -> Result<usize> {
	let mut pages: BTreeMap<PathBuf, Vec<ScriptChoice>> = BTreeMap::new();
	let mut paging_loaders = HashSet::new();
	let mut visited = HashSet::new();
	let reserved: HashSet<&Path> = known_paths.values().map(PathBuf::as_path).collect();
	let mut loaders_by_path: HashMap<&Path, Vec<(PathBuf, Url)>> = HashMap::new();
	for (original, loaders) in referrers {
		if let Ok(url) = Url::parse(original)
			&& let Some(path) = mapper.known_path_for_url(&url, known_paths)
		{
			loaders_by_path
				.entry(path)
				.or_default()
				.extend(loaders.iter().cloned());
		}
	}
	let mut changed = 0;
	for script in scripts {
		if !visited.insert(&script.local_path) {
			continue;
		}
		let mut contexts = loaders_by_path
			.remove(script.local_path.as_path())
			.unwrap_or_default();
		if let Some(loaders) = referrers.get(&script.canonical_key) {
			contexts.extend(loaders.iter().cloned());
		}
		contexts.sort();
		contexts.dedup();
		let orphan = contexts.is_empty();
		if orphan {
			if !script.written_in_this_run {
				continue;
			}
			contexts.push((script.local_path.clone(), script.original_url.clone()));
		}

		let path = root.join(&script.local_path);
		let published = fs::read(&path).await?;
		let (raw, original_known) = archived_bytes(root, script, &published).await?;
		let source = match decode_text(
			&raw,
			script.content_type.as_deref(),
			TextDocumentKind::JavaScript,
		) {
			Ok(source) => source,
			Err(_) if !script.written_in_this_run => continue,
			Err(error) => {
				return Err(error)
					.with_context(|| format!("failed to read script source {}", path.display()));
			}
		};
		let script_context = RewriteContext::new_with_mapper(
			script.original_url.as_str(),
			script.local_path.clone(),
			known_paths,
			mapper,
		)?;
		let literals = crate::javascript::strings(&source);
		let reads_click_query = super::paging::reads_click_query(&source, &literals);
		// Embedded HTML can link to the current document's query. Keep its full base in that case.
		let has_markup = literals
			.iter()
			.any(|literal| literal.value.contains('<') && literal.value.contains('>'));
		let mut groups: BTreeMap<_, Vec<PathBuf>> = BTreeMap::new();
		for (page, base) in contexts {
			let base = if has_markup { base } else { base.join(".")? };
			groups
				.entry((page.parent().unwrap_or(Path::new("")).to_owned(), base))
				.or_default()
				.push(page);
		}
		let prefix = variant_prefix(&script.local_path);
		let mut accepted = vec![integrity_hashes(&raw)];
		if raw.as_ref() != published {
			accepted.push(integrity_hashes(&published));
		}
		let trusted_hashes = Arc::new(accepted);
		let mut canonical = None;
		let mut editions = HashMap::new();
		for ((_, base), loaders) in groups {
			let mut context = RewriteContext::new_with_mapper(
				base.as_str(),
				loaders[0].clone(),
				known_paths,
				mapper,
			)?;
			if !original_known {
				context = context.with_root_relative_only();
			}
			let rendered =
				rewrite_standalone_javascript(&source, &literals, &context, &script_context);
			// Clean each localized edition before computing its published integrity hashes.
			let rendered = if public_view {
				crate::javascript::clean_network_calls(&rendered)
			} else { rendered };
			let selected = if let Some(first) = &canonical {
				if first == &rendered {
					script.local_path.clone()
				} else if let Some(edition) = editions.get(&rendered) {
					PathBuf::clone(edition)
				} else {
					let edition = publish_variant(
						root,
						&script.local_path,
						&prefix,
						&utf8_bytes(rendered.clone()),
						&reserved,
					)?;
					editions.insert(rendered, edition.clone());
					edition
				}
			} else {
				canonical = Some(rendered);
				script.local_path.clone()
			};
			if !orphan {
				for page in loaders {
					if reads_click_query {
						paging_loaders.insert(page.clone());
					}
					pages.entry(page).or_default().push(ScriptChoice {
						original: script.local_path.clone(),
						variant_prefix: prefix.clone(),
						selected: selected.clone(),
						trusted_hashes: Arc::clone(&trusted_hashes),
					});
				}
			}
		}
		let rendered = canonical.expect("each script has a resolution context");
		let current = if raw.as_ref() == published {
			Cow::Borrowed(source.as_ref())
		} else {
			decode_text(
				&published,
				Some("text/javascript; charset=utf-8"),
				TextDocumentKind::JavaScript,
			)?
		};
		let different = rendered != current;
		let bytes = if different {
			Cow::Owned(utf8_bytes(rendered))
		} else {
			Cow::Borrowed(published.as_slice())
		};
		if script.written_in_this_run || different {
			let mut cache = source_path(root, &script.local_path, &bytes);
			if !original_known {
				cache.set_extension("local");
			}
			write_bytes_atomic(&cache, &raw).await?;
		}
		if different {
			write_bytes_atomic(&path, &bytes).await?;
			changed += 1;
		}
	}
	let mut hashes_by_path = HashMap::new();
	let numbered_pages = (!paging_loaders.is_empty()).then(|| super::paging::pages(root, mapper, known_paths));
	for (page, choices) in pages {
		let path = root.join(&page);
		let bytes = fs::read(&path).await?;
		let Ok(html) = std::str::from_utf8(&bytes) else { continue };
		let mut updated = None;
		if choices
			.iter()
			.any(|choice| choice.selected != choice.original)
			|| html.contains("wayback-script-")
			|| html
				.as_bytes()
				.windows(9)
				.any(|word| word.eq_ignore_ascii_case(b"integrity"))
		{
			updated = select_script_sources(root, html, &page, &choices, &reserved, &mut hashes_by_path)?;
		}
		if let Some(numbered) = &numbered_pages
			&& paging_loaders.contains(&page)
			&& let Some(guarded) = super::paging::guard(updated.as_deref().unwrap_or(html), &page, numbered)?
		{
			updated = Some(guarded);
		}
		if let Some(updated) = updated {
			write_bytes_atomic(&path, updated.as_bytes()).await?;
		}
	}
	Ok(changed)
}

/// Publishes a complete copy without overwriting an archived file or another writer.
fn publish_variant(
	root: &Path,
	script: &Path,
	prefix: &str,
	bytes: &[u8],
	reserved: &HashSet<&Path>,
) -> Result<PathBuf> {
	let digest = fingerprint(&[bytes]);
	let dir = script.parent().unwrap_or(Path::new(""));
	for suffix in 0u64.. {
		let suffix = if suffix == 0 {
			String::new()
		} else {
			format!("-{suffix}")
		};
		let relative = dir.join(format!("{prefix}{digest}{suffix}.js"));
		if reserved.contains(relative.as_path()) {
			continue;
		}
		let dest = root.join(&relative);
		match std::fs::symlink_metadata(&dest) {
			Ok(metadata) if metadata.is_file() && std::fs::read(&dest)? == bytes => {
				return Ok(relative);
			}
			Ok(_) => continue,
			Err(error) if error.kind() == ErrorKind::NotFound => {}
			Err(error) => return Err(error.into()),
		}
		let mut temp = tempfile::NamedTempFile::new_in(root.join(dir))?;
		temp.as_file()
			.set_permissions(std::fs::metadata(root.join(script))?.permissions())?;
		temp.write_all(bytes)?;
		match temp.persist_noclobber(&dest) {
			Ok(_) => return Ok(relative),
			Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
				if std::fs::symlink_metadata(&dest)?.is_file() && std::fs::read(&dest)? == bytes {
					return Ok(relative);
				}
			}
			Err(error) => return Err(error.error.into()),
		}
	}
	unreachable!()
}

/// Edits only executable script source attributes that name a known script or one of its editions.
fn select_script_sources(
	output: &Path,
	html: &str,
	page: &Path,
	choices: &[ScriptChoice],
	reserved: &HashSet<&Path>,
	hashes_by_path: &mut HashMap<PathBuf, [String; 3]>,
) -> Result<Option<String>> {
	let root = Path::new("/");
	let from = root.join(page);
	let mut changed = false;
	let mut has_base = false;
	let updated = rewrite_str(
		html,
		RewriteStrSettings {
			element_content_handlers: vec![
				element!("base[href]", |_| {
					has_base = true;
					Ok(())
				}),
				element!("script[src]", |element| {
					if !crate::javascript::is_javascript_element(element) {
						return Ok(());
					}
					let Some(src) = decoded_attribute(element, "src") else {
						return Ok(());
					};
					let Some(target) = resolve_local_reference(root, &from, &src) else {
						return Ok(());
					};
					let Ok(target) = target.strip_prefix(root) else {
						return Ok(());
					};
					let Some(choice) = choices.iter().find(|choice| {
						target == choice.original
							|| (!reserved.contains(target)
								&& target.parent() == choice.original.parent()
								&& target
									.file_name()
									.and_then(|name| name.to_str())
									.is_some_and(|name| name.starts_with(&choice.variant_prefix)))
					}) else {
						return Ok(());
					};
					if let Some(metadata) = decoded_attribute(element, "integrity") {
						let mut accepted = if target == choice.original {
							choice.trusted_hashes.as_ref().clone()
						} else {
							vec![choice.trusted_hashes[0].clone()]
						};
						if target != choice.original
							&& target != choice.selected
							&& output.join(target).is_file()
						{
							accepted.push(integrity_hashes(&std::fs::read(output.join(target))?));
						}
						let hashes = match hashes_by_path.entry(choice.selected.clone()) {
							std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
							std::collections::hash_map::Entry::Vacant(entry) => entry.insert(
								integrity_hashes(&std::fs::read(output.join(&choice.selected))?),
							),
						};
						if let Some(integrity) = rewritten_integrity(&metadata, &accepted, hashes) {
							set_decoded_attribute(element, "integrity", &integrity)?;
							changed = true;
						}
					}
					if target != choice.selected {
						let mut href = relative_link(page, &choice.selected);
						if let Some((_, fragment)) = src.split_once('#') {
							href.push('#');
							href.push_str(fragment);
						}
						set_decoded_attribute(element, "src", &href)?;
						changed = true;
					}
					Ok(())
				}),
			],
			..RewriteStrSettings::default()
		},
	)
	.with_context(|| format!("failed to select script sources for {}", page.display()))?;
	Ok((changed && !has_base).then_some(updated))
}
