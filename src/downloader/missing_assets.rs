//! Keep the final reason for a missing local asset separate from individual replay attempts.

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;

use super::{CancellationFlag, has_non_empty_file, write_bytes_atomic};

/// Describe only the observed outcome of the scoped recovery pass. Empty search
/// results cannot prove that the archive never captured a resource.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub(super) enum Reason {
    UnknownOriginal,
    NoMatchingCapture,
    LookupFailed,
    SizeLimit,
    ReplayUnavailable { status: Option<u16> },
    InvalidPayload,
    RejectedHtml,
}

/// A missing output path and the CDX candidates or selected replay that led to it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct MissingAsset {
    pub local_path: PathBuf,
    pub urls: Vec<String>,
    #[serde(flatten)]
    pub reason: Reason,
}

/// Publish an atomic, run-specific report after alias recovery. A subsequent
/// successful run must clear old failures without altering the replay journal.
pub(super) async fn write_report(
    root: &Path,
    missing: &[MissingAsset],
    cancel: &CancellationFlag,
) -> Result<usize> {
    let path = root.join(".wayback-state/missing-assets.jsonl");
    let mut bytes = Vec::new();
    let mut count = 0;
    for asset in missing {
        if cancel.is_cancelled() {
            return Ok(count);
        }
        if !has_non_empty_file(&root.join(&asset.local_path)).await? {
            serde_json::to_writer(&mut bytes, asset)?;
            bytes.push(b'\n');
            count += 1;
        }
    }
    if !cancel.is_cancelled() && (count > 0 || path.try_exists()?) {
        write_bytes_atomic(&path, &bytes).await?;
        if count > 0 {
            println!(
                "{count} unresolved static assets, details in {}",
                path.display()
            );
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Aliases may resolve paths after the download pass. Re-evaluate them before
    /// reporting misses, and preserve the last full report on cancellation.
    #[tokio::test]
    async fn report_excludes_resolved_paths_and_survives_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cancel = CancellationFlag::new();
        let missing = [
            ("one.jpg", Reason::SizeLimit),
            ("two.jpg", Reason::LookupFailed),
            ("three.jpg", Reason::InvalidPayload),
            ("four.jpg", Reason::UnknownOriginal),
        ]
        .map(|(name, reason)| MissingAsset {
            local_path: name.into(),
            urls: Vec::new(),
            reason,
        });
        std::fs::write(root.join("four.jpg"), "recovered").unwrap();
        assert_eq!(write_report(root, &missing, &cancel).await.unwrap(), 3);
        let path = root.join(".wayback-state/missing-assets.jsonl");
        let report = std::fs::read_to_string(&path).unwrap();
        for (line, expected) in
            report
                .lines()
                .zip(["size_limit", "lookup_failed", "invalid_payload"])
        {
            let event: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(event["reason"], expected);
        }
        assert!(!report.contains("four.jpg"));
        cancel.cancel();
        write_report(root, &[], &cancel).await.unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), report);
    }
}
