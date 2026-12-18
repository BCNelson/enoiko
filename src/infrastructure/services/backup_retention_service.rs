//! §5 — retention: how many generations stay at the destination.
//!
//! Whole generations, by age AND count, never by blob. Deleting by blob is
//! what a shared pool would have required, and §5 rejected that: link counts
//! already answer reachability, so removing a generation directory frees its
//! bytes once the last link to each object is gone — atomically, by machinery
//! fifty years old. This job therefore does no ref-counting of its own, and
//! that absence is the design rather than an omission.
//!
//! # Read-only until asked
//!
//! `Mutates::OnRepairOnly`, and the opt-in is spelled `repair` like every
//! other job here rather than a bespoke `apply`. One vocabulary: discovery by
//! default, mutation behind an explicit flag. A scheduled run with no flag
//! reports what it WOULD remove, every time, which is the only way an operator
//! can see a policy's effect before trusting it with their backups.
//!
//! # What it refuses to delete, whatever the policy says
//!
//! - **the only generation.** A policy that empties the destination is a
//!   policy misconfigured, and the cost of being wrong is total.
//! - **anything a scrub flagged `data_loss`.** The broken generation is
//!   evidence: an operator deciding whether their backups are sound needs to
//!   look at it, and deleting the proof is how "we think it was corrupt" ends
//!   an incident review.
//! - **everything, if the newest retained generation does not verify.** The
//!   point of keeping N is that one of them is good. Removing older copies
//!   while the newest is broken is the single worst order of operations
//!   available, so verification comes first and a failure stops the deletion
//!   instead of following it.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::json;
use sqlx::PgPool;
use std::sync::Arc;

use crate::application::dtos::backup_dto::RestoreCapabilities;
use crate::infrastructure::scheduler::{
    JobLock, JobParam, JobRunArgs, JobStore, Mutates, ProgressKind, RecoverableJobHandler,
    RunOutcome, RunStatus,
};
use crate::infrastructure::services::backup_bundle::{BundleReader, MANIFEST_FILE};

/// One generation at the destination, and what the policy decided about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    pub dir: PathBuf,
    pub name: String,
    /// Taken from the directory NAME, which ends in a UTC timestamp — not from
    /// the filesystem, whose mtime a copy or a restore would rewrite.
    pub taken_at: Option<chrono::DateTime<chrono::Utc>>,
    /// A manifest means the backup finished. One without is an interrupted
    /// write, and the FIRST thing retention should be willing to remove.
    pub finished: bool,
}

pub struct BackupRetentionService {
    destination: PathBuf,
    /// For the scrub's findings — "has anything reported `data_loss` against
    /// this generation?" is a question only the database can answer, since the
    /// findings outlive the run that produced them.
    pool: Arc<PgPool>,
}

impl BackupRetentionService {
    pub fn new(destination: PathBuf, pool: Arc<PgPool>) -> Self {
        Self { destination, pool }
    }

    /// The timestamp a generation's directory name ends with.
    ///
    /// `backup-<version>-<YYYYMMDDTHHMMSSZ>`, and the VERSION contains dashes
    /// (`0.10.2-test1-91-g2472f2de5`), so the timestamp is the last
    /// `-`-separated field rather than the third. Parsed from the name because
    /// that is what the backup wrote; mtime is whatever the last `cp`, restore
    /// or rsync left behind.
    pub fn taken_at(name: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        let stamp = name.rsplit('-').next()?;
        let naive = chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%SZ").ok()?;
        Some(naive.and_utc())
    }

