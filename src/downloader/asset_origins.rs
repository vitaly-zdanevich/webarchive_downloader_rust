//! Recover original URLs from capture evidence before considering a local CSS substitution.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use url::Url;

use super::{has_non_empty_file, unambiguous_file_source};
use crate::pathmap::{
    SiteMapper, is_css_mimetype, is_generated_filename, strip_volatile_query_params,
};
use crate::recovery::RecoveryState;

/// Only the primary www/bare pair shares an output host. Keep the original
/// escaped path to avoid grouping different URLs that sanitize to the same name.
type Stylesheet = (String, String);

/// A version hint must be the only parameter. An empty version can corroborate
/// another capture, but cannot identify the requested release on its own.
fn stylesheet(mapper: &SiteMapper, original: &str, requested: bool) -> Option<Stylesheet> {
    let url = Url::parse(original).ok()?;
    let host = url.host_str()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !url.path().to_ascii_lowercase().ends_with(".css")
    {
        return None;
    }
    match url.query() {
        None if !requested => {}
        Some(query) => {
            let (key, value) = query.split_once('=')?;
            if !matches!(key.to_ascii_lowercase().as_str(), "v" | "ver" | "version") {
                return None;
            }
            if requested || !value.is_empty() {
                let version = value
                    .strip_suffix(|c: char| c.is_ascii_alphabetic())
                    .unwrap_or(value);
                if version
                    .split('.')
                    .any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()))
                {
                    return None;
                }
            }
        }
        _ => return None,
    }
    let host = if mapper.is_primary_host(host) {
        &mapper.primary_hosts()[0]
    } else {
        host
    };
    Some((host.to_owned(), url.path().to_owned()))
}

/// Keeps the reverse lookup bounded by the number of unresolved generated paths.
#[derive(Default)]
pub(super) struct AssetOrigins {
    originals: HashMap<PathBuf, BTreeSet<String>>,
    variants: HashMap<Stylesheet, Vec<(PathBuf, String)>>,
}

impl AssetOrigins {
    /// Index the journal once, including the original references on saved pages.
    pub(super) fn new(mapper: &SiteMapper, state: &RecoveryState, targets: &[PathBuf]) -> Self {
        let mut index = Self::default();
        let wanted: HashSet<_> = targets
            .iter()
            .filter(|p| is_generated_filename(p))
            .collect();
        if wanted.is_empty() {
            return index;
        }
        let mut raw = HashSet::new();
        state.visit_saved(|event| {
            if wanted.contains(&event.local_path)
                && mapper
                    .local_path_for_url(&event.record.original, &event.record.mimetype)
                    .ok()
                    .as_ref()
                    == Some(&event.local_path)
            {
                index
                    .originals
                    .entry(event.local_path.clone())
                    .or_default()
                    .insert(strip_volatile_query_params(&event.record.original));
            }
            raw.extend(
                event
                    .references
                    .iter()
                    .filter(|url| {
                        url.contains('?') || url.contains("__q_") || url.contains("wayback-script-")
                    })
                    .cloned(),
            );
            let record = &event.record;
            if event.outcome == "downloaded"
                && is_css_mimetype(&record.mimetype)
                && let Some(key) = stylesheet(mapper, &record.original, false)
                && mapper
                    .local_path_for_url(&record.original, &record.mimetype)
                    .ok()
                    .as_ref()
                    == Some(&event.local_path)
            {
                index
                    .variants
                    .entry(key)
                    .or_default()
                    .push((event.local_path.clone(), record.digest.clone()));
            }
        });
        for original in raw {
            let original = strip_volatile_query_params(&original);
            if let Ok(path) = mapper.local_path_for_url(&original, "application/octet-stream")
                && wanted.contains(&path)
            {
                index.originals.entry(path).or_default().insert(original);
            }
        }
        index
    }

    /// Prefer recorded URLs. The mapper declines to guess missing query strings.
    pub(super) fn candidates(&self, mapper: &SiteMapper, target: &Path) -> Vec<String> {
        self.originals
            .get(target)
            .map(|urls| urls.iter().cloned().collect())
            .unwrap_or_else(|| mapper.original_url_candidates_for_local_path(target))
    }

