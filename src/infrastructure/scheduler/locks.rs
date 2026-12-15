//! Job locks — which runs may not overlap, declared by the job itself.
//!
//! §2 of `docs/plan/backup-and-restore.md`. The need arose there and the
//! mechanism is general: some jobs rewrite the bytes behind a content hash or
//! move them between backends, and anything reading the whole set while that
//! happens records facts that are false by the time it finishes.
//!
//! **Declared, not arranged.** [`JobHandler::locks`] has no default
//! implementation, unlike `is_recoverable()` and `description()` beside it —
//! those are defaulted so adoption could be incremental. The contrast is
//! deliberate: a default here means a job added in two years silently takes no
//! lock and quietly corrupts a backup manifest, which is the failure this
//! exists to prevent. Declaring `&[]` is a fine answer, with the reason on the
//! line above it; *not answering* is not, so the compiler asks.
//!
//! **Shared/exclusive, not a mutex**, because that is exactly the matrix
//! required and it needs no special cases: two backups may overlap, two
//! rewriters may not, a backup and a rewriter may not.
//!
//! **A lock is held for the lifetime of a run, pause included, and released
//! only when the run ends or is cancelled.** It records "this work is
//! incomplete", not "this work is executing" — a half-rotated backend is
//! exactly the state a backup must not copy from, and it is no safer for the
//! rotate having stopped. The unbounded hold that would otherwise reintroduce
//! is closed from the other side: the only long-lived holder that could wedge
//! the system is a paused backup, and a backup cannot pause (pausing one
//! cancels it).
//!
//! [`JobHandler::locks`]: crate::infrastructure::scheduler::handler::JobHandler::locks

use super::types::Mutates;

/// A job that holds nothing.
///
/// Named rather than a bare `&[]` for two reasons. It reads as a decision —
/// an empty literal in a diff is indistinguishable from an author who did not
/// think about it — and `grep NO_LOCK` enumerates every lock-free job, which
/// is the question anyone auditing this will actually ask.
///
/// The reason still belongs on the line above it. The compiler guarantees an
/// answer exists; only the comment makes it a considered one.
pub const NO_LOCK: &[JobLock] = &[];

/// How a run holds a resource.
///
/// Serializable because it travels inside a persisted
/// `BackendWriteLockReason::Job` — a restart has to recover not just THAT a
/// job held the gate but whether it held it exclusively.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// Many runs may hold it at once; no holder may mutate the resource.
    Shared,
    /// One holder, and no shared holders alongside it.
    Exclusive,
}

/// A resource a run holds for its lifetime.
///
/// Deliberately coarse — one global `BackendBytes` rather than one per storage
/// entry. A per-entry lock would be more precise (a rotate on `s3_prod` does
/// not really conflict with a backup of `local_main`) but it needs a runtime
/// key, which costs the two properties that make this worth having: the set is
/// `&'static`, so the registry can build the conflict matrix at boot and
/// reject an incoherent registration then rather than at 03:00, and the admin
/// surface can explain "blocked by" before any run exists. At the 10k-user
/// target there is one active backend and the precision buys nothing real.
/// Changing the signature to `fn locks(&self, args) -> Vec<JobLock>` is what
/// gives that up — do not, until something actually needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobLock {
    /// Stored blob bytes and their location. Taken `Exclusive` by anything
    /// that rewrites the object at a hash (`backend_rotate`,
    /// `backend_rechunk`) or moves objects between backends
    /// (`backend_migration`); taken `Shared` by anything that reads the whole
    /// set and records what it read, which is `backup`.
    ///
    /// NOT taken by the deleters. `backend_reclaim`, `dedup_gc` and
    /// `trash_cleanup` race a backup only over blobs orphaned during its
    /// window, and the orphan grace period covers that — pausing them would
    /// retain strictly more garbage for the same duration while adding a hold.
    BackendBytes(Access),
}

impl JobLock {
    /// The resource, ignoring how it is held. Two locks conflict only if they
    /// name the same resource.
    fn resource(self) -> Resource {
        match self {
            Self::BackendBytes(_) => Resource::BackendBytes,
        }
    }

    fn access(self) -> Access {
        match self {
            Self::BackendBytes(a) => a,
        }
    }

    /// Whether these two holds may coexist.
    ///
    /// Shared with shared on the same resource is the only coexisting pair;
    /// different resources never conflict.
    pub fn conflicts_with(self, other: Self) -> bool {
        self.resource() == other.resource()
            && !(self.access() == Access::Shared && other.access() == Access::Shared)
    }
}