    /// Every generation at the destination, oldest first.
    pub fn generations(&self) -> std::io::Result<Vec<Generation>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.destination)? {
            let dir = entry?.path();
            if !dir.is_dir() {
                continue;
            }
            let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("backup-") {
                continue;
            }
            out.push(Generation {
                taken_at: Self::taken_at(name),
                finished: dir.join(MANIFEST_FILE).is_file(),
                name: name.to_string(),
                dir,
            });
        }
        // By name, which is by time: the stamp is the last field and zero
        // padded. A generation whose name does not parse still sorts
        // sensibly, because the prefix is the version.
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Which generations the policy would remove, oldest first.
    ///
    /// Pure, and separated from the deleting for the same reason the scrub's
    /// `inspect` is separated from its recording: the DECISION is what is worth
    /// testing, and a test for it should not need a destination, a database or
    /// a job store.
    ///
    /// `keep_count` and `keep_days` are a UNION, not an intersection. A long
    /// quiet period must not empty the destination: with `keep_days` alone,
    /// three months without a backup leaves nothing at all, and the last good
    /// generation is exactly what you want after three months of inattention.
    pub fn plan(
        generations: &[Generation],
        keep_count: usize,
        keep_days: i64,
        now: chrono::DateTime<chrono::Utc>,
        blocked: &[String],
    ) -> RetentionPlan {
        let cutoff = now - chrono::Duration::days(keep_days.max(0));
        let total = generations.len();

        let mut retain = Vec::new();
        let mut remove = Vec::new();
        let mut kept_as_evidence = Vec::new();

        for (index_from_oldest, candidate) in generations.iter().enumerate() {
            // Newest N: position from the END.
            let from_newest = total - 1 - index_from_oldest;
            let within_count = from_newest < keep_count;
            let within_age = candidate.taken_at.map(|t| t >= cutoff).unwrap_or(
                // A name that does not parse cannot be aged out. Keeping it is
                // the conservative answer and makes the oddity visible instead
                // of quietly deleting something nobody can date.
                true,
            );

            if blocked.contains(&candidate.name) {
                kept_as_evidence.push(candidate.clone());
                retain.push(candidate.clone());
            } else if within_count || within_age {
                retain.push(candidate.clone());
            } else {
                remove.push(candidate.clone());
            }
        }

        // Never empty the destination, whatever the arithmetic said.
        if retain.is_empty() && !remove.is_empty() {
            let rescued = remove.pop().expect("non-empty");
            retain.push(rescued);
        }

        RetentionPlan {
            retain,
            remove,
            kept_as_evidence,
        }
    }

    /// Generations a scrub has reported `data_loss` against.
    ///
    /// Read from `jobs.run_findings` rather than from this run's store: the
    /// findings belong to the SCRUB's runs and outlive them, which is the whole
    /// reason they are persisted.
    async fn blocked_generations(&self) -> Result<Vec<String>, sqlx::Error> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT detail->>'bundle'
               FROM jobs.run_findings
              WHERE severity = 'data_loss'
                AND detail->>'bundle' IS NOT NULL",
        )
        .fetch_all(self.pool.as_ref())
        .await?;
        Ok(rows.into_iter().map(|(b,)| b).collect())
    }
}

/// What [`BackupRetentionService::plan`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionPlan {
    pub retain: Vec<Generation>,
    /// Oldest first, which is also the order they must be deleted in.
    pub remove: Vec<Generation>,
    /// Retained only because a scrub flagged them — reported separately so an
    /// operator sees that the policy WOULD have removed them.
    pub kept_as_evidence: Vec<Generation>,
}

#[async_trait]
impl RecoverableJobHandler for BackupRetentionService {
    fn name(&self) -> &str {
        "backup_retention"
    }

