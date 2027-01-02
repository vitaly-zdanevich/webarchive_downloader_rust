//! Revisit transiently empty image lookups without doubling the CDX traffic of a gallery.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use url::Url;

use super::{CancellationFlag, EmptyLookup, FallbackOptions};
use crate::cdx::{
    CdxQuery, CdxRetryPolicy, MatchType, fetch_all_records_with_policy, is_cdx_connectivity_error,
};
use crate::pathmap::SiteMapper;
use crate::wayback_client::WaybackClient;

/// Limit additional related-site discovery to raster assets, excluding page navigation.
pub(super) fn image_url(reference: &str) -> bool {
    Url::parse(reference).is_ok_and(|url| raster_path(Path::new(url.path())))
}

/// Limit both image lookup and direct gallery navigation to raster images.
pub(super) fn raster_path(path: &Path) -> bool {
    path.extension().and_then(|s| s.to_str()).is_some_and(|s| {
        matches!(
            s.to_ascii_lowercase().as_str(),
            "jpg" | "jpeg" | "jpe" | "jxl" | "gif" | "png" | "webp" | "avif" | "bmp"
        )
    })
}

/// Never broaden an unrelated host, a site root or a query-bearing resource into
/// a prefix crawl. An individual retry follows the original exact lookup rules.
fn album_directory(mapper: &SiteMapper, lookup: &EmptyLookup) -> Option<Url> {
    let url = Url::parse(&lookup.reference).ok()?;
    if !image_url(&lookup.reference)
        || lookup.cache_keys.len() != 1
        || !mapper.is_related_host(url.host_str()?)
        || url.query().is_some()
        || url.fragment().is_some()
        || url.as_str() != lookup.reference
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let directory = url.join(".").ok()?;
    (directory.path() != "/").then_some(directory)
}

/// A complete directory response can answer many exact lookups. Accept only
/// requested URLs, preserving case, query, port and host. Fall back to individual
/// retries if the directory is unexpectedly large or the lookup is inconclusive.
async fn album_records(
    client: &WaybackClient,
    archive: &Url,
    fallback: &FallbackOptions,
    directory: &Url,
    lookups: &[EmptyLookup],
) -> Result<bool> {
    const MAX_RECORDS: usize = 50_000;
    let mut query = CdxQuery::new(
        directory.to_string(),
        MatchType::Prefix,
        fallback.strategy,
        archive.clone(),
    );
    query.include_redirects = true;
    query.from.clone_from(&fallback.from);
    query.to.clone_from(&fallback.to);
    query.limit = Some(MAX_RECORDS);
    let records =
        match fetch_all_records_with_policy(client, &query, CdxRetryPolicy::recovery()).await {
            Ok(records) if records.len() < MAX_RECORDS => records,
            Ok(_) => return Ok(false),
            Err(error) if is_cdx_connectivity_error(&error) => return Err(error),
            Err(error) => {
                eprintln!(
                    "image directory lookup failed for {directory}, retrying exact URLs: {error:#}"
                );
                return Ok(false);
            }
        };
    let mut requested: HashMap<_, _> = lookups
        .iter()
        .map(|lookup| {
            (
                lookup.reference.as_str(),
                (&lookup.cache_keys[0], Vec::new()),
            )
        })
        .collect();
    for record in records {
        if let Ok(url) = Url::parse(&record.original)
            && let Some((_, matches)) = requested.get_mut(url.as_str())
        {
            matches.push(record);
        }
    }
    for (key, matches) in requested.into_values() {
        if !matches.is_empty()
            && fallback
                .recovery
                .lookup(key)
                .is_some_and(|rows| rows.is_empty())
        {
            fallback.recovery.remember_lookup(key.clone(), matches);
        }
    }
    Ok(true)
}