/// Resource identity, stripped of access. Private: callers compare whole
/// [`JobLock`]s through [`JobLock::conflicts_with`], so there is no way to
/// compare resources while forgetting the mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resource {
    BackendBytes,
}

/// Why a run may not start yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockConflict {
    /// The job already holding the resource.
    pub held_by: String,
    /// What the candidate wanted.
    pub wanted: JobLock,
    /// What the holder has.
    pub held: JobLock,
}

impl std::fmt::Display for LockConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "blocked by {}, which holds {:?} (this run wants {:?})",
            self.held_by, self.held, self.wanted
        )
    }
}

/// Whether `candidate` may start while `active` runs hold their locks.
///
/// `active` is every run that has neither ended nor been cancelled — **paused
/// runs included**, which is the whole point: a paused rewriter has left the
/// backend half-converted, and that is the state a reader must not copy from.
///
/// Returns the first conflict rather than all of them: an operator needs
/// something to act on, and the second holder of a resource the first already
/// blocks adds nothing.
pub fn first_conflict(
    candidate: &[JobLock],
    active: &[(String, &'static [JobLock])],
) -> Option<LockConflict> {
    for wanted in candidate {
        for (holder, held_locks) in active {
            for held in *held_locks {
                if wanted.conflicts_with(*held) {
                    return Some(LockConflict {
                        held_by: holder.clone(),
                        wanted: *wanted,
                        held: *held,
                    });
                }
            }
        }
    }
    None
}

/// A declaration that cannot be satisfied, caught at registration rather than
/// at dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockDeclarationError {
    /// The same resource twice in one declaration. Harmless to hold, but it
    /// means the author listed a resource twice with different intents and
    /// one of them is wrong.
    DuplicateResource { job: String, lock: JobLock },
    /// `Mutates::Never` beside an exclusive hold. The two answer different
    /// questions — "does this change state" and "what does it hold" — but
    /// they cannot disagree: exclusive exists for rewriting bytes, and a job
    /// that only reads wants [`Access::Shared`]. Same spirit as
    /// `OnRepairOnly` paired with no `repair_description()`.
    ExclusiveButReadOnly { job: String, lock: JobLock },
}

impl std::fmt::Display for LockDeclarationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateResource { job, lock } => write!(
                f,
                "job {job} declares {lock:?} twice — a resource appears once, \
                 with one access"
            ),
            Self::ExclusiveButReadOnly { job, lock } => write!(
                f,
                "job {job} declares {lock:?} but reports Mutates::Never — an \
                 exclusive hold is for rewriting; a reader wants Shared"
            ),
        }
    }
}