    fn description(&self) -> &'static str {
        "Report which backup generations the retention policy would remove. \
         Deletes them only under `repair=true`. Keeps the newest `keep_count` \
         and anything newer than `keep_days`, never the only generation, and \
         never one a scrub has flagged."
    }

    fn repair_description(&self) -> Option<&'static str> {
        Some(
            "Delete the generations a plain run lists. Irreversible: a deleted \
             generation is gone, and the objects it held go with it once no \
             other generation links them.",
        )
    }

    fn mutates(&self) -> Mutates {
        Mutates::OnRepairOnly
    }

    /// None. It removes directories at the DESTINATION, which is not the live
    /// backend — nothing here competes with `backend_reclaim` or a migration.
    fn locks(&self, _args: &JobRunArgs) -> &'static [JobLock] {
        &[]
    }

    fn parameters(&self) -> &'static [JobParam] {
        const PARAMS: &[JobParam] = &[
            JobParam::number(
                "keep_count",
                7,
                "Keep this many of the newest generations, whatever their age.",
            ),
            JobParam::number(
                "keep_days",
                30,
                "Keep every generation newer than this many days, whatever the \
                 count. UNION with keep_count, so a long gap between backups \
                 cannot empty the destination.",
            ),
            JobParam::boolean(
                "repair",
                false,
                "Actually delete. Off by default — a plain run reports what it \
                 would remove, which is the only way to see a policy's effect \
                 before trusting it with backups.",
            ),
        ];
        PARAMS
    }

    fn progress_kind(&self) -> ProgressKind {
        ProgressKind::Count
    }

    async fn count_total(&self) -> Option<u64> {
        self.generations().ok().map(|g| g.len() as u64)
    }

    async fn run_resumable(
        &self,
        store: &dyn JobStore,
        args: &JobRunArgs,
        _resume_cursor: Option<Vec<u8>>,
    ) -> RunOutcome {
        let keep_count = args.get_number("keep_count", 7).max(0) as usize;
        let keep_days = args.get_number("keep_days", 30);
        let repair = args.get_bool("repair");

        let generations = match self.generations() {
            Ok(g) => g,
            Err(e) => {
                return RunOutcome::Failed {
                    message: format!("listing {}: {e}", self.destination.display()),
                };
            }
        };

        let blocked = match self.blocked_generations().await {
            Ok(b) => b,
            Err(e) => {
                // Refuse rather than proceed: not knowing which generations a
                // scrub flagged is exactly the state in which deleting one is
                // unsafe.
                return RunOutcome::Failed {
                    message: format!(
                        "reading scrub findings: {e}. Refusing to plan deletions \
                         without knowing which generations are flagged."
                    ),
                };
            }
        };

        let plan = Self::plan(
            &generations,
            keep_count,
            keep_days,
            chrono::Utc::now(),
            &blocked,
        );

        // Verify the newest RETAINED generation before removing anything older.
        //
        // Deleting older copies while the newest is broken is the worst
        // available order of operations, and the whole reason to keep N is that
        // one of them is good. Cheap: structure, the set and the dump's
        // checksum, no bytes read.
        if !plan.remove.is_empty() {
            match plan.retain.last() {
                Some(newest) => {
                    let verdict = BundleReader::open(&newest.dir)
                        .and_then(|r| r.preflight(&RestoreCapabilities::current()));
                    if let Err(e) = verdict {
                        tracing::error!(
                            target: "audit",
                            event = "backup_retention.refused",
                            reason = "newest_retained_does_not_verify",
                            generation = %newest.name,
                            error = %e,
                            "👮🏻‍♂️ refusing to delete older generations: the newest \
                             retained one does not verify"
                        );
                        return RunOutcome::Failed {
                            message: format!(
                                "the newest retained generation `{}` does not verify ({e}). \
                                 Nothing was deleted — removing older copies while the newest \
                                 is broken is the one thing retention must never do.",
                                newest.name
                            ),
                        };
                    }
                }
                None => {
                    return RunOutcome::Failed {
                        message: "nothing would be retained; refusing to delete".to_string(),
                    };
                }
            }
        }

        let mut deleted = 0u64;
        let mut freed_bytes = 0u64;
        for candidate in &plan.remove {
            if let Ok(RunStatus::CancelRequested) = store.status().await {
                return RunOutcome::Paused { cursor: Vec::new() };
            }

            if !repair {
                tracing::info!(
                    target: "audit",
                    event = "backup_retention.would_remove",
                    generation = %candidate.name,
                    finished = candidate.finished,
                    "🗑 would remove `{}` (dry run — pass repair=true to delete)",
                    candidate.name
                );
                continue;
            }

            // Size BEFORE removal, and it is the LOGICAL size: linked objects
            // are counted here but freed only when the last generation holding
            // them goes, so this number is an upper bound on what the
            // filesystem actually reclaims. Said in the field name rather than
            // left for someone to discover from a `df` that did not move.
            let size = dir_size(&candidate.dir);
            match std::fs::remove_dir_all(&candidate.dir) {
                Ok(()) => {
                    deleted += 1;
                    freed_bytes += size;
                    tracing::info!(
                        target: "audit",
                        event = "backup_retention.removed",
                        generation = %candidate.name,
                        logical_bytes = size,
                        "🗑 removed generation `{}`",
                        candidate.name
                    );
                }
                Err(e) => {
                    return RunOutcome::Failed {
                        message: format!("removing `{}`: {e}", candidate.name),
                    };
                }
            }

            if let Err(e) = store.checkpoint(Vec::new(), 1).await {
                return RunOutcome::Failed {
                    message: format!("checkpointing after `{}`: {e}", candidate.name),
                };
            }
        }

        // RETURNED, not written through `store.merge_stats` — that one is
        // engine-only and its doc says so. A handler reports by handing the
        // map back with its outcome, and calling the setter instead left every
        // number invisible while the run still said "completed".
        let stats = json!({
                "generations":      generations.len(),
                "retained":         plan.retain.len(),
                "removable":        plan.remove.len(),
                "deleted":          deleted,
                "logical_bytes":    freed_bytes,
                "kept_as_evidence": plan.kept_as_evidence.iter().map(|g| &g.name).collect::<Vec<_>>(),
                "repair":           repair,
                "keep_count":       keep_count,
                "keep_days":        keep_days,
        });

        RunOutcome::Completed {
            extra_stats: stats.as_object().cloned().unwrap_or_default(),
        }
    }
}

