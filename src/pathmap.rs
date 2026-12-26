use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use url::{Url, form_urlencoded};

use crate::cdx::CdxRecord;

#[derive(Clone, Debug)]
pub struct SiteMapper {
    root_host: String,
    primary_hosts: Vec<String>,
}

impl SiteMapper {
    pub fn new(input: &str) -> Result<Self> {
        let url = parse_user_url(input)?;
        let host = normalize_host(url.host_str().context("target URL must contain a host")?);

        let mut primary_hosts = vec![host.clone()];
        if let Some(stripped) = host.strip_prefix("www.") {
            primary_hosts.push(stripped.to_owned());
        } else {
            primary_hosts.push(format!("www.{host}"));
        }
        primary_hosts.sort();
        primary_hosts.dedup();

        Ok(Self {
            root_host: host,
            primary_hosts,
        })
    }

    pub fn cdx_target(&self) -> &str {
        &self.root_host
    }

    pub fn primary_hosts(&self) -> &[String] {
        &self.primary_hosts
    }

    pub fn is_primary_host(&self, host: &str) -> bool {
        let host = normalize_host(host);
        self.primary_hosts
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(&host))
    }

    pub fn is_related_host(&self, host: &str) -> bool {
        let host = normalize_host(host);
        if self.is_primary_host(&host) {
            return true;
        }

        let base = self
            .root_host
            .strip_prefix("www.")
            .unwrap_or(&self.root_host);
        host.ends_with(&format!(".{base}"))
    }

    pub fn local_path_for_url(&self, original: &str, mimetype: &str) -> Result<PathBuf> {
        let url =
            Url::parse(original).with_context(|| format!("invalid archived URL: {original}"))?;
        let host = normalize_host(url.host_str().unwrap_or("unknown-host"));

        let mut path = PathBuf::new();
        if !self.is_primary_host(&host) {
            path.push("_hosts");
            path.push(sanitize_segment(&host));
        }

        let path_segments = url
            .path_segments()
            .map(|segments| segments.collect::<Vec<_>>())
            .unwrap_or_default();

        let mut sanitized_segments = path_segments
            .into_iter()
            .filter(|segment| !segment.is_empty())
            .map(sanitize_url_path_segment)
            .filter(|segment| !segment.is_empty())
            .collect::<Vec<_>>();

        let should_be_html = is_html_mimetype(mimetype);
        let original_path = url.path();
        let needs_index_file = sanitized_segments.is_empty()
            || original_path.ends_with('/')
            || (should_be_html && extension_of(sanitized_segments.last().unwrap()).is_none());
        if needs_index_file {
            // Directory-shaped feeds and assets must retain their actual type on static hosts.
            let extension = extension_for_mimetype(mimetype).unwrap_or("html");
            sanitized_segments.push(format!("index.{extension}"));
        } else if let Some(last_segment) = sanitized_segments.last_mut() {
            let current_extension = extension_of(last_segment).map(str::to_owned);
            if should_be_html && !current_extension.as_deref().is_some_and(is_html_extension) {
                last_segment.push_str(".html");
            } else if let Some(extension) = extension_for_mimetype(mimetype)
                && should_append_mimetype_extension(current_extension.as_deref(), extension)
            {
                last_segment.push('.');
                last_segment.push_str(extension);
            }
        }

        for segment in sanitized_segments {
            path.push(segment);
        }

        if let Some(query) = canonical_query_without_volatile_params(&url) {
            append_query_hash(&mut path, &query);
        }

        Ok(path)
    }

    pub fn records_to_paths(&self, records: &[CdxRecord]) -> Result<HashMap<String, PathBuf>> {
        let mut paths = HashMap::with_capacity(records.len());
        for record in records {
            let key = normalize_lookup_url(&record.original);
            if !paths.contains_key(&key) {
                let local_path = self.local_path_for_url(&record.original, &record.mimetype)?;
                paths.insert(key, local_path);
            }
        }
        Ok(paths)
    }

	/// Finds an exact capture path before considering equivalent output hosts/schemes
	/// and standard directory-index fallbacks (e.g. `/dir/index.php` -> `/dir/`).
	///
	/// Only default-port HTTP(S) URLs on related hosts participate in fallback.
	/// Primary www/bare hosts share an output root; other subdomains stay distinct.
	/// Conflicting fallback paths are not guessed, and query selectors are retained.
	pub(crate) fn known_path_for_url<'a>(
		&self,
		url: &Url,
		known_paths: &'a HashMap<String, PathBuf>,
	) -> Option<&'a PathBuf> {
		if let Some(path) = known_paths.get(&normalize_lookup_url(url.as_str())) {
			return Some(path);
		}
		let host = url.host_str()?;
		if !self.is_related_host(host) || !matches!(url.scheme(), "http" | "https")
			|| url.port().is_some() || !url.username().is_empty() || url.password().is_some()
		{
			return None;
		}
		let hosts = if self.is_primary_host(host) {
			self.primary_hosts.iter().map(String::as_str).collect::<Vec<_>>()
		} else {
			vec![host]
		};
		match lookup_across_hosts_and_schemes(url, &hosts, known_paths) {
			HostLookup::Found(path) => Some(path),
			HostLookup::Conflicting => None,
			HostLookup::Missing => {
				if canonical_query_without_volatile_params(url).is_some() {
					return None;
				}
				let dir_url = directory_index_parent_url(url)?;
				match lookup_across_hosts_and_schemes(&dir_url, &hosts, known_paths) {
					HostLookup::Found(path) => Some(path),
					HostLookup::Conflicting | HostLookup::Missing => None,
				}
			}
		}
	}

    /// Infers URL spellings only for names that could be reversed. Generated names
    /// need a recorded original URL, since their hashes do not encode the input.
    pub fn original_url_candidates_for_local_path(&self, local_path: &Path) -> Vec<String> {
        if is_generated_filename(local_path) {
            return Vec::new();
        }
        let mut components = local_path
            .components()
            .filter_map(|component| match component {
                std::path::Component::Normal(component) => {
                    Some(component.to_string_lossy().into_owned())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        if components.is_empty() {
            return Vec::new();
        }

        let hosts = if components.len() >= 3 && components[0] == "_hosts" {
            let host = components.remove(1);
            components.remove(0);
            vec![host]
        } else {
            self.primary_hosts.clone()
        };

        let mut candidates = Vec::new();
        for host in hosts {
            for scheme in ["http", "https"] {
                if let Some(candidate) = build_original_url_candidate(scheme, &host, &components) {
                    if scheme == "http" {
                        if let Some(path) = candidate.strip_prefix(&format!("http://{host}/")) {
                            candidates.push(format!("http://{host}:80/{path}"));
                        }
                    }
                    candidates.push(candidate);
                }
            }
        }
        candidates.sort();
        candidates.dedup();
        candidates
    }
}

/// Recognizes the query suffix and per-document script names emitted by the mapper.
pub(crate) fn is_generated_filename(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else { return false };
    let is_hash = |value: &str, length| value.len() == length &&
        value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if let Some((_, tail)) = name.rsplit_once("__q_")
        && is_hash(tail.split_once('.').map_or(tail, |(hash, _)| hash), 16)
        && tail.matches('.').count() <= 1
    {
        return true;
    }
    name.strip_prefix("wayback-script-").and_then(|name| name.strip_suffix(".js"))
        .and_then(|name| name.split_once('-'))
        .is_some_and(|(source, edition)| {
            let edition = match edition.split_once('-') {
                Some((hash, suffix)) if suffix.parse::<u64>().is_ok() => hash,
                _ => edition,
            };
            is_hash(source, 64) && is_hash(edition, 64)
        })
}

enum HostLookup<'a> {
    Found(&'a PathBuf),
    Missing,
    Conflicting,
}

fn lookup_across_hosts_and_schemes<'a>(
    url: &Url,
    hosts: &[&str],
    known_paths: &'a HashMap<String, PathBuf>,
) -> HostLookup<'a> {
    let mut found = None;
    for host in hosts {
        for scheme in ["http", "https"] {
            let mut candidate = url.clone();
            if candidate.set_host(Some(host)).is_err() || candidate.set_scheme(scheme).is_err() {
                continue;
            }
            if let Some(path) = known_paths.get(&normalize_lookup_url(candidate.as_str())) {
                if found.is_some_and(|previous| previous != path) {
                    return HostLookup::Conflicting;
                }
                found = Some(path);
            }
        }
    }
    match found {
        Some(path) => HostLookup::Found(path),
        None => HostLookup::Missing,
    }
}

