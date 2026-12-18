//! §7 — the restore exercise.
//!
//! *Exercice de restauration*: a scheduled, unpromoted restore of a REAL
//! bundle, so the first time anyone runs the recovery path is not during the
//! incident it exists for.
//!
//! # What nothing else proves
//!
//! Everything built around this one proves something narrower. §4's fixtures
//! prove a SYNTHETIC bundle of a few KB survives a newer binary. §6's scrub
//! proves the stored bytes are intact. Neither ever runs `pg_restore`, so
//! three failure modes stay invisible until the worst day:
//!
//! - **`pg_restore` failing on something environmental** — a missing extension
//!   (`pg_trgm`, `ltree`), an absent role, a collation-version mismatch
//!   between the PostgreSQL that dumped and the one restoring.
//! - **Migrations not applying** on top of the restored schema.
//! - **A hole the scrub is structurally blind to:** it verifies the blobs that
//!   are IN the bundle and says nothing about a blob the dump REFERENCES and
//!   the copy missed. Every present object hashes correctly, the scrub is
//!   green, and the restore fails. `verify` is what catches that, and it only
//!   runs against a restored database.
//!
//! # The real path, minus the promote
//!
//! ```text
//! restore  →  migrate  →  verify  →  ┬─ promote    (recovery)
//!                                    └─ teardown   (exercise)
//! ```
//!
//! Not a second implementation and not a drill mode: it calls the same
//! `RestoreService` an operator calls, which already stops before promotion.
//! An incident is then the exercise plus one command, run by someone who has
//! watched the first four steps succeed every night — the same reasoning that
//! deleted `scripts/backup.sh` in §0 rather than keeping it alongside.
//!
//! Nothing is mutated before a promote that never comes, so it carries no risk
//! to the live instance, and the only extra code is the teardown.
//!
//! # Newest and oldest, because they fail differently
//!
//! Newest answers "is today's backup restorable". Oldest answers the question
//! an operator actually asks after unnoticed corruption — and it is the
//! generation whose format has had the longest to drift from the current
//! binary. §7 decision 4; `generation=oldest` is how.
//!
//! # Not yet: sample reads through the API
//!
//! §7 decision 3 wants N files read back through the real API and compared
//! against the manifest, because the gate proves every row points at a blob
//! that EXISTS and hashes correctly while saying nothing about whether a
//! migration mangled the metadata. That needs a server booted against the
//! restored pair, which a job cannot do — `tests/backup/chain.sh` is that test
//! for the synthetic scenario. Recorded as the gap it is rather than quietly
//! dropped.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::json;

use crate::application::dtos::backup_dto::RestoreCapabilities;
use crate::infrastructure::scheduler::{
    JobLock, JobParam, JobRunArgs, JobStore, Mutates, ProgressKind, RecoverableJobHandler,
    RunOutcome,
};
use crate::infrastructure::services::backup_bundle::MANIFEST_FILE;
use crate::infrastructure::services::restore_service::RestoreService;

pub struct BackupExerciseService {
    destination: PathBuf,
    /// `postgres://…/postgres` — CREATE and DROP DATABASE cannot be issued
    /// from inside the database they target.
    admin_url: String,
}

impl BackupExerciseService {
    pub fn new(destination: PathBuf, admin_url: String) -> Self {
        Self {
            destination,
            admin_url,
        }
    }

    /// Finished generations at the destination, oldest first.
    ///
    /// Unfinished ones are skipped: a bundle without a manifest is an
    /// interrupted write, and failing an exercise on one would report a
    /// problem with the backup that the backup already knows about.
    fn generations(&self) -> std::io::Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.destination)? {
            let dir = entry?.path();
            let is_bundle = dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("backup-"));
            if dir.is_dir() && is_bundle && dir.join(MANIFEST_FILE).is_file() {
                out.push(dir);
            }
        }
        out.sort();
        Ok(out)
    }

    /// A throwaway database name for one exercise.
    ///
    /// `exercise_` so it is obvious in `\l` what it is and that it is safe to
    /// drop; the timestamp so two runs cannot collide and a leftover names the
    /// run that left it.
    fn scratch_name() -> String {
        format!(
            "enoiko_exercise_{}",
            chrono::Utc::now().format("%Y%m%d_%H%M%S")
        )
    }
}

#[async_trait]
impl RecoverableJobHandler for BackupExerciseService {
    fn name(&self) -> &str {
        "backup_exercise"
    }

