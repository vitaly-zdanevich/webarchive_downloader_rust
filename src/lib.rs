pub mod alias_repair;
mod capture_cache;
pub mod cdx;
mod css_refs;
pub mod download_refs;
pub mod downloader;
mod html_attrs;
mod integrity;
mod javascript;
pub mod link_validation;
pub mod noise;
pub mod output_summary;
pub mod pathmap;
mod recovery;
mod retry;
pub mod rewrite;
pub mod soft_redirect;
mod text_encoding;
pub mod wayback_client;

/// Default HTTP identity, kept in sync with Cargo release metadata.
pub const DEFAULT_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));