/// Feed results through the ordinary linked resolver, including redirect handling,
/// date selection, size limits, payload checks and reference remapping.
pub(super) async fn reopen(
    client: &WaybackClient,
    archive: &Url,
    mapper: &SiteMapper,
    fallback: &FallbackOptions,
    cancellation: &CancellationFlag,
    ready: Vec<EmptyLookup>,
) -> Result<HashSet<String>> {
    let mut groups = BTreeMap::<Option<Url>, Vec<_>>::new();
    for lookup in ready {
        groups
            .entry(album_directory(mapper, &lookup))
            .or_default()
            .push(lookup);
    }
    let mut references = HashSet::new();
    for (directory, group) in groups {
        if cancellation.is_cancelled() {
            break;
        }
        let batched = if let Some(directory) = directory
            && group.len() > 1
        {
            println!("rechecking {} image URLs under {directory}", group.len());
            album_records(client, archive, fallback, &directory, &group).await?
        } else {
            false
        };
        for lookup in group {
            if !batched {
                for key in lookup.cache_keys {
                    fallback.recovery.forget_empty_lookup(&key);
                }
            }
            references.insert(lookup.reference);
        }
    }
    Ok(references)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cdx::SnapshotStrategy;
    use crate::downloader::{build_client, query_extra_download_candidates, recovery_key};
    use crate::recovery::RecoveryState;
    use std::sync::Arc;
    use std::time::Duration;
    use wiremock::matchers::{path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Keep query selectors and third-party resources in their exact original scope.
    #[test]
    fn only_related_non_root_image_directories_can_be_batched() {
        let mapper = SiteMapper::new("example.com").unwrap();
        for reference in [
            "https://other.test/album/pic.jpg",
            "https://example.com/pic.jpg",
            "https://example.com/album/pic.jpg?id=4",
            "https://example.com/album/page.html",
        ] {
            let lookup = EmptyLookup {
                reference: reference.to_string(),
                cache_keys: vec!["key".into()],
            };
            assert_eq!(album_directory(&mapper, &lookup), None, "{reference}");
        }
        assert!(image_url(
            "https://images.example.com/subfolder/PHOTO.JPEG?id=123"
        ));
        assert!(!image_url("https://example.com/view.php?file=image.png"));
    }

    /// The broader search must preserve date scope and must never import a
    /// neighbouring album, a query variant or a new URL that was never requested.
    #[tokio::test]
    async fn one_directory_retry_recovers_only_the_requested_photos() {
        let server = MockServer::start().await;
        let archive = Url::parse(&server.uri()).unwrap();
        let directory = "http://static.example.com/album/";
        let records = format!(
            "20180101000000 {directory}frame.jpg image/jpeg 200 - 150\n\
             20180201000000 http://static.example.com:80/album/frame.jpg image/jpeg 200 - 200\n\
             20180301000000 {directory}frame.jpg?other image/jpeg 200 - 1\n\
             20180401000000 {directory}FRAME.jpg image/jpeg 200 - 1\n\
             20180501000000 {directory}other.jpg image/jpeg 200 - 1\n\
             20180601000000 {directory}big.jpg image/jpeg 200 - 9000\n\
             20180701000000 http://elsewhere.example.com/album/absent.jpg image/jpeg 200 - 1\n"
        );
        Mock::given(path("/cdx/search/cdx"))
            .and(query_param("url", directory))
            .and(query_param("matchType", "prefix"))
            .and(query_param("from", "2018"))
            .and(query_param("to", "2019"))
            .respond_with(ResponseTemplate::new(200).set_body_string(records))
            .expect(1)
            .mount(&server)
            .await;
        let client = build_client("gallery-test", Duration::from_secs(5), Vec::new()).unwrap();
        let mapper = SiteMapper::new("example.com").unwrap();
        let fallback = FallbackOptions {
            from: Some("2018".into()),
            to: Some("2019".into()),
            strategy: SnapshotStrategy::Latest,
            recovery: Arc::new(RecoveryState::default()),
            originals_by_path: HashMap::new(),
            candidates_by_path: HashMap::new(),
        };
        let mut pending = Vec::new();
        for name in ["frame.jpg", "big.jpg", "absent.jpg"] {
            let reference = format!("{directory}{name}");
            let mut query = CdxQuery::new(
                reference.clone(),
                MatchType::Exact,
                fallback.strategy,
                archive.clone(),
            );
            query.from.clone_from(&fallback.from);
            query.to.clone_from(&fallback.to);
            query.include_redirects = true;
            let key = recovery_key(&query).unwrap();
            fallback.recovery.remember_lookup(key.clone(), vec![]);
            pending.push(EmptyLookup {
                reference,
                cache_keys: vec![key],
            });
        }
        let urls = reopen(
            &client,
            &archive,
            &mapper,
            &fallback,
            &CancellationFlag::new(),
            pending,
        )
        .await
        .unwrap();
        assert_eq!(urls.len(), 3);
        for url in urls {
            let (found, _, _) =
                query_extra_download_candidates(&client, &archive, &fallback, &url, 256, true)
                    .await
                    .unwrap();
            if url.ends_with("/frame.jpg") {
                assert_eq!(found.unwrap().timestamp, "20180201000000");
            } else {
                assert!(found.is_none(), "{url}");
            }
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}
