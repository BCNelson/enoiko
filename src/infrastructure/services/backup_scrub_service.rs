//! §6 — scrub bundles at rest.
//!
//! The check nobody builds, and the one that decides whether a backup is real:
//! re-verify a bundle **without restoring it**, so rot is found while an
//! earlier clean generation is still retained.
//!
//! # It is not a new check
//!
//! The per-bundle verification already ships as `enoiko backup check --deep`:
//! compatibility, both members present, object count against the manifest, the
//! dump's SHA-256, and every object re-hashed against the name it is filed
//! under. What was missing is the **subject and the schedule** — something that
//! walks the destination on its own and says so when an object has rotted.
//!
//! So this job is a loop over bundles plus finding emission. It deliberately
//! adds no second hasher: `BundleReader::audit_objects` is the one, shared with
//! the CLI, and a bundle that fails here fails `backup check --deep` identically.
//!
//! # Why it is not named `*_consistency`
//!
//! `ConsistencyBatch` enrols every registered job whose name ends
//! `_consistency` (`consistency_batch_service::is_batch_child`), and the batch
//! is for the LIVE pair: database rows against the live backend, on a weekly
//! cadence. A scrub reads the whole BACKUP corpus — potentially every byte an
//! instance has ever stored, several generations over — and its cadence is
//! coupled to retention rather than to the batch (§6: "the scrub interval must
//! be shorter than the retention window, or rot can outlive every good copy").
//! Enrolling it would quietly turn the weekly batch into a full-corpus read.
//!
//! # Findings
//!
//! Named so a rotted BACKUP reads like a rotted live store — the vocabulary is
//! `backend_consistency`'s, prefixed:
//!
//! | kind | severity | meaning |
//! |---|---|---|
//! | `bundle_blob_corrupted` | `data_loss` | an object no longer hashes to its name. Silent bit-rot, and the reason this job exists |
//! | `bundle_dump_corrupted` | `data_loss` | the dump's bytes no longer match `dump_sha256` |
//! | `bundle_unreadable` | `data_loss` | the manifest cannot be read or parsed — the bundle cannot describe itself |
//! | `bundle_incomplete` | `inconsistent` | a dump and blobs but NO manifest: an interrupted backup, not a corrupt one. The write order makes that distinction, and the two send an operator to different places |
//! | `bundle_blob_count_mismatch` | `inconsistent` | fewer objects than the manifest claims — a copy that did not finish |
//! | `bundle_blob_set_mismatch` | `data_loss` | the objects present are not the set the dump references: `blob_hash_sum` disagrees. The count can agree while this does not — one chunk referenced twice, another absent |
//!
//! # Resumability
//!
//! The cursor is a **bundle name**, so a paused run resumes at the next
//! un-scrubbed bundle rather than re-reading the corpus from the start. It is
//! deliberately not finer than that: resuming mid-bundle would mean trusting a
//! partial audit, and a bundle is the unit an operator acts on anyway. A single
//! bundle larger than one run's patience is a real limit, recorded in §6's
//! follow-ups rather than papered over here.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::json;

use crate::application::dtos::backup_dto::{DumpFormat, RestoreCapabilities};
use crate::infrastructure::scheduler::{
    JobLock, JobParam, JobRunArgs, JobStore, Mutates, ProgressKind, RecoverableJobHandler,
    RunOutcome, RunStatus,
};
use crate::infrastructure::services::backup_bundle::{BundleError, BundleReader};

/// One thing wrong with one bundle.
///
/// Returned by [`BackupScrubService::inspect`] so the decision can be tested
/// and reused without a `JobStore` to write into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrubFinding {
    pub kind: &'static str,
    pub severity: &'static str,
    pub detail: serde_json::Value,
}

pub struct BackupScrubService {
    /// Where bundles live. The job is only registered when this is configured
    /// — a scrub with nothing to scrub would manufacture a failing job and
    /// train operators to ignore the alert, which is the same reasoning that
    /// keeps the backup job unregistered without a destination.
    destination: PathBuf,
}

impl BackupScrubService {
    pub fn new(destination: PathBuf) -> Self {
        Self { destination }
    }

