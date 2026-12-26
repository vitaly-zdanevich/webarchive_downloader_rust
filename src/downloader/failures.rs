//! Keep unresolved transfer counts independent of the number of attempts or download phases.
use super::*;

/// A linked 404 also contributes to the separate linked-file total.
#[derive(Clone, Copy)]
enum Failure {
    Unavailable { linked: bool },
    Integrity,
    Other,
}

/// Only the most recent unresolved failure per destination contributes to the report.
#[derive(Default)]
pub(super) struct Failures(HashMap<PathBuf, Failure>);

impl Failures {
    /// Retries may resolve a failure or change its kind. An inconclusive retry must
    /// not turn a proven digest mismatch into an ordinary missing snapshot.
    pub fn observe(
        &mut self,
        job: &DownloadJob,
        result: &Result<DownloadStatus>,
        report: &mut DownloadReport,
    ) {
        if job.exact_retry && !matches!(result, Ok(DownloadStatus::Downloaded { .. })) {
            return;
        }
        self.resolve(&job.local_path, report);
        let Err(error) = result else { return };
        let failure = if is_unavailable_snapshot_error(error) {
            let linked = job.max_bytes.is_some();
            report.unavailable_snapshots += 1;
            report.linked_files_unavailable += usize::from(linked);
            Failure::Unavailable { linked }
        } else {
            report.failed += 1;
            if error.is::<InvalidPayload>() {
                report.integrity_failures += 1;
                Failure::Integrity
            } else {
                Failure::Other
            }
        };
        self.0.insert(job.local_path.clone(), failure);
    }

    /// A successful static recovery can clear an earlier primary or linked failure.
    fn resolve(&mut self, path: &Path, report: &mut DownloadReport) {
        match self.0.remove(path) {
            Some(Failure::Unavailable { linked }) => {
                report.unavailable_snapshots -= 1;
                report.linked_files_unavailable -= usize::from(linked);
            }
            Some(Failure::Integrity) => {
                report.integrity_failures -= 1;
                report.failed -= 1;
            }
            Some(Failure::Other) => report.failed -= 1,
            None => {}
        }
    }

    /// Reconcile only exact successes. A substitute alias is not a successful replay.
    pub fn reconcile(&mut self, recovery: &StaticAssetRecoveryReport, report: &mut DownloadReport) {
        for target in &recovery.recovered_paths {
            self.resolve(target, report);
        }
        for target in &recovery.invalid_paths {
            if !matches!(self.0.get(target), Some(Failure::Integrity)) {
                report.integrity_failures += 1;
            }
        }
    }
}

/// Queue only the selected indexed capture after ordinary alternate recovery is exhausted.
pub(super) fn defer_mismatch(
    mut job: DownloadJob,
    error: &anyhow::Error,
    queue: &mut Vec<DownloadJob>,
) {
    if !job.exact_retry
        && matches!(
            error.downcast_ref::<InvalidPayload>(),
            Some(InvalidPayload::DigestMismatch { .. })
        )
        && crate::integrity::PayloadDigest::from_cdx(&job.record.digest).is_some()
    {
        job.exact_retry = true;
        queue.push(job);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An unrelated 404 must survive reconciliation of the recovered path.
    #[test]
    fn static_recovery_removes_only_its_own_failure() {
        let mut failures = Failures::default();
        let mut report = DownloadReport::default();
        let mut recovery = StaticAssetRecoveryReport::default();
        for name in ["missing", "recovered"] {
            let job = DownloadJob {
                local_path: name.into(),
                max_bytes: Some(100),
                reject_html_response: false,
                exact_retry: false,
                record: CdxRecord {
                    original: format!("http://example.org/{name}"),
                    timestamp: "20100101".into(),
                    mimetype: "image/png".into(),
                    status_code: 200,
                    digest: "-".into(),
                    length: None,
                },
            };
            failures.observe(
                &job,
                &Err(anyhow::anyhow!("gone").context(UnavailableSnapshot(StatusCode::NOT_FOUND))),
                &mut report,
            );
        }
        assert_eq!(report.unavailable_snapshots, 2);
        recovery.recovered_paths.insert("recovered".into());
        failures.reconcile(&recovery, &mut report);
        assert_eq!(report.unavailable_snapshots, 1);
        assert_eq!(report.linked_files_unavailable, 1);
        assert!(failures.0.contains_key(Path::new("missing")));
    }
}