    fn description(&self) -> &'static str {
        "Restore a real bundle into a throwaway database, verify it, and tear it \
         down. Proves the recovery path works before an incident needs it — the \
         scrub reads bytes and never runs pg_restore."
    }

    /// Nothing. It reads a bundle at the destination and writes only to a
    /// database it created and will drop.
    fn locks(&self, _args: &JobRunArgs) -> &'static [JobLock] {
        &[]
    }

    /// It creates and drops a database of its own, and touches neither the
    /// live database nor the live backend. `Never` is about the INSTANCE's
    /// state, which is what an operator reading the job list is asking about.
    fn mutates(&self) -> Mutates {
        Mutates::Never
    }

    fn parameters(&self) -> &'static [JobParam] {
        const PARAMS: &[JobParam] = &[
            JobParam::enumerated(
                "generation",
                // `allowed` BEFORE `default` — the order the constructor
                // takes, not the order it reads in prose.
                &["newest", "oldest"],
                "newest",
                "Which generation to exercise. `newest` answers \"is today's \
                 backup restorable\"; `oldest` answers the question an operator \
                 actually asks after unnoticed corruption, against the format \
                 that has had the longest to drift.",
            ),
            JobParam::boolean(
                "keep",
                false,
                "Leave the restored database in place instead of dropping it. \
                 For inspecting a failure by hand — a failed run keeps it \
                 anyway.",
            ),
        ];
        PARAMS
    }

    fn progress_kind(&self) -> ProgressKind {
        ProgressKind::Count
    }

    async fn run_resumable(
        &self,
        store: &dyn JobStore,
        args: &JobRunArgs,
        _resume_cursor: Option<Vec<u8>>,
    ) -> RunOutcome {
        let which = args.get_str("generation").unwrap_or("newest").to_string();
        let keep = args.get_bool("keep");

        let generations = match self.generations() {
            Ok(g) => g,
            Err(e) => {
                return RunOutcome::Failed {
                    message: format!("listing {}: {e}", self.destination.display()),
                };
            }
        };

        let Some(bundle) = (match which.as_str() {
            "oldest" => generations.first(),
            _ => generations.last(),
        }) else {
            // No bundle is not a failure of the exercise — it is a statement
            // about the destination, and reporting it as a broken restore
            // would send an operator looking in the wrong place.
            let _ = store
                .record_finding(
                    "exercise_no_bundle",
                    "inconsistent",
                    None,
                    json!({
                        "destination": self.destination.display().to_string(),
                        "reason": "no finished generation to exercise",
                    }),
                )
                .await;
            return RunOutcome::Completed {
                extra_stats: json!({ "exercised": 0 })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            };
        };

        let name = bundle
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let target = Self::scratch_name();
        let service = RestoreService::new(self.admin_url.clone());

        tracing::info!(
            target: "audit",
            event = "backup_exercise.started",
            generation = %name,
            which = %which,
            target_database = %target,
            "🧯 exercising a restore of `{name}` into `{target}`"
        );

        // ── restore + migrate ────────────────────────────────────────
        let report = match service
            .prepare(bundle, &target, &RestoreCapabilities::current())
            .await
        {
            Ok(r) => r,
            Err(e) => {
                // THE finding this job exists for. `data_loss` because a
                // bundle that will not restore is a backup that does not
                // exist, whatever the scrub says about its bytes.
                let _ = store
                    .record_finding(
                        "exercise_restore_failed",
                        "data_loss",
                        None,
                        json!({
                            "generation": name,
                            "which": which,
                            "target_database": target,
                            "error": e.to_string(),
                        }),
                    )
                    .await;
                tracing::error!(
                    target: "audit",
                    event = "backup_exercise.restore_failed",
                    generation = %name,
                    target_database = %target,
                    error = %e,
                    "🧯 a real bundle did not restore"
                );
                return RunOutcome::Failed {
                    message: format!(
                        "`{name}` did not restore: {e}. Nothing was promoted; a green \
                         database is left in place only if the failure came AFTER one \
                         was created."
                    ),
                };
            }
        };
        let _ = store.checkpoint(Vec::new(), 1).await;

        // ── verify ───────────────────────────────────────────────────
        //
        // This is the step the scrub cannot do: it compares the RESTORED
        // database's referenced blobs against the bundle's objects, which is
        // the only way to catch a blob the dump references and the copy
        // missed.
        let verdict = service.verify(&target, bundle).await;
        let outcome = match &verdict {
            Ok(v) if v.promotable() => Ok(v),
            Ok(v) => {
                let _ = store
                    .record_finding(
                        "exercise_not_promotable",
                        "data_loss",
                        None,
                        json!({
                            "generation": name,
                            "missing_blobs": v.missing.len(),
                            "referenced": v.referenced,
                            "pending_migrations": v.pending_migrations,
                            "examples": v.missing.iter().take(5).collect::<Vec<_>>(),
                        }),
                    )
                    .await;
                Err(format!(
                    "`{name}` restored but is NOT promotable: {} referenced blob(s) \
                     missing, {} migration(s) unapplied",
                    v.missing.len(),
                    v.pending_migrations
                ))
            }
            Err(e) => {
                let _ = store
                    .record_finding(
                        "exercise_verify_failed",
                        "data_loss",
                        None,
                        json!({ "generation": name, "error": e.to_string() }),
                    )
                    .await;
                Err(format!("verifying `{name}`: {e}"))
            }
        };

        // ── teardown ─────────────────────────────────────────────────
        //
        // Dropped on success, KEPT on failure: a green database that would not
        // verify is the evidence, and an operator cannot examine what this job
        // already deleted. `keep=true` keeps it either way.
        let dropped = if keep || outcome.is_err() {
            false
        } else {
            match service.drop_database(&target).await {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!(
                        target: "audit",
                        event = "backup_exercise.teardown_failed",
                        target_database = %target,
                        error = %e,
                        "🧯 the exercise verified but its database could not be dropped"
                    );
                    false
                }
            }
        };

        let stats = json!({
            "exercised":         1,
            "generation":        name,
            "which":             which,
            "target_database":   target,
            "bundle_head":       report.bundle_head,
            "migrations_applied": report.migrations_applied,
            "referenced_blobs":  verdict.as_ref().map(|v| v.referenced).unwrap_or(0),
            "database_dropped":  dropped,
        });

        match outcome {
            Ok(_) => {
                tracing::info!(
                    target: "audit",
                    event = "backup_exercise.passed",
                    generation = %name,
                    target_database = %target,
                    dropped,
                    "🧯 `{name}` restored, verified, and was torn down"
                );
                RunOutcome::Completed {
                    extra_stats: stats.as_object().cloned().unwrap_or_default(),
                }
            }
            Err(message) => RunOutcome::Failed { message },
        }
    }
}

/// Where the exercise reads from, for the registration site.
pub fn destination_of(config_destination: &Path) -> PathBuf {
    config_destination.to_path_buf()
}