fn directory_index_parent_url(url: &Url) -> Option<Url> {
    let path = url.path();
    let (prefix, file_name) = path.rsplit_once('/')?;
    if !matches!(
        file_name.to_ascii_lowercase().as_str(),
        "index.php"
            | "index.html"
            | "index.htm"
            | "index.shtml"
            | "index.asp"
            | "index.aspx"
            | "index.jsp"
            | "index.cfm"
            | "index.cgi"
            | "index.pl"
            | "default.htm"
            | "default.html"
            | "default.asp"
            | "default.aspx"
    ) {
        return None;
    }
    let mut parent = url.clone();
    let dir_path = if prefix.is_empty() {
        "/".to_owned()
    } else {
        format!("{prefix}/")
    };
    parent.set_path(&dir_path);
    parent.set_query(None);
    parent.set_fragment(None);
    Some(parent)
}

fn build_original_url_candidate(scheme: &str, host: &str, components: &[String]) -> Option<String> {
    let mut url = Url::parse(&format!("{scheme}://{host}/")).ok()?;
    url.path_segments_mut()
        .ok()?
        .extend(components.iter().map(String::as_str));
    Some(url.to_string())
}

pub fn parse_user_url(input: &str) -> Result<Url> {
    match Url::parse(input) {
        Ok(url) => Ok(url),
        Err(url::ParseError::RelativeUrlWithoutBase) => Url::parse(&format!("http://{input}"))
            .with_context(|| format!("invalid target: {input}")),
        Err(error) => Err(error).with_context(|| format!("invalid target: {input}")),
    }
}