/// Bytes under a directory. Best-effort: a file that vanishes mid-walk is not
/// worth failing a retention run over.
fn dir_size(dir: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            total += dir_size(&path);
        } else if let Ok(meta) = entry.metadata() {
            total += meta.len();
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(day: u32) -> chrono::DateTime<chrono::Utc> {
        chrono::NaiveDate::from_ymd_opt(2026, 1, day)
            .unwrap()
            .and_hms_opt(3, 0, 0)
            .unwrap()
            .and_utc()
    }

    /// A generation as the destination would hold it: the name carries the
    /// timestamp, because that is what `bundle_dir_name` writes and what
    /// `taken_at` reads back.
    fn generation(day: u32) -> Generation {
        let name = format!(
            "backup-0.10.2-test1-91-g2472f2de5-{}",
            at(day).format("%Y%m%dT%H%M%SZ")
        );
        Generation {
            dir: PathBuf::from("/tmp/dest").join(&name),
            taken_at: BackupRetentionService::taken_at(&name),
            finished: true,
            name,
        }
    }

    /// The timestamp is the LAST `-`-separated field, not the third: the
    /// version contains dashes of its own, and a parser that counted fields
    /// would read `test1` as a date and silently date every generation to
    /// None — which, because an undateable generation is kept, would make
    /// retention a no-op that looks like it works.
    #[test]
    fn the_timestamp_comes_from_the_end_of_the_name() {
        let parsed =
            BackupRetentionService::taken_at("backup-0.10.2-test1-91-g2472f2de5-20261218T120915Z");
        assert_eq!(
            parsed.map(|t| t.to_rfc3339()),
            Some("2026-12-18T12:09:15+00:00".to_string())
        );

        // Not a bundle name, and not a panic.
        assert_eq!(BackupRetentionService::taken_at("backup-nonsense"), None);
        assert_eq!(BackupRetentionService::taken_at(""), None);
    }

    /// count and age are a UNION, and the union is the point.
    ///
    /// With `keep_days` alone, a quiet period deletes everything: three months
    /// without a backup and the destination is empty, when the last good
    /// generation is precisely what three months of inattention calls for.
    /// With `keep_count` alone, a burst of hourly backups throws away last
    /// week. Each covers the other's failure.
    #[test]
    fn count_and_age_are_a_union() {
        // Ten daily generations, "now" a day after the last.
        let generations: Vec<_> = (1..=10).map(generation).collect();
        let now = at(11);

        // Age alone would keep days 9-10; count alone the newest 2. The union
        // keeps the newest 2 — same answer here, which is why the next case
        // matters.
        let plan = BackupRetentionService::plan(&generations, 2, 2, now, &[]);
        assert_eq!(plan.retain.len(), 2);
        assert_eq!(plan.remove.len(), 8);

        // Now the generations are OLD: everything is outside `keep_days`, and
        // only `keep_count` stands between the policy and an empty
        // destination.
        let much_later = at(11) + chrono::Duration::days(365);
        let plan = BackupRetentionService::plan(&generations, 3, 30, much_later, &[]);
        assert_eq!(
            plan.retain.len(),
            3,
            "age retained nothing; count must still keep 3"
        );

        // And the reverse: a generous age window keeps more than the count.
        let plan = BackupRetentionService::plan(&generations, 2, 3650, now, &[]);
        assert_eq!(
            plan.retain.len(),
            10,
            "count would have kept 2; age keeps them all"
        );
        assert!(plan.remove.is_empty());
    }

    /// Never empty the destination, whatever the arithmetic says.
    ///
    /// `keep_count=0` with everything aged out is a policy misconfigured, and
    /// the cost of obeying it is total. The newest survives.
    #[test]
    fn the_last_generation_is_never_removed() {
        let generations: Vec<_> = (1..=3).map(generation).collect();
        let much_later = at(4) + chrono::Duration::days(365);

        let plan = BackupRetentionService::plan(&generations, 0, 0, much_later, &[]);
        assert_eq!(plan.retain.len(), 1, "one must survive: {plan:?}");
        assert_eq!(
            plan.retain[0].name, generations[2].name,
            "and it is the NEWEST"
        );
        assert_eq!(plan.remove.len(), 2);
    }

    /// A generation a scrub flagged is evidence, and evidence is not deleted.
    ///
    /// An operator deciding whether their backups are sound needs to look at
    /// the broken one; deleting the proof is how "we think it was corrupt"
    /// ends an incident review. Reported separately so they can see the policy
    /// WOULD have removed it.
    #[test]
    fn a_flagged_generation_is_kept_as_evidence() {
        let generations: Vec<_> = (1..=5).map(generation).collect();
        let much_later = at(6) + chrono::Duration::days(365);
        let flagged = generations[0].name.clone();

        let blocked = [flagged.clone()];
        let plan = BackupRetentionService::plan(&generations, 1, 0, much_later, &blocked);

        assert!(
            plan.remove.iter().all(|g| g.name != flagged),
            "the flagged one must not be removed: {plan:?}"
        );
        assert_eq!(
            plan.kept_as_evidence
                .iter()
                .map(|g| &g.name)
                .collect::<Vec<_>>(),
            vec![&flagged],
            "and it must be reported as kept-as-evidence, not silently retained"
        );
    }

    /// Removals come back oldest first, which is the order they must happen
    /// in: a run interrupted halfway has then deleted the least valuable end.
    #[test]
    fn removals_are_ordered_oldest_first() {
        let generations: Vec<_> = (1..=5).map(generation).collect();
        let much_later = at(6) + chrono::Duration::days(365);

        let plan = BackupRetentionService::plan(&generations, 1, 0, much_later, &[]);
        let names: Vec<_> = plan.remove.iter().map(|g| g.name.clone()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "oldest first");
        assert_eq!(names[0], generations[0].name);
    }

    /// An undateable generation is KEPT. Conservative on purpose: deleting
    /// something nobody can date is worse than keeping clutter, and keeping it
    /// makes the oddity visible.
    #[test]
    fn a_generation_with_an_unparseable_name_is_kept() {
        let odd = Generation {
            dir: PathBuf::from("/tmp/dest/backup-handmade"),
            name: "backup-handmade".to_string(),
            taken_at: None,
            finished: true,
        };
        let generations = vec![odd.clone(), generation(9), generation(10)];
        let much_later = at(11) + chrono::Duration::days(365);

        let plan = BackupRetentionService::plan(&generations, 1, 0, much_later, &[]);
        assert!(
            plan.retain.iter().any(|g| g.name == odd.name),
            "undateable must be retained: {plan:?}"
        );
    }
}