    /// Bundle directories at the destination, sorted by name.
    ///
    /// Sorted because the cursor is a name: resumption needs a total order,
    /// and the names begin with a version and end with a timestamp, so
    /// lexicographic order is close enough to chronological to be readable in
    /// a log.
    fn bundles(&self) -> std::io::Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.destination)? {
            let path = entry?.path();
            // A bundle is a directory. Anything else at the destination —
            // a `.zip` an operator packed, a note they left — is not this
            // job's business.
            if path.is_dir() {
                out.push(path);
            }
        }
        out.sort();
        Ok(out)
    }

    /// Scrub one bundle, recording what it finds. Returns the number of
    /// findings, so the caller can report a count without re-reading them.
    async fn scrub_one(&self, store: &dyn JobStore, bundle: &Path, deep: bool) -> u64 {
        let findings = Self::inspect(bundle, deep).await;
        for f in &findings {
            Self::finding(store, f.kind, f.severity, f.detail.clone()).await;
        }
        findings.len() as u64
    }

    /// What is wrong with one bundle — as DATA, before anything is recorded.
    ///
    /// Split from the recording deliberately. The decision is the part worth
    /// testing (which kind, which severity, what detail), and `JobStore` is a
    /// fifteen-method trait whose only role here is to be written to; a test
    /// double for it would be more code than this function, and would test the
    /// double. A caller that wants the findings somewhere else — the CLI, a
    /// future `check --as-job` — gets them without a store at all.
    async fn inspect(bundle: &Path, deep: bool) -> Vec<ScrubFinding> {
        let name = bundle
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("<unnamed>")
            .to_string();

        let mut out = Vec::new();
        let reader = match BundleReader::open(bundle) {
            Ok(r) => r,
            Err(BundleError::Incomplete { .. }) => {
                // The write order makes this unambiguous: the manifest goes in
                // last, so a bundle without one is an INTERRUPTED backup, not
                // a damaged one. An operator deletes it and takes another;
                // they do not go looking for a failing disk.
                out.push(ScrubFinding {
                    kind: "bundle_incomplete",
                    severity: "inconsistent",
                    detail: json!({
                        "bundle": name,
                        "reason": "no manifest — the backup did not finish",
                    }),
                });
                return out;
            }
            Err(e) => {
                out.push(ScrubFinding {
                    kind: "bundle_unreadable",
                    severity: "data_loss",
                    detail: json!({ "bundle": name, "error": e.to_string() }),
                });
                return out;
            }
        };

        // Structure, compatibility, object count and the dump's checksum —
        // the cheap half, and the half that catches a copy which did not
        // finish. `preflight` does not distinguish its refusals, so the kind
        // is chosen from the error.
        if let Err(e) = reader.preflight(&RestoreCapabilities::current()) {
            let (kind, severity) = match &e {
                BundleError::DumpChecksumMismatch { .. } => ("bundle_dump_corrupted", "data_loss"),
                BundleError::BlobCountMismatch { .. } => {
                    ("bundle_blob_count_mismatch", "inconsistent")
                }
                // `data_loss`, unlike the count: a short copy is a bundle that
                // did not finish, while a set mismatch is a bundle that claims
                // to be whole and is not.
                BundleError::BlobSetMismatch { .. } => ("bundle_blob_set_mismatch", "data_loss"),
                _ => ("bundle_unreadable", "data_loss"),
            };
            // Both sums as FIELDS, not only inside the message. An operator
            // comparing this bundle against a sibling generation needs to read
            // them, and a finding whose diagnostics live in prose is a finding
            // nobody can query. De-duplicating the check cost this once
            // already — the test caught it.
            let detail = match &e {
                BundleError::BlobSetMismatch {
                    manifest,
                    found,
                    counted,
                } => json!({
                    "bundle": name,
                    "expected": manifest,
                    "actual": found,
                    "objects_counted": counted,
                    "error": e.to_string(),
                }),
                _ => json!({ "bundle": name, "error": e.to_string() }),
            };
            out.push(ScrubFinding {
                kind,
                severity,
                detail,
            });
        }

        // The reference-set check is NOT repeated here: `preflight` above
        // raises `BlobSetMismatch`, which the mapping already turns into
        // `bundle_blob_set_mismatch`. Two code paths producing the same
        // finding is how one of them quietly stops matching the other.

        if !deep {
            return out;
        }

        // The bytes. This is the scrub proper: every object read and re-hashed
        // against the name it is filed under, which is the only way silent
        // bit-rot becomes visible before a restore needs those bytes.
        match reader.audit_objects().await {
            Ok(audit) => {
                for (filed_as, hashes_to) in &audit.corrupt {
                    out.push(ScrubFinding {
                        kind: "bundle_blob_corrupted",
                        severity: "data_loss",
                        detail: json!({
                            "bundle": name,
                            "filed_as": filed_as,
                            "hashes_to": hashes_to,
                        }),
                    });
                }
                tracing::debug!(
                    target: "oxicloud::consistency",
                    event = "backup_scrub.bundle_audited",
                    bundle = %name,
                    checked = audit.checked,
                    bytes = audit.bytes,
                    corrupt = audit.corrupt.len(),
                    "scrubbed a bundle"
                );
            }
            Err(e) => {
                out.push(ScrubFinding {
                    kind: "bundle_unreadable",
                    severity: "data_loss",
                    detail: json!({ "bundle": name, "error": format!("reading objects: {e}") }),
                });
            }
        }

        out
    }

    async fn finding(store: &dyn JobStore, kind: &str, severity: &str, detail: serde_json::Value) {
        if let Err(e) = store.record_finding(kind, severity, None, detail).await {
            // A finding that cannot be recorded must still be visible: the
            // whole point of this job is to be heard.
            tracing::error!(
                target: "audit",
                event = "backup_scrub.finding_not_recorded",
                kind = %kind,
                reason = %e,
                "🧱 a scrub finding could not be stored"
            );
        }
    }
}