/// Boot-time coherence check for one job's declaration.
///
/// Cheap, and it runs where a mistake is still a startup failure instead of a
/// 3am surprise — the reason the set is `&'static` in the first place.
pub fn validate_declaration(
    job: &str,
    locks: &'static [JobLock],
    mutates: Mutates,
) -> Result<(), LockDeclarationError> {
    for (i, a) in locks.iter().enumerate() {
        for b in &locks[i + 1..] {
            if a.resource() == b.resource() {
                return Err(LockDeclarationError::DuplicateResource {
                    job: job.to_string(),
                    lock: *a,
                });
            }
        }
        if a.access() == Access::Exclusive && mutates == Mutates::Never {
            return Err(LockDeclarationError::ExclusiveButReadOnly {
                job: job.to_string(),
                lock: *a,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::scheduler::{JobParamValue, JobRunArgs};

    const ROTATE: &[JobLock] = &[JobLock::BackendBytes(Access::Exclusive)];
    const BACKUP: &[JobLock] = &[JobLock::BackendBytes(Access::Shared)];
    const NONE: &[JobLock] = &[];

    fn active(name: &str, locks: &'static [JobLock]) -> Vec<(String, &'static [JobLock])> {
        vec![(name.to_string(), locks)]
    }

    /// The matrix the design exists for, asserted as a whole so a change to
    /// one cell cannot pass by matching a different cell's expectation.
    #[test]
    fn the_conflict_matrix() {
        let cases: &[(&str, &[JobLock], &[JobLock], bool)] = &[
            ("two backups may overlap", BACKUP, BACKUP, false),
            ("two rewriters may not", ROTATE, ROTATE, true),
            ("backup blocked by rewriter", BACKUP, ROTATE, true),
            ("rewriter blocked by backup", ROTATE, BACKUP, true),
            ("a lockless job never blocks", NONE, ROTATE, false),
            ("nothing blocks a lockless job", ROTATE, NONE, false),
        ];
        for (label, candidate, holder, expect_conflict) in cases {
            let holder: &'static [JobLock] = match *holder {
                h if h == ROTATE => ROTATE,
                h if h == BACKUP => BACKUP,
                _ => NONE,
            };
            let got = first_conflict(candidate, &active("holder", holder)).is_some();
            assert_eq!(got, *expect_conflict, "{label}");
        }
    }

    /// Paused runs still hold. A rewriter that stopped half-way has left the
    /// backend in the exact state a reader must not copy from, so "active"
    /// means "not ended and not cancelled" rather than "currently executing".
    /// The caller decides what goes in `active`; this test pins the intent so
    /// a future caller filtering paused runs out has to argue with it.
    /// The case the `args` parameter exists for: one job, two modes, two
    /// different holds. A consistency tenant reads the corpus in discovery and
    /// rewrites it under `?repair=true`, so an arg-independent answer cannot
    /// be right for both — which is exactly what a boolean had to be.
    #[test]
    fn a_job_may_need_a_different_lock_per_mode() {
        const EXCLUSIVE: &[JobLock] = &[JobLock::BackendBytes(Access::Exclusive)];
        const SHARED: &[JobLock] = &[JobLock::BackendBytes(Access::Shared)];

        fn modal_locks(args: &JobRunArgs) -> &'static [JobLock] {
            if args.get_bool("repair") {
                EXCLUSIVE
            } else {
                SHARED
            }
        }

        let discovery = JobRunArgs::default();
        let repair = JobRunArgs::new(
            [("repair".to_string(), JobParamValue::Boolean(true))]
                .into_iter()
                .collect(),
        );
        let backup = vec![("backup".to_string(), SHARED)];

        assert_eq!(
            first_conflict(modal_locks(&discovery), &backup),
            None,
            "two readers must overlap — deferring a discovery-only run while a \
             backup reads is the over-restriction a single boolean forced"
        );
        assert!(
            first_conflict(modal_locks(&repair), &backup).is_some(),
            "a repair run rewrites the corpus, so it must not run alongside a \
             backup reading it"
        );
    }

    /// `NO_LOCK` is a real answer and must behave like one: a lockless job is
    /// neither blocked nor blocking.
    #[test]
    fn no_lock_neither_blocks_nor_is_blocked() {
        let holder = vec![("backend_rotate".to_string(), ROTATE)];
        assert_eq!(first_conflict(NO_LOCK, &holder), None);
        let lockless = vec![("session_cleanup".to_string(), NO_LOCK)];
        assert_eq!(first_conflict(ROTATE, &lockless), None);
    }

    #[test]
    fn a_paused_holder_still_blocks() {
        let conflict = first_conflict(BACKUP, &active("backend_rotate", ROTATE))
            .expect("a paused rotate must still block a backup");
        assert_eq!(conflict.held_by, "backend_rotate");
        assert!(
            conflict.to_string().contains("blocked by backend_rotate"),
            "the message names the holder so an operator can act: {conflict}"
        );
    }

    #[test]
    fn an_unrelated_holder_does_not_block() {
        assert_eq!(first_conflict(ROTATE, &active("dedup_gc", NONE)), None);
    }

    #[test]
    fn a_duplicate_resource_is_a_declaration_error() {
        const DOUBLE: &[JobLock] = &[
            JobLock::BackendBytes(Access::Shared),
            JobLock::BackendBytes(Access::Exclusive),
        ];
        let err =
            validate_declaration("confused_job", DOUBLE, Mutates::Always).expect_err("must reject");
        assert!(err.to_string().contains("twice"), "{err}");
    }

    /// The cross-check against `Mutates`: the two answer different questions
    /// and may not disagree. A job claiming it never changes state while
    /// taking an exclusive hold has one of the two wrong, and finding out at
    /// boot beats finding out from a bundle with a false manifest.
    #[test]
    fn exclusive_contradicts_mutates_never() {
        let err = validate_declaration("confused_rotate", ROTATE, Mutates::Never)
            .expect_err("must reject");
        assert!(err.to_string().contains("Mutates::Never"), "{err}");
        // The same hold is fine for a job that admits it rewrites, and for one
        // that rewrites only under ?repair=true.
        assert_eq!(
            validate_declaration("backend_rotate", ROTATE, Mutates::Always),
            Ok(())
        );
        assert_eq!(
            validate_declaration("backend_rechunk", ROTATE, Mutates::OnRepairOnly),
            Ok(())
        );
    }

    #[test]
    fn a_sane_declaration_validates() {
        assert_eq!(
            validate_declaration("backup", BACKUP, Mutates::Never),
            Ok(())
        );
        assert_eq!(
            validate_declaration("dedup_gc", NONE, Mutates::Always),
            Ok(())
        );
    }
}