pub fn normalize_lookup_url(input: &str) -> String {
    let Ok(mut url) = Url::parse(input) else {
        return input.to_owned();
    };
    url.set_fragment(None);
    if let Some(host) = url.host_str() {
        let host = normalize_host(host);
        let _ = url.set_host(Some(&host));
    }
    let canonical_query = canonical_query_without_volatile_params(&url);
    url.set_query(canonical_query.as_deref());
    url.to_string()
}

/// Strips volatile session/tracking query parameters and fragments while keeping
/// the original relative order of meaningful query parameters for exact CDX lookups.
pub fn strip_volatile_query_params(input: &str) -> String {
    let Ok(mut url) = Url::parse(input) else {
        return input.to_owned();
    };
    url.set_fragment(None);
    if let Some(host) = url.host_str() {
        let host = normalize_host(host);
        let _ = url.set_host(Some(&host));
    }
    let Some(query) = url.query() else {
        return url.to_string();
    };
    if query.is_empty() {
        url.set_query(None);
        return url.to_string();
    }
    let pairs = url
        .query_pairs()
        .filter_map(|(key, value)| {
            let key = normalized_query_key(&key).to_owned();
            if is_volatile_query_param(&key, &value) {
                None
            } else {
                Some((key, value.into_owned()))
            }
        })
        .collect::<Vec<_>>();
    if pairs.is_empty() {
        url.set_query(None);
    } else {
        let mut serializer = form_urlencoded::Serializer::new(String::new());
        for (key, value) in pairs {
            serializer.append_pair(&key, &value);
        }
        let cleaned = serializer.finish();
        url.set_query(Some(&cleaned));
    }
    url.to_string()
}

/// Removes identity/replay wrappers without losing the original URL's query.
pub(crate) fn unwrap_wayback_url(value: &str) -> String {
	let wrapped = if value.starts_with("/web/") {
		format!("https://web.archive.org{value}")
	} else if value.starts_with("//web.archive.org/") {
		format!("https:{value}")
	} else {
		value.to_owned()
	};
	let Ok(url) = Url::parse(&wrapped) else { return value.to_owned() };
	if url.host_str() != Some("web.archive.org") {
		return value.to_owned();
	}
	let Some((_, original)) = url.path().strip_prefix("/web/").and_then(|path| path.split_once('/')) else {
		return value.to_owned();
	};
	let Ok(mut original) = Url::parse(original) else { return value.to_owned() };
	original.set_query(url.query());
	original.set_fragment(url.fragment());
	original.to_string()
}

pub fn canonical_query_without_volatile_params(url: &Url) -> Option<String> {
    let query = url.query()?;
    if query.is_empty() {
        return None;
    }

    let mut pairs = url
        .query_pairs()
        .filter_map(|(key, value)| {
            let key = normalized_query_key(&key).to_owned();
            if is_volatile_query_param(&key, &value) {
                None
            } else {
                Some((key, value.into_owned()))
            }
        })
        .collect::<Vec<_>>();

    if pairs.is_empty() {
        return None;
    }

    pairs.sort_by(|(left, _), (right, _)| left.cmp(right));

    let mut serializer = form_urlencoded::Serializer::new(String::new());
    for (key, value) in pairs {
        serializer.append_pair(&key, &value);
    }
    Some(serializer.finish())
}

pub fn is_volatile_query_key(key: &str) -> bool {
    let key = normalized_query_key(key).to_ascii_lowercase();
    matches!(
        key.as_str(),
        "sid"
            | "sessionid"
            | "session_id"
            | "phpsessid"
            | "jsessionid"
            | "aspsessionid"
            | "cfid"
            | "cftoken"
    )
}