#[async_trait]
impl RecoverableJobHandler for BackupScrubService {
    fn name(&self) -> &str {
        "backup_scrub"
    }

    fn description(&self) -> &'static str {
        "Re-verify backup bundles where they lie: structure, dump checksum, and \
         (deep) every object re-hashed against its name. Finds bit-rot while an \
         earlier clean generation is still retained."
    }

    /// Nothing. It reads the DESTINATION, not the live backend, so it neither
    /// needs the write gate nor blocks the jobs that do.
    fn locks(&self, _args: &JobRunArgs) -> &'static [JobLock] {
        &[]
    }

    fn mutates(&self) -> Mutates {
        Mutates::Never
    }

    fn parameters(&self) -> &'static [JobParam] {
        const PARAMS: &[JobParam] = &[JobParam::boolean(
            "deep",
            // Default TRUE, unlike `backend_consistency`'s, and the asymmetry
            // is deliberate: that one's deep mode re-reads a live instance's
            // entire store, so it is opt-in. A scrub whose whole purpose is
            // finding rot before a restore needs the bytes has nothing to do
            // without it — the cheap half already runs on every restore's
            // pre-flight.
            true,
            "Read every object back and re-hash it against the name it is filed \
             under, catching silent bit-rot. ON by default — a scrub that only \
             checks structure is not a scrub.",
        )];
        PARAMS
    }

    fn progress_kind(&self) -> ProgressKind {
        ProgressKind::Count
    }

    async fn count_total(&self) -> Option<u64> {
        self.bundles().ok().map(|b| b.len() as u64)
    }

    async fn run_resumable(
        &self,
        store: &dyn JobStore,
        args: &JobRunArgs,
        resume_cursor: Option<Vec<u8>>,
    ) -> RunOutcome {
        // `get_bool` and not a hand-rolled default: the engine seeds every
        // run's args from the declared `parameters()` before overlaying the
        // caller's, so a declared parameter is always present and the default
        // lives in exactly one place.
        let deep = args.get_bool("deep");

        let bundles = match self.bundles() {
            Ok(b) => b,
            Err(e) => {
                return RunOutcome::Failed {
                    message: format!("listing bundles at {}: {e}", self.destination.display()),
                };
            }
        };

        // Resume at the first bundle AFTER the one the cursor names. A name,
        // not an index: bundles are added and retention removes them, so an
        // index would silently point at a different bundle on the next run.
        let after = resume_cursor
            .filter(|c| !c.is_empty())
            .and_then(|c| String::from_utf8(c).ok());

        let mut scanned = 0u64;
        let mut findings = 0u64;
        for bundle in &bundles {
            let name = bundle
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            if let Some(resume_after) = &after
                && name.as_str() <= resume_after.as_str()
            {
                continue;
            }

            // Cancel poll BETWEEN bundles — the cooperative contract, and
            // between is the only safe place: a bundle half-audited tells an
            // operator nothing, so the cursor must always name a bundle that
            // was finished.
            match store.status().await {
                Ok(RunStatus::CancelRequested) => {
                    tracing::info!(
                        target: "oxicloud::consistency",
                        event = "backup_scrub.cancelled",
                        run_id = %store.run_id(),
                        scanned,
                        findings,
                        "backup_scrub cancelled cooperatively, pausing before `{name}`"
                    );
                    // The cursor names the LAST COMPLETED bundle, so the
                    // resumed run starts at this one rather than skipping it.
                    return RunOutcome::Paused {
                        cursor: after.clone().unwrap_or_default().into_bytes(),
                    };
                }
                Ok(_) => {}
                Err(e) => {
                    return RunOutcome::Failed {
                        message: format!("status poll: {e}"),
                    };
                }
            }

            findings += self.scrub_one(store, bundle, deep).await;
            scanned += 1;

            // Per bundle, because a bundle is the unit: a resumed run picks up
            // at the next one rather than re-reading gigabytes it already
            // verified.
            if let Err(e) = store.checkpoint(name.clone().into_bytes(), 1).await {
                return RunOutcome::Failed {
                    message: format!("checkpointing after `{name}`: {e}"),
                };
            }
        }

        tracing::info!(
            target: "audit",
            event = "backup_scrub.completed",
            destination = %self.destination.display(),
            bundles = scanned,
            findings,
            deep,
            "🧱 scrubbed {scanned} bundle(s) at rest, {findings} finding(s)"
        );
        RunOutcome::completed()
    }
}