    /// Called only after an exact lookup found no capture. Require two independent
    /// saved paths, consistent CDX digests and identical published bytes. Never use
    /// an earlier alias as evidence for the next substitution.
    pub(super) async fn css_source(
        &self,
        root: &Path,
        mapper: &SiteMapper,
        target: &Path,
        max_bytes: u64,
    ) -> Result<Option<PathBuf>> {
        let Some(urls) = self.originals.get(target) else {
            return Ok(None);
        };
        let Some(key) = urls.first().and_then(|url| stylesheet(mapper, url, true)) else {
            return Ok(None);
        };
        if urls
            .iter()
            .any(|url| stylesheet(mapper, url, true).as_ref() != Some(&key))
        {
            return Ok(None);
        }
        let Some(variants) = self.variants.get(&key) else {
            return Ok(None);
        };
        let mut digest = None;
        let mut sources = Vec::new();
        for (path, hash) in variants {
            if !hash.is_empty()
                && hash != "-"
                && digest.replace(hash).is_some_and(|old| old != hash)
            {
                return Ok(None);
            }
            let source = root.join(path);
            if !has_non_empty_file(&source).await?
                || tokio::fs::metadata(&source).await?.len() > max_bytes
            {
                return Ok(None);
            }
            sources.push(source);
        }
        if sources.len() < 2 {
            return Ok(None);
        }
        sources.sort();
        unambiguous_file_source(&sources).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only isolated cache versions are candidates, never other query selectors.
    #[test]
    fn separates_versions_from_resource_selectors_and_other_hosts() {
        let mapper = SiteMapper::new("example.org").unwrap();
        let key = stylesheet(&mapper, "http://www.example.org/book.css", false).unwrap();
        for query in ["v=12", "ver=2023.4", "version=0.1.6a"] {
            assert_eq!(
                stylesheet(
                    &mapper,
                    &format!("https://example.org/book.css?{query}"),
                    true
                )
                .as_ref(),
                Some(&key)
            );
        }
        for suffix in [
            "book.css",
            "book.css?v=",
            "book.css?v=2&lang=fr",
            "book.css?v=red",
            "book.css?theme=2",
            "book.css?v=2.4.5&v=2",
            "book.js?v=2",
            "book.css?v=..",
        ] {
            assert!(
                stylesheet(&mapper, &format!("https://example.org/{suffix}"), true).is_none(),
                "{suffix}"
            );
        }
        assert_ne!(
            stylesheet(&mapper, "http://media.example.org/book.css?v=5", true),
            Some(key)
        );
    }

    /// Matching CDX hashes cannot justify different published files. This can
    /// happen when rewriting a relative reference against a different capture.
    #[tokio::test]
    async fn checks_bytes_count_and_limit_even_for_matching_digests() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mapper = SiteMapper::new("test.example").unwrap();
        let original = "https://test.example/app.css?v=9";
        let target = mapper.local_path_for_url(original, "text/css").unwrap();
        let key = stylesheet(&mapper, original, true).unwrap();
        let mut index = AssetOrigins::default();
        index
            .originals
            .entry(target.clone())
            .or_default()
            .insert(original.to_owned());
        let first = PathBuf::from("app.css");
        let second = mapper
            .local_path_for_url("https://test.example/app.css?v=4", "text/css")
            .unwrap();
        std::fs::write(root.join(&first), "a{}").unwrap();
        index
            .variants
            .entry(key.clone())
            .or_default()
            .push((first.clone(), "SAME".into()));
        assert!(
            index
                .css_source(root, &mapper, &target, 1024)
                .await
                .unwrap()
                .is_none()
        );
        index
            .variants
            .entry(key)
            .or_default()
            .push((second.clone(), "SAME".into()));
        std::fs::write(root.join(&second), "b{}").unwrap();
        assert!(
            index
                .css_source(root, &mapper, &target, 1024)
                .await
                .unwrap()
                .is_none()
        );
        std::fs::write(root.join(&second), "a{}").unwrap();
        assert!(
            index
                .css_source(root, &mapper, &target, 2)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            index.css_source(root, &mapper, &target, 3).await.unwrap(),
            Some(root.join(first))
        );
    }
}