/// Returns true only for session parameters that do not select distinct content.
///
/// Explicit server session keys (`PHPSESSID`, `JSESSIONID`, `session_id`, etc.) are always
/// volatile. Short numeric `sid` values (such as `article.php?sid=42` on story/article CMSs)
/// are preserved as content selectors, while non-numeric or token-length `sid` values are
/// treated as session IDs.
pub fn is_volatile_query_param(key: &str, value: &str) -> bool {
    let key = normalized_query_key(key).to_ascii_lowercase();
    match key.as_str() {
        "sessionid"
        | "session_id"
        | "phpsessid"
        | "jsessionid"
        | "aspsessionid"
        | "cfid"
        | "cftoken" => true,
        "sid" => {
            let trimmed = value.trim();
            trimmed.is_empty()
                || trimmed.len() >= 16
                || !trimmed.bytes().all(|byte| byte.is_ascii_digit())
        }
        _ => false,
    }
}

fn normalized_query_key(key: &str) -> &str {
    if key
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("amp;"))
    {
        &key[4..]
    } else {
        key
    }
}

fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

pub fn relative_link(from_file: &Path, to_file: &Path) -> String {
    let from_dir = from_file.parent().unwrap_or_else(|| Path::new(""));
    let from_components = from_dir.components().collect::<Vec<_>>();
    let to_components = to_file.components().collect::<Vec<_>>();

    let mut common = 0;
    while common < from_components.len()
        && common < to_components.len()
        && from_components[common] == to_components[common]
    {
        common += 1;
    }

    let mut parts = Vec::new();
    for _ in common..from_components.len() {
        parts.push("..".to_owned());
    }
    for component in &to_components[common..] {
        let segment = component.as_os_str().to_string_lossy();
        parts.push(encode_relative_link_segment(&segment));
    }

    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

fn encode_relative_link_segment(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'.' | b'_' | b'~' | b'@' | b'!' | b'$' | b'&' | b'*' | b'+' | b';' | b'='
            )
        {
            encoded.push(*byte as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    encoded
}

pub fn is_html_mimetype(mimetype: &str) -> bool {
    mimetype.eq_ignore_ascii_case("text/html")
        || mimetype.eq_ignore_ascii_case("application/xhtml+xml")
}

pub fn is_css_mimetype(mimetype: &str) -> bool {
    mimetype.eq_ignore_ascii_case("text/css")
}

pub fn is_javascript_mimetype(mimetype: &str) -> bool {
    matches!(
        mimetype
            .split_once(';')
            .map_or(mimetype, |(base, _)| base)
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "application/javascript"
            | "application/x-javascript"
            | "text/javascript"
            | "text/ecmascript"
            | "application/ecmascript"
    )
}

fn append_query_hash(path: &mut PathBuf, query: &str) {
    let hash = fnv1a64(query.as_bytes());
    let Some(file_name) = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    else {
        path.push(format!("query__q_{hash:016x}"));
        return;
    };

    let (stem, extension) = match file_name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => {
            (stem.to_owned(), Some(extension.to_owned()))
        }
        _ => (file_name, None),
    };

    let new_name = match extension {
        Some(extension) => format!("{stem}__q_{hash:016x}.{extension}"),
        None => format!("{stem}__q_{hash:016x}"),
    };
    path.set_file_name(new_name);
}

fn extension_of(segment: &str) -> Option<&str> {
    segment.rsplit_once('.').and_then(|(_, extension)| {
        if extension.is_empty() {
            None
        } else {
            Some(extension)
        }
    })
}

fn is_html_extension(extension: &str) -> bool {
    extension.eq_ignore_ascii_case("html")
        || extension.eq_ignore_ascii_case("htm")
        || extension.eq_ignore_ascii_case("xhtml")
}

fn extension_for_mimetype(mimetype: &str) -> Option<&'static str> {
    match mimetype
        .split_once(';')
        .map_or(mimetype, |(base, _)| base)
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "application/atom+xml" | "application/rss+xml" | "application/xml" | "text/xml" => {
            Some("xml")
        }
        "application/javascript" | "application/x-javascript" | "text/javascript" => Some("js"),
        "application/json" => Some("json"),
        "application/pdf" => Some("pdf"),
        "font/ttf" => Some("ttf"),
        "font/woff" => Some("woff"),
        "font/woff2" => Some("woff2"),
        "image/avif" => Some("avif"),
        "image/gif" => Some("gif"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/jxl" => Some("jxl"),
        "image/png" => Some("png"),
        "image/svg+xml" => Some("svg"),
        "image/webp" => Some("webp"),
        "image/x-icon" => Some("ico"),
        "text/css" => Some("css"),
        "text/plain" => Some("txt"),
        _ => None,
    }
}

fn should_append_mimetype_extension(
    current_extension: Option<&str>,
    mimetype_extension: &str,
) -> bool {
    !current_extension
        .is_some_and(|extension| extension_matches_mimetype(extension, mimetype_extension))
}