/// Which dump formats this job can parse-check beyond their checksum.
///
/// §6 asks for `pg_restore --list` to prove a custom-format archive parses.
/// That is a second signal to the checksum, and only meaningful for
/// [`DumpFormat::Custom`] — a plain SQL dump has no archive structure to
/// validate, so its SHA-256 is the whole story. Recorded as a function rather
/// than a comment so the gap is greppable when someone adds a format.
pub fn dump_parse_checkable(format: DumpFormat) -> bool {
    match format {
        DumpFormat::Custom => true,
        DumpFormat::PlainSql => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::dtos::backup_dto::{
        BUNDLE_FORMAT, BundleEncryption, BundleManifest, BundleProfile, BundleSource, PRODUCT,
    };
    use crate::infrastructure::services::backup_bundle::{BundleWriter, sha256_file};
    use tempfile::TempDir;

    /// A whole bundle holding exactly the named objects, written where real
    /// ones are written — through `object_path`, so these fixtures exercise
    /// the shipped layout rather than one the reader merely tolerates.
    fn bundle_with(root: &Path, name: &str, objects: &[(&str, &[u8])]) -> PathBuf {
        // The honest case: the sum covers exactly the objects written.
        let mut sum = crate::infrastructure::services::hash_sum::HashSum::new();
        for (object, _) in objects {
            sum.add_hex(object);
        }
        bundle_with_sum(root, name, objects, Some(sum.to_hex()))
    }

    /// Same, with the manifest's `blob_hash_sum` chosen by the caller — which
    /// is how a bundle whose directory disagrees with its manifest gets built.
    fn bundle_with_sum(
        root: &Path,
        name: &str,
        objects: &[(&str, &[u8])],
        hash_sum: Option<String>,
    ) -> PathBuf {
        let writer = BundleWriter::create(root.join(name)).expect("create");
        std::fs::write(writer.layout().dump(), b"-- dump --").expect("dump");
        for (object, bytes) in objects {
            let target = writer.layout().object_path(object);
            std::fs::create_dir_all(target.parent().unwrap()).expect("shard");
            std::fs::write(target, bytes).expect("object");
        }
        let manifest = BundleManifest {
            format: BUNDLE_FORMAT,
            product: PRODUCT.to_string(),
            product_version: "0.10.2".to_string(),
            migration_head: "20261215120000".to_string(),
            profile: BundleProfile::Dr,
            backend_kind: "local".to_string(),
            backend_locator: root.display().to_string(),
            blob_count: objects.len() as u64,
            blob_bytes: 0,
            blob_bytes_measured: objects.len() as u64,
            blob_logical_bytes: 0,
            blob_referenced_count: objects.len() as u64,
            blob_hash_sum: hash_sum,
            blob_format_max: 1,
            dump_sha256: sha256_file(&writer.layout().dump()).expect("hash"),
            window_start: chrono::DateTime::from_timestamp(1_765_000_000, 0).unwrap(),
            window_end: chrono::DateTime::from_timestamp(1_765_000_042, 0).unwrap(),
            source: BundleSource::Live,
            encryption: BundleEncryption::None,
        };
        writer.finish(&manifest).expect("finish").dir
    }

    fn hash_of(bytes: &[u8]) -> String {
        blake3::hash(bytes).to_hex().to_string()
    }

    /// The job's reason to exist: an object that rotted AT REST is reported as
    /// `data_loss`, naming both hashes.
    ///
    /// Severity is asserted because it decides whether anyone hears about it.
    /// The live detectors use `data_loss` for exactly this class and the alert
    /// sinks key off it, so a rotted backup filed as `inconsistent` is a
    /// finding an operator scrolls past.
    #[tokio::test]
    async fn a_rotted_object_at_rest_is_reported_as_data_loss() {
        let tmp = TempDir::new().unwrap();
        let name = hash_of(b"what this object claims to be");
        // Filed under `name`, holding something else: rot, by construction.
        let bundle = bundle_with(tmp.path(), "backup-rotted", &[(name.as_str(), b"rotted")]);

        let found = BackupScrubService::inspect(&bundle, true).await;

        let rot = found
            .iter()
            .find(|f| f.kind == "bundle_blob_corrupted")
            .unwrap_or_else(|| panic!("expected rot, got {found:?}"));
        assert_eq!(
            rot.severity, "data_loss",
            "severity decides whether an operator is paged"
        );
        assert_eq!(rot.detail["filed_as"], serde_json::json!(name));
        assert_ne!(
            rot.detail["hashes_to"],
            serde_json::json!(name),
            "and what it hashes to NOW, which tells a one-bit flip from a \
             truncated read"
        );
    }

    /// A whole bundle is quiet. Asserted because a check that says something
    /// about everything is a check nobody reads.
    #[tokio::test]
    async fn a_sound_bundle_reports_nothing() {
        let tmp = TempDir::new().unwrap();
        let content = b"honest bytes".as_slice();
        let bundle = bundle_with(
            tmp.path(),
            "backup-sound",
            &[(hash_of(content).as_str(), content)],
        );

        let found = BackupScrubService::inspect(&bundle, true).await;
        assert!(found.is_empty(), "{found:?}");
    }

    /// `deep=false` CANNOT find rot. Stated as a test so nobody mistakes the
    /// cheap pass for a scrub — it counts objects and checks the dump's
    /// checksum, and never opens an object.
    #[tokio::test]
    async fn without_deep_the_bytes_are_never_read() {
        let tmp = TempDir::new().unwrap();
        let name = hash_of(b"what this object claims to be");
        let bundle = bundle_with(tmp.path(), "backup-rotted", &[(name.as_str(), b"rotted")]);

        let found = BackupScrubService::inspect(&bundle, false).await;
        assert!(
            found.is_empty(),
            "the structural pass cannot see rot; that is the whole cost \
             difference between the two modes: {found:?}"
        );

        // And the same bundle deep DOES report it, or the assertion above
        // would pass on a scrub that had stopped working entirely.
        let deep = BackupScrubService::inspect(&bundle, true).await;
        assert!(!deep.is_empty(), "deep must still find it");
    }

    /// An interrupted backup is `inconsistent`, not `data_loss`.
    ///
    /// The write order makes a missing manifest unambiguous — it goes in last
    /// — and the two outcomes send an operator to different places: delete and
    /// retake, versus go looking for a failing disk.
    #[tokio::test]
    async fn a_bundle_with_no_manifest_is_incomplete_not_corrupt() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("backup-interrupted");
        std::fs::create_dir_all(dir.join("blobs")).unwrap();
        std::fs::write(dir.join("dump.sql"), b"-- dump --").unwrap();

        let found = BackupScrubService::inspect(&dir, true).await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].kind, "bundle_incomplete");
        assert_eq!(found[0].severity, "inconsistent");
    }

    /// THE case `blob_referenced_count` cannot see, and the reason
    /// `blob_hash_sum` exists.
    ///
    /// The bundle holds the right NUMBER of objects and every one of them
    /// hashes to its own name, so `preflight` is satisfied and `--deep` finds
    /// nothing. But one of the objects the dump references was never copied,
    /// and a different one is there in its place — a substitution, which is
    /// what "one chunk referenced twice while another is absent" looks like
    /// from the directory's side.
    ///
    /// Ed's question. Before the sum, nothing at rest reported this.
    #[tokio::test]
    async fn a_substituted_object_is_caught_though_the_count_agrees() {
        let tmp = TempDir::new().unwrap();
        let present = b"the object that IS here".as_slice();
        let referenced = b"the object the dump actually references".as_slice();

        // The manifest's sum is taken over what the dump REFERENCES, so build
        // it from `referenced` — while the directory holds `present`.
        let mut expected = crate::infrastructure::services::hash_sum::HashSum::new();
        expected.add_hex(&hash_of(referenced));

        let bundle = bundle_with_sum(
            tmp.path(),
            "backup-substituted",
            &[(hash_of(present).as_str(), present)],
            Some(expected.to_hex()),
        );

        let reader =
            crate::infrastructure::services::backup_bundle::BundleReader::open(&bundle).unwrap();

        // The two checks that existed BEFORE the sum are both satisfied, which
        // is the whole point: the count agrees (one object, one referenced),
        // and the object present hashes to its own name so `--deep` is quiet.
        assert_eq!(
            reader.manifest().blob_count,
            reader.manifest().blob_referenced_count,
            "the count agrees"
        );
        assert!(
            reader.audit_objects().await.unwrap().is_sound(),
            "and every object present hashes to its own name, so deep is quiet"
        );

        // `preflight` is what refuses now, because the set check lives there —
        // so a RESTORE stops before it creates a database, not only a scrub.
        let refusal = reader
            .preflight(&crate::application::dtos::backup_dto::RestoreCapabilities::current())
            .expect_err("the SET does not agree");
        assert_eq!(refusal.reason(), "blob_set_mismatch", "{refusal}");

        // The sum is what notices.
        let found = BackupScrubService::inspect(&bundle, true).await;
        let set = found
            .iter()
            .find(|f| f.kind == "bundle_blob_set_mismatch")
            .unwrap_or_else(|| panic!("expected a set mismatch, got {found:?}"));
        assert_eq!(set.severity, "data_loss");
        assert_ne!(
            set.detail["expected"], set.detail["actual"],
            "both sums are reported so an operator can compare against a \
             sibling generation and tell which bundle is the odd one out"
        );
    }

    /// A bundle written before the field existed is not verifiable, and that
    /// is NOT a finding. Older bundles must stay restorable — the property
    /// `playbook1` exists to test.
    #[tokio::test]
    async fn an_older_bundle_without_the_sum_is_not_a_finding() {
        let tmp = TempDir::new().unwrap();
        let content = b"honest bytes".as_slice();
        let bundle = bundle_with_sum(
            tmp.path(),
            "backup-older",
            &[(hash_of(content).as_str(), content)],
            None,
        );

        let found = BackupScrubService::inspect(&bundle, true).await;
        assert!(
            found.is_empty(),
            "absent means not verifiable, never broken: {found:?}"
        );
    }

    /// A dump whose bytes changed under the manifest is `data_loss` too — the
    /// dump is the half that is NOT content-addressed, so its checksum is the
    /// only thing standing behind it.
    #[tokio::test]
    async fn a_tampered_dump_is_reported() {
        let tmp = TempDir::new().unwrap();
        let content = b"honest bytes".as_slice();
        let bundle = bundle_with(
            tmp.path(),
            "backup-dump",
            &[(hash_of(content).as_str(), content)],
        );
        std::fs::write(bundle.join("dump.sql"), b"-- tampered --").unwrap();

        let found = BackupScrubService::inspect(&bundle, true).await;
        let dump = found
            .iter()
            .find(|f| f.kind == "bundle_dump_corrupted")
            .unwrap_or_else(|| panic!("expected a dump finding, got {found:?}"));
        assert_eq!(dump.severity, "data_loss");
    }
}