fn extension_matches_mimetype(extension: &str, mimetype_extension: &str) -> bool {
    if extension.eq_ignore_ascii_case(mimetype_extension) {
        return true;
    }

    match mimetype_extension {
        "jpg" => extension.eq_ignore_ascii_case("jpeg") || extension.eq_ignore_ascii_case("jpe"),
        "js" => extension.eq_ignore_ascii_case("mjs"),
        "xml" => extension.eq_ignore_ascii_case("rss") || extension.eq_ignore_ascii_case("atom"),
        _ => false,
    }
}

/// Decodes valid UTF-8 percent-escapes in a URL path segment before filesystem sanitization
/// so URLs like `my%20photo.jpg` write `my photo.jpg` on disk rather than a literal `%20`.
/// Invalid UTF-8 byte escapes stay ASCII percent-encoded so distinct byte sequences do not collide.
pub(crate) fn sanitize_url_path_segment(segment: &str) -> String {
    let decoded = decode_utf8_percent_escapes(segment);
    sanitize_segment(&decoded)
}

fn decode_utf8_percent_escapes(segment: &str) -> Cow<'_, str> {
    let bytes = segment.as_bytes();
    if !bytes.contains(&b'%') {
        return Cow::Borrowed(segment);
    }
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    let mut changed = false;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_nibble(bytes[index + 1]), hex_nibble(bytes[index + 2]))
        {
            decoded.push((high << 4) | low);
            index += 3;
            changed = true;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    if !changed {
        return Cow::Borrowed(segment);
    }
    match String::from_utf8(decoded) {
        Ok(text) => Cow::Owned(text),
        Err(_) => Cow::Borrowed(segment),
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn sanitize_segment(segment: &str) -> String {
    let mut cleaned = String::with_capacity(segment.len());
    for character in segment.chars() {
        match character {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => cleaned.push('_'),
            character if character.is_control() => cleaned.push('_'),
            character => cleaned.push(character),
        }
    }

    let cleaned = cleaned.trim_matches('.');
    if cleaned.is_empty() || cleaned == ".." {
        "_".to_owned()
    } else {
        cleaned.to_owned()
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_primary_host_root_to_index() {
        let mapper = SiteMapper::new("example.com").unwrap();
        assert_eq!(
            mapper
                .local_path_for_url("http://example.com/", "text/html")
                .unwrap(),
            PathBuf::from("index.html")
        );
    }

    #[test]
    fn maps_extensionless_html_to_directory_index() {
        let mapper = SiteMapper::new("example.com").unwrap();
        assert_eq!(
            mapper
                .local_path_for_url("http://www.example.com/about", "text/html")
                .unwrap(),
            PathBuf::from("about/index.html")
        );
    }

    #[test]
    fn maps_trailing_dot_primary_host_to_root() {
        let mapper = SiteMapper::new("example.com").unwrap();
        assert_eq!(
            mapper
                .local_path_for_url("http://www.example.com.:80/", "text/html")
                .unwrap(),
            PathBuf::from("index.html")
        );
    }

    #[test]
    fn detects_related_subdomains() {
        let mapper = SiteMapper::new("example.com").unwrap();

        assert!(mapper.is_related_host("downloads.example.com"));
        assert!(mapper.is_related_host("www.example.com"));
        assert!(!mapper.is_related_host("notexample.com"));
    }

    #[test]
    fn maps_assets_without_forcing_index() {
        let mapper = SiteMapper::new("example.com").unwrap();
        assert_eq!(
            mapper
                .local_path_for_url("http://example.com/css/site.css", "text/css")
                .unwrap(),
            PathBuf::from("css/site.css")
        );
    }

    /// Keep the directory layout while giving non-HTML documents a usable static MIME type.
    #[test]
    fn directory_indexes_follow_the_captured_type() {
        let mapper = SiteMapper::new("example.com").unwrap();
        for (path, mime, target) in [
            ("rss/", "text/xml", "rss/index.xml"),
            ("rss", "application/rss+xml", "rss.xml"),
            ("atom/", "application/atom+xml; charset=utf-8", "atom/index.xml"),
            ("", "text/html", "index.html"),
            ("article/", "text/html", "article/index.html"),
            ("image/", "image/jpeg", "image/index.jpg"),
        ] {
            assert_eq!(mapper.local_path_for_url(&format!("https://example.com/{path}"), mime).unwrap(), PathBuf::from(target));
        }
        let query = mapper.local_path_for_url("https://example.com/rss/?page=2", "text/xml").unwrap();
        assert!(query.to_str().unwrap().starts_with("rss/index__q_"));
        assert_eq!(query.extension().unwrap(), "xml");
    }

    #[test]
    fn adds_mimetype_extension_to_extensionless_feed() {
        let mapper = SiteMapper::new("example.com").unwrap();
        assert_eq!(
            mapper
                .local_path_for_url("http://example.com/rss", "application/rss+xml")
                .unwrap(),
            PathBuf::from("rss.xml")
        );
    }

    #[test]
    fn appends_html_to_html_slugs_with_non_html_extensions() {
        let mapper = SiteMapper::new("example.com").unwrap();
        assert_eq!(
            mapper
                .local_path_for_url("http://example.com/catalog/tag/another.by", "text/html")
                .unwrap(),
            PathBuf::from("catalog/tag/another.by.html")
        );
    }

    #[test]
    fn puts_non_primary_hosts_under_hosts_directory() {
        let mapper = SiteMapper::new("example.com").unwrap();
        assert_eq!(
            mapper
                .local_path_for_url(
                    "https://cdn.example.com/lib/app.js",
                    "application/javascript"
                )
                .unwrap(),
            PathBuf::from("_hosts/cdn.example.com/lib/app.js")
        );
    }

    #[test]
    fn builds_original_url_candidates_for_primary_local_paths() {
        let mapper = SiteMapper::new("example.com").unwrap();

        assert_eq!(
            mapper.original_url_candidates_for_local_path(Path::new("shared/logo.gif")),
            vec![
                "http://example.com/shared/logo.gif".to_owned(),
                "http://example.com:80/shared/logo.gif".to_owned(),
                "http://www.example.com/shared/logo.gif".to_owned(),
                "http://www.example.com:80/shared/logo.gif".to_owned(),
                "https://example.com/shared/logo.gif".to_owned(),
                "https://www.example.com/shared/logo.gif".to_owned(),
            ]
        );
    }

    /// Irreversible local names must not leak into CDX even without a journal.
    #[test]
    fn refuses_to_invent_originals_for_generated_filenames() {
        let mapper = SiteMapper::new("example.org").unwrap();
        let digest = "a".repeat(64);
        for filename in ["photo__q_0123456789abcdef.jpg", "data__q_0000000000000000",
            &format!("wayback-script-{digest}-{digest}-1.js")] {
            assert!(mapper.original_url_candidates_for_local_path(Path::new(filename)).is_empty());
        }
        for filename in ["archive__q_real.css", "photo__q_0123456789abcdef.large.jpg", "wayback-script-help.js"] {
            assert!(!mapper.original_url_candidates_for_local_path(Path::new(filename)).is_empty());
        }
    }

    #[test]
    fn builds_original_url_candidates_for_host_local_paths() {
        let mapper = SiteMapper::new("example.com").unwrap();

        assert_eq!(
            mapper.original_url_candidates_for_local_path(Path::new(
                "_hosts/downloads.example.com/file.exe"
            )),
            vec![
                "http://downloads.example.com/file.exe".to_owned(),
                "http://downloads.example.com:80/file.exe".to_owned(),
                "https://downloads.example.com/file.exe".to_owned(),
            ]
        );
    }

    #[test]
    fn appends_stable_query_hash() {
        let mapper = SiteMapper::new("example.com").unwrap();
        let path = mapper
            .local_path_for_url("http://example.com/css/site.css?v=1", "text/css")
            .unwrap();

        assert!(path.to_string_lossy().starts_with("css/site__q_"));
        assert!(path.to_string_lossy().ends_with(".css"));
    }

    #[test]
    fn maps_dynamic_css_to_static_css_and_ignores_session_query() {
        let mapper = SiteMapper::new("example.com").unwrap();
        let stable_path = mapper
            .local_path_for_url(
                "http://example.com/forums/style.php?id=1&lang=en",
                "text/css",
            )
            .unwrap();
        let session_path = mapper
            .local_path_for_url(
                "http://example.com/forums/style.php?sid=abc&id=1&lang=en",
                "text/css",
            )
            .unwrap();

        assert_eq!(session_path, stable_path);
        assert!(
            stable_path
                .to_string_lossy()
                .starts_with("forums/style.php__q_")
        );
        assert!(stable_path.to_string_lossy().ends_with(".css"));
    }

    #[test]
    fn normalizes_lookup_url_host_trailing_dot() {
        assert_eq!(
            normalize_lookup_url("http://www.example.com.:80/about#section"),
            "http://www.example.com/about"
        );
    }

    #[test]
    fn normalize_lookup_url_drops_volatile_query_parameters() {
        assert_eq!(
            normalize_lookup_url("http://example.com/forums/style.php?sid=abc&id=1&lang=en"),
            "http://example.com/forums/style.php?id=1&lang=en"
        );
        assert_eq!(
            normalize_lookup_url("http://example.com/forums/viewtopic.php?t=1&amp;sid=abc"),
            "http://example.com/forums/viewtopic.php?t=1"
        );
    }

    /// `view=next`, `view=previous`, and `view=print` select different topics or layouts
    /// and must never overwrite the canonical `viewtopic.php?t=N` page.
    #[test]
    fn preserves_view_query_parameter_and_repeated_key_order() {
        let mapper = SiteMapper::new("example.com").unwrap();
        let canonical = mapper
            .local_path_for_url("http://example.com/forums/viewtopic.php?t=100", "text/html")
            .unwrap();
        let next = mapper
            .local_path_for_url(
                "http://example.com/forums/viewtopic.php?t=100&view=next",
                "text/html",
            )
            .unwrap();
        let prev = mapper
            .local_path_for_url(
                "http://example.com/forums/viewtopic.php?t=100&view=previous",
                "text/html",
            )
            .unwrap();
        let print = mapper
            .local_path_for_url(
                "http://example.com/forums/viewtopic.php?t=100&view=print",
                "text/html",
            )
            .unwrap();
        assert_ne!(canonical, next);
        assert_ne!(canonical, prev);
        assert_ne!(canonical, print);
        assert_ne!(next, prev);

        let first_a_then_b = mapper
            .local_path_for_url(
                "http://example.com/forums/memberlist.php?first_char=a&mode=&first_char=b",
                "text/html",
            )
            .unwrap();
        let first_b_then_a = mapper
            .local_path_for_url(
                "http://example.com/forums/memberlist.php?first_char=b&mode=&first_char=a",
                "text/html",
            )
            .unwrap();
        assert_ne!(first_a_then_b, first_b_then_a);
    }

	/// Replay query strings identify different forum pages and must survive unwrapping.
	#[test]
	fn unwraps_replays_without_losing_query_or_fragment() {
		for prefix in ["https://web.archive.org", "//web.archive.org", ""] {
			assert_eq!(
				unwrap_wayback_url(&format!("{prefix}/web/20080101000000id_/http://example.com/viewtopic.php?t=7&p=9#p9")),
				"http://example.com/viewtopic.php?t=7&p=9#p9"
			);
		}
		assert_eq!(unwrap_wayback_url("//assets.example.com/a.gif"), "//assets.example.com/a.gif");
	}

    #[test]
    fn computes_relative_links() {
        assert_eq!(
            relative_link(
                Path::new("about/team/index.html"),
                Path::new("css/site.css")
            ),
            "../../css/site.css"
        );
        assert_eq!(
            relative_link(Path::new("index.html"), Path::new("about/index.html")),
            "about/index.html"
        );
    }

    /// Standard directory index filenames (like `/forums/index.php?sid=abc` or `/docs/default.asp`)
    /// with no meaningful query parameters must resolve to a captured `/forums/` or `/docs/`
    /// directory page on the same host when the explicit index filename was not captured,
    /// without crossing subdomains or dropping meaningful query selectors.
    #[test]
    fn falls_back_from_uncaptured_directory_index_filename_to_captured_directory() {
        let mapper = SiteMapper::new("example.com").unwrap();
        let known = HashMap::from([
            (
                "http://sub.example.com/forums/".to_owned(),
                PathBuf::from("_hosts/sub.example.com/forums/index.html"),
            ),
            (
                "http://example.com/docs/".to_owned(),
                PathBuf::from("docs/index.html"),
            ),
        ]);

        let session_index = Url::parse("http://sub.example.com/forums/index.php?sid=abc").unwrap();
        assert_eq!(
            mapper.known_path_for_url(&session_index, &known),
            Some(&PathBuf::from("_hosts/sub.example.com/forums/index.html"))
        );

        let default_asp = Url::parse("https://www.example.com/docs/default.asp").unwrap();
        assert_eq!(
            mapper.known_path_for_url(&default_asp, &known),
            Some(&PathBuf::from("docs/index.html"))
        );

        // Meaningful query selectors must not collapse onto the bare directory index.
        let query_index = Url::parse("http://sub.example.com/forums/index.php?c=3").unwrap();
        assert_eq!(mapper.known_path_for_url(&query_index, &known), None);

        // Subdomains remain strictly isolated.
        let other_sub = Url::parse("http://other.example.com/forums/index.php?sid=abc").unwrap();
        assert_eq!(mapper.known_path_for_url(&other_sub, &known), None);
    }

    /// Non-session parameters such as `st`, `sk`, `sd`, `ticket`, `mark`, and short numeric
    /// `sid` values select distinct pages across arbitrary websites and must map to distinct
    /// local paths rather than collapsing onto one file.
    #[test]
    fn preserves_non_session_query_parameters_and_numeric_sid_as_distinct_pages() {
        let mapper = SiteMapper::new("example.com").unwrap();

        let list_page_1 = mapper
            .local_path_for_url("http://example.com/list.php?st=0", "text/html")
            .unwrap();
        let list_page_2 = mapper
            .local_path_for_url("http://example.com/list.php?st=20", "text/html")
            .unwrap();
        let list_bare = mapper
            .local_path_for_url("http://example.com/list.php", "text/html")
            .unwrap();
        assert_ne!(list_page_1, list_page_2);
        assert_ne!(list_page_1, list_bare);
        assert_ne!(list_page_2, list_bare);

        let ticket_1 = mapper
            .local_path_for_url("http://example.com/view.php?ticket=1", "text/html")
            .unwrap();
        let ticket_2 = mapper
            .local_path_for_url("http://example.com/view.php?ticket=2", "text/html")
            .unwrap();
        assert_ne!(ticket_1, ticket_2);

        let sort_a = mapper
            .local_path_for_url("http://example.com/browse.php?sk=a&sd=1", "text/html")
            .unwrap();
        let sort_b = mapper
            .local_path_for_url("http://example.com/browse.php?sk=b&sd=2", "text/html")
            .unwrap();
        assert_ne!(sort_a, sort_b);

        let story_42 = mapper
            .local_path_for_url("http://example.com/article.php?sid=42", "text/html")
            .unwrap();
        let story_43 = mapper
            .local_path_for_url("http://example.com/article.php?sid=43", "text/html")
            .unwrap();
        let story_bare = mapper
            .local_path_for_url("http://example.com/article.php", "text/html")
            .unwrap();
        assert_ne!(story_42, story_43);
        assert_ne!(story_42, story_bare);

        // Session tokens (non-numeric or 16+ digit tokens, and explicit session keys) still collapse.
        let session_hex = mapper
            .local_path_for_url(
                "http://example.com/forums/index.php?sid=901279ef577c8c5e3a42029699bbda02",
                "text/html",
            )
            .unwrap();
        let session_long_digits = mapper
            .local_path_for_url(
                "http://example.com/forums/index.php?sid=1234567890123456",
                "text/html",
            )
            .unwrap();
        let session_php = mapper
            .local_path_for_url(
                "http://example.com/forums/index.php?PHPSESSID=12345",
                "text/html",
            )
            .unwrap();
        let forum_index = mapper
            .local_path_for_url("http://example.com/forums/index.php", "text/html")
            .unwrap();
        assert_eq!(session_hex, forum_index);
        assert_eq!(session_long_digits, forum_index);
        assert_eq!(session_php, forum_index);
    }

    /// Percent-encoded URL segments such as `%20` must map to decoded filenames on disk
    /// and percent-encoded relative links in HTML/CSS so standard HTTP servers resolve them.
    #[test]
    fn decodes_percent_encoded_segments_on_disk_and_encodes_relative_links() {
        let mapper = SiteMapper::new("example.com").unwrap();

        let photo = mapper
            .local_path_for_url("http://example.com/my%20docs/my%20photo.jpg", "image/jpeg")
            .unwrap();
        assert_eq!(photo, PathBuf::from("my docs/my photo.jpg"));
        assert_eq!(
            relative_link(Path::new("index.html"), &photo),
            "my%20docs/my%20photo.jpg"
        );

        let percent_page = mapper
            .local_path_for_url("http://example.com/100%25.html", "text/html")
            .unwrap();
        assert_eq!(percent_page, PathBuf::from("100%.html"));
        assert_eq!(
            relative_link(Path::new("index.html"), &percent_page),
            "100%25.html"
        );

        // Encoded slashes and parent-directory escapes must never create directory traversal.
        let escaped_slash = mapper
            .local_path_for_url("http://example.com/a%2Fb.html", "text/html")
            .unwrap();
        assert_eq!(escaped_slash, PathBuf::from("a_b.html"));

        let utf8_page = mapper
            .local_path_for_url("http://example.com/caf%C3%A9.html", "text/html")
            .unwrap();
        assert_eq!(utf8_page, PathBuf::from("café.html"));
        assert_eq!(
            relative_link(Path::new("index.html"), &utf8_page),
            "caf%C3%A9.html"
        );

        // Non-UTF-8 byte escapes stay ASCII on disk and encode `%` once in relative links.
        let legacy_latin1 = mapper
            .local_path_for_url("http://example.com/caf%E9.html", "text/html")
            .unwrap();
        assert_eq!(legacy_latin1, PathBuf::from("caf%E9.html"));
        assert_eq!(
            relative_link(Path::new("index.html"), &legacy_latin1),
            "caf%25E9.html"
        );
    }
}
