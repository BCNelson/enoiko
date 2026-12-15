//! Global backend write-lock gate.
//!
//! One primitive, several reasons. When ANY of migration / backup /
//! rotation / an external op holds it, two things change app-wide:
//!
//! 1. User writes are refused by [`PgAclEngine`] (AuthZ reads the
//!    atomic fast-path and returns `AccessDenied` for every mutating
//!    permission check).
//! 2. Background jobs that touch the storage backend
//!    (`backend_reclaim`, `backend_rechunk`, `backend_rotate`,
//!    `thumb_attached_import`, `thumb_derived_import`,
//!    `transcode_import`, `satellites_consistency`) defer their next
//!    tick instead of running. The scheduler prologue reads the gate
//!    on dispatch; a deferred tick records a `job.deferred`
//!    `JobOutcome::Ok` with `extra.reason = "backend_write_locked"`
//!    and advances `next_run_at` by one interval.
//!
//! The design doc behind this lives inline with the field doc on
//! [`BackendWriteLockReason`] — one place per variant, nowhere else.
//!
//! Historical note: a predecessor single-purpose `Arc<AtomicBool>`
//! called `migration_readonly` served the migration case only. This
//! gate subsumes that bool: the inner `fast_path` atomic is still
//! kept as the AuthZ hot-path reader (AuthZ runs on every request,
//! taking a `RwLock` there would be a measurable regression), but
//! the atomic is now driven BY the gate's acquire/release — not
//! poked directly.
//!
//! The DB persistence shape stays backward-compatible: the existing
//! `admin_settings.storage.migration_readonly` text key continues to
//! be read at boot and seeded as `Migration { source: "legacy",
//! target: "legacy" }` when the row is `"true"`. New writes go to a
//! sibling key `storage.backend_write_lock_holder` carrying the full
//! typed reason as JSON, so a restart recovers both "is held" and
//! "why" — no more opaque "server is read-only" banner on a crashed
//! external backup.

use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Why the backend write-lock is held.
///
/// One variant per operation shape. The admin API's `External`
/// variant covers operator-driven quiesce (restic / borg / filesystem
/// snapshot) — anything Enoiko itself doesn't know how to perform.
///
/// Serialized as JSON into
/// `admin_settings.storage.backend_write_lock_holder` for restart
/// survival. A missing or malformed value is treated as "not held",
/// never as a wedge — a corrupt DB row must never block writes
/// forever.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackendWriteLockReason {
    /// `backend_migration` is draining content from one entry to
    /// another. Must hold across pause — the hash-ordered cursor is
    /// only valid while nothing writes. See the memory
    /// `project_migration_readonly_pause_semantics`.
    Migration { source: String, target: String },

    /// `backend_backup` (future job) is copying content out to a
    /// backup target. May hold or release on pause depending on
    /// whether the backup walks a frozen snapshot (release OK) or
    /// the live source (must hold).
    Backup {
        destination: String,
        started_at: DateTime<Utc>,
    },

    /// `backend_rotate` is re-encrypting with a new key. Same
    /// hold/release call as backup.
    Rotation { entry: String },

    /// A background job's run holds it, taken by the dispatch prologue on
    /// the strength of the job's own `locks()` declaration rather than by
    /// any call in the handler.
    ///
    /// The generic variant exists so a job needs no bespoke reason to
    /// participate: `backend_reclaim`, the satellite imports and anything
    /// added later all hold the gate as themselves. The jobs that DO carry
    /// a typed payload (`Migration`, `Rotation`) override
    /// `JobHandler::write_lock_reason` and keep theirs, because an operator
    /// reading the admin banner wants "migrating local_main → s3_prod", not
    /// "a job is running".
    ///
    /// Never refuses user writes — see [`Self::refuses_user_writes`]. A
    /// routine job holding the gate must be invisible to users.
    Job {
        name: String,
        started_at: DateTime<Utc>,
        /// What the job's own `locks()` declared — a reader and a rewriter
        /// both hold the gate as `Job`, and only this tells them apart.
        access: crate::infrastructure::scheduler::Access,
    },

    /// Operator-driven lock for an external quiesce — `/admin/storage`
    /// UI, admin API. The `admin_id` identifies the user who holds
    /// the lock; `label` is a free-form display string ("nightly
    /// restic to NAS", "manual S3 snapshot before rebalance"). The
    /// `acquired_at` + `expires_at` pair prevents a forgotten lock
    /// from freezing writes forever if the operator's cron script
    /// dies — see [`EXTERNAL_LOCK_MAX_HOLD`].
    External {
        admin_id: Uuid,
        label: String,
        acquired_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    },
}

impl BackendWriteLockReason {
    /// Short stable label for logs, audit lines and the UI banner.
    /// Never reword across releases — log aggregators key off it.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Migration { .. } => "migration",
            Self::Backup { .. } => "backup",
            Self::Rotation { .. } => "rotation",
            Self::External { .. } => "external",
            Self::Job { .. } => "job",
        }
    }

    /// How the holder is using the backend, so a dispatching job can compare
    /// its own declared hold against this one instead of treating "held" as a
    /// single state.
    ///
    /// `Backup` reads the corpus, so it is [`Access::Shared`] and a job that
    /// also only reads may run alongside it — that is the whole point of the
    /// distinction. Everything else is exclusive: a migration and a rotation
    /// rewrite or relocate objects, and `External` means an operator asked
    /// for a quiesced backend, where "nothing changes" is the request.
    pub fn access(&self) -> crate::infrastructure::scheduler::Access {
        use crate::infrastructure::scheduler::Access;
        match self {
            Self::Backup { .. } => Access::Shared,
            // A job holds it as whatever it declared.
            Self::Job { access, .. } => *access,
            Self::Migration { .. } | Self::Rotation { .. } | Self::External { .. } => {
                Access::Exclusive
            }
        }
    }

    /// Whether holding this must also refuse USER writes app-wide.
    ///
    /// The two questions the gate answers are independent, and the split
    /// matters most for duration: a backup reads the corpus for hours, and
    /// quiescing an instance for hours is not an acceptable price for a
    /// backup — the whole point of the orphan grace window is that it need
    /// not. A migration is different: it is relocating the objects user
    /// writes would land on, so writes wait.
    ///
    /// `External` refuses, because an operator asking for a quiesce is
    /// asking for exactly that — restic or borg reading the blob directory
    /// wants nothing changing underneath it.
    ///
    /// **`Rotation` does not refuse, and that is the shipped UX, not a
    /// judgement call.** `AppShell.svelte` renders a distinct info banner
    /// for it with the comment "rotation is running but `readonly` is false
    /// — writes continue as normal". A rotation rewrites objects in place
    /// under a new key; a user write lands as a NEW content hash, which the
    /// pass either reaches or leaves for the next one. Making this `true`
    /// would quiesce the instance for every key rotation and contradict a
    /// banner that is already in the product — it went unnoticed only
    /// because nothing acquires `Rotation` yet.
    pub fn refuses_user_writes(&self) -> bool {
        match self {
            Self::Backup { .. } | Self::Rotation { .. } | Self::Job { .. } => false,
            Self::Migration { .. } | Self::External { .. } => true,
        }
    }

    /// The job whose run holds this, when a job holds it at all.
    ///
    /// Needed for **self-exclusion**: `backend_migration` declares an
    /// exclusive hold and is also the thing holding the gate, so a dispatch
    /// prologue that compared its declaration against the live holder without
    /// this would defer the migration against its own lock — a deadlock that
    /// only shows up the first time someone triggers one.
    ///
    /// `External` returns `None`: an operator holds it, not a job, so nothing
    /// is ever excluded on its account.
    pub fn holder_job(&self) -> Option<&str> {
        match self {
            Self::Migration { .. } => Some("backend_migration"),
            Self::Rotation { .. } => Some("backend_rotate"),
            Self::Backup { .. } => Some("backup"),
            Self::Job { name, .. } => Some(name),
            Self::External { .. } => None,
        }
    }

    /// Human-readable one-line summary — ADMIN-FACING only. Includes
    /// operator-authored context (`label` on External, entry names
    /// on Migration/Rotation/Backup). Used by the admin UI's
    /// backend-write-lock card where the operator who engaged the
    /// lock wants to see the exact text they typed.
    ///
    /// For the public wire (X-Server-Status, /api/config), use
    /// [`Self::public_display`] instead — that redacts the raw
    /// label to a generic string so end-users don't see internal
    /// operator notes like "nightly restic to NAS /mnt/backup".
    pub fn display(&self) -> String {
        match self {
            Self::Migration { source, target } => {
                format!("Migrating storage: {source} → {target}")
            }
            Self::Backup { destination, .. } => format!("Backing up to {destination}"),
            Self::Rotation { entry } => format!("Rotating storage key on {entry}"),
            // The job name is already public — it is the admin URL fragment
            // and appears in every `GET /api/admin/jobs` row — so there is
            // nothing here for `public_display` to redact.
            Self::Job { name, .. } => format!("Background job running: {name}"),
            Self::External { label, .. } => {
                if label.is_empty() {
                    "External maintenance in progress".to_string()
                } else {
                    format!("Maintenance: {label}")
                }
            }
        }
    }

    /// Public-facing one-line summary. SAME as [`Self::display`]
    /// for Migration / Backup / Rotation (the entry names there
    /// are already public — they appear in `/api/admin/storage`
    /// listings and the migration UI). For `External`, redacts
    /// the operator-authored `label` to a generic string: the
    /// label is operator notes, not user-facing context, and
    /// `/api/config` is served to every authenticated user.
    pub fn public_display(&self) -> String {
        match self {
            Self::External { .. } => "External maintenance in progress".to_string(),
            _ => self.display(),
        }
    }
}

/// Maximum duration an `External` lock can be held without a renew.
/// Keeps a forgotten admin lock from wedging the server forever if
/// the operator's cron script dies between acquire and release. A
/// release call before expiry is the happy path; expiry is a safety
/// net, not a schedule — hitting it logs a warning. 6h matches the
/// upper bound of a typical overnight backup window plus margin.
pub const EXTERNAL_LOCK_MAX_HOLD: chrono::Duration = chrono::Duration::hours(6);

/// Already-held error returned by [`BackendWriteGate::try_acquire`].
#[derive(Clone, Debug)]
pub struct AlreadyHeldBy(pub BackendWriteLockReason);

impl std::fmt::Display for AlreadyHeldBy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "backend write-lock already held by {}", self.0.kind())
    }
}

impl std::error::Error for AlreadyHeldBy {}

/// The gate itself. Thread-safe, cheap to clone (both fields are
/// `Arc`), reads via the atomic fast-path, mutations via the
/// `RwLock`.
pub struct BackendWriteGate {
    /// Reason the gate is held, or `None` if free. Written under
    /// `RwLock` so acquire/release are atomic with respect to the
    /// atomic (see `fast_path`).
    reason: RwLock<Option<BackendWriteLockReason>>,

    /// Fast-path flag mirrored on every acquire/release. AuthZ reads
    /// this on every mutating permission check — making it an atomic
    /// instead of an `RwLock` read matters here. The invariant:
    /// `fast_path.load(Relaxed) == reason.read().is_some()` is
    /// maintained by the acquire/release methods never racing
    /// against themselves (the `RwLock` write side serialises them).
    fast_path: Arc<AtomicBool>,
}

impl BackendWriteGate {
    /// Construct a free gate. Boot code calls
    /// [`Self::new_seeded_from_db`] instead.
    pub fn new() -> Self {
        Self {
            reason: RwLock::new(None),
            fast_path: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Construct a gate from a boot-time reason — the DB
    /// persistence layer passes in whatever it loaded. `None` = not
    /// held, `Some(reason)` = held and `fast_path` set to true. The
    /// caller is responsible for whatever boot-clear rule applies
    /// afterwards (see the migration-readonly clear path in `di.rs`).
    pub fn new_seeded(initial: Option<BackendWriteLockReason>) -> Self {
        // Same rule as `try_acquire`: the atomic tracks "writes are
        // refused", not "something is held". A backup recovered from the
        // persisted row at boot must not leave the instance read-only.
        let refuses_writes = initial
            .as_ref()
            .is_some_and(BackendWriteLockReason::refuses_user_writes);
        Self {
            reason: RwLock::new(initial),
            fast_path: Arc::new(AtomicBool::new(refuses_writes)),
        }
    }

    /// Shared Arc to the fast-path atomic. Pass this to any reader
    /// that was previously holding an `Arc<AtomicBool>` directly
    /// (AuthZ, the server-status middleware). The gate still owns
    /// the writer side; readers only `.load(Relaxed)`.
    pub fn fast_path_handle(&self) -> Arc<AtomicBool> {
        self.fast_path.clone()
    }

    /// `true` while any reason is held, whether or not that reason refuses
    /// user writes.
    ///
    /// Reads the `RwLock`, not the atomic: since `fast_path` became
    /// "writes are refused" rather than "something is held", the atomic can
    /// no longer answer this. Every caller is a boot-time or
    /// operator-triggered check, never a per-request hot path — AuthZ holds
    /// [`Self::fast_path_handle`] directly and is unaffected.
    pub fn is_held(&self) -> bool {
        self.reason
            .read()
            .expect("BackendWriteGate reason poisoned")
            .is_some()
    }

    /// `true` while the current holder refuses user writes — the exact flag
    /// AuthZ reads. Separate from [`Self::is_held`] on purpose: a backup
    /// holds the gate without quiescing the instance.
    pub fn refuses_user_writes(&self) -> bool {
        self.fast_path.load(Ordering::Relaxed)
    }

    /// The current holder's reason, or `None` if free. Takes a
    /// `RwLock` read; use [`Self::is_held`] on the hot path.
    pub fn held_by(&self) -> Option<BackendWriteLockReason> {
        self.reason
            .read()
            .expect("BackendWriteGate reason poisoned")
            .clone()
    }

    /// Try to acquire the gate. On failure (already held), the current
    /// holder is returned so the caller can surface it in an error message
    /// or a 409 response. One holder at a time — a migration cannot start
    /// while an external lock is held, and vice versa.
    ///
    /// **`fast_path` flips only when the reason refuses user writes.** Being
    /// held and refusing writes are two different facts: a backup reads the
    /// corpus for hours and must not quiesce the instance for that long,
    /// while a migration relocating objects must. Conflating them was
    /// tolerable while only migrations ever acquired; it stops being
    /// tolerable the moment routine jobs hold the gate, which would
    /// otherwise make the instance read-only every few minutes.
    pub fn try_acquire(&self, new_reason: BackendWriteLockReason) -> Result<(), AlreadyHeldBy> {
        let mut guard = self
            .reason
            .write()
            .expect("BackendWriteGate reason poisoned");
        if let Some(current) = guard.as_ref() {
            return Err(AlreadyHeldBy(current.clone()));
        }
        let refuses_writes = new_reason.refuses_user_writes();
        *guard = Some(new_reason);
        self.fast_path.store(refuses_writes, Ordering::Relaxed);
        Ok(())
    }

    /// Release the gate unconditionally. Used by the migration
    /// service's terminal-cancel + success-swap paths, by the admin
    /// API's release endpoint, and by the boot-clear rule.
    ///
    /// Returns the reason that was held, if any — callers that need
    /// to audit "what did we just release?" use it.
    pub fn release(&self) -> Option<BackendWriteLockReason> {
        let mut guard = self
            .reason
            .write()
            .expect("BackendWriteGate reason poisoned");
        let prev = guard.take();
        self.fast_path.store(false, Ordering::Relaxed);
        prev
    }

    /// Replace the current reason with a new one — same holder is
    /// updating details (e.g., migration swapping its source/target
    /// strings mid-run, or an `External` lock renewing its
    /// `expires_at`). Fails if the gate is not held.
    pub fn try_update(&self, new_reason: BackendWriteLockReason) -> Result<(), NotHeld> {
        let mut guard = self
            .reason
            .write()
            .expect("BackendWriteGate reason poisoned");
        if guard.is_none() {
            return Err(NotHeld);
        }
        *guard = Some(new_reason);
        // fast_path stays true; both before and after
        Ok(())
    }
}

impl Default for BackendWriteGate {
    fn default() -> Self {
        Self::new()
    }
}

/// Returned by [`BackendWriteGate::try_update`] when the gate is not
/// held.
#[derive(Clone, Debug)]
pub struct NotHeld;

impl std::fmt::Display for NotHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "backend write-lock is not held")
    }
}

impl std::error::Error for NotHeld {}

#[cfg(test)]
mod tests {
    use super::*;

    fn migration() -> BackendWriteLockReason {
        BackendWriteLockReason::Migration {
            source: "s3-a".into(),
            target: "s3-b".into(),
        }
    }

    /// Being held and refusing user writes are two different facts.
    ///
    /// A backup reads the corpus for hours; quiescing the instance for that
    /// long is not an acceptable price, and the orphan grace window exists
    /// so it need not be. A rotation likewise continues to allow writes —
    /// `AppShell.svelte` already ships a banner saying exactly that. A
    /// migration relocates the objects writes would land on, so writes wait.
    #[test]
    fn only_some_holders_refuse_user_writes() {
        let cases: &[(&str, BackendWriteLockReason, bool)] = &[
            ("migration", migration(), true),
            (
                "backup",
                BackendWriteLockReason::Backup {
                    destination: "s3_backup".into(),
                    started_at: Utc::now(),
                },
                false,
            ),
            (
                "rotation",
                BackendWriteLockReason::Rotation {
                    entry: "local_main".into(),
                },
                false,
            ),
            (
                "external",
                BackendWriteLockReason::External {
                    admin_id: Uuid::nil(),
                    label: "nightly restic".into(),
                    acquired_at: Utc::now(),
                    expires_at: Utc::now(),
                },
                true,
            ),
        ];
        for (label, reason, refuses) in cases {
            let gate = BackendWriteGate::new();
            gate.try_acquire(reason.clone()).expect("free gate");
            assert!(gate.is_held(), "{label} must register as held");
            assert_eq!(
                gate.refuses_user_writes(),
                *refuses,
                "{label}: wrong write-refusal — this is what AuthZ and the \
                 X-Server-Status `readonly` flag both read"
            );
            assert_eq!(gate.release().map(|r| r.kind()), Some(*label));
            assert!(!gate.is_held());
            assert!(
                !gate.refuses_user_writes(),
                "{label}: release must clear it"
            );
        }
    }

    /// A holder recovered from the persisted row at boot must get the same
    /// treatment — a backup that was running when the process died does not
    /// come back as a read-only instance.
    #[test]
    fn seeding_applies_the_same_write_refusal_rule() {
        let backup = BackendWriteGate::new_seeded(Some(BackendWriteLockReason::Backup {
            destination: "s3_backup".into(),
            started_at: Utc::now(),
        }));
        assert!(backup.is_held());
        assert!(!backup.refuses_user_writes());

        let migrating = BackendWriteGate::new_seeded(Some(migration()));
        assert!(migrating.is_held());
        assert!(migrating.refuses_user_writes());
    }

    /// Pins the contract through the HANDLE, which is what the consumers
    /// actually hold — not through the method, which they never call.
    ///
    /// `di.rs` passes `fast_path_handle()` to AuthZ as `migration_readonly`,
    /// and the `X-Server-Status` middleware reads that same `Arc<AtomicBool>`
    /// for its `readonly` field. So this one flag decides both whether user
    /// writes are refused and whether every client shows "server maintenance
    /// in progress". A holder that must not do either has to leave it false.
    ///
    /// This exists because the behaviour was twice reconstructed by reading
    /// the code: `tests/api/backend_write_lock.hurl` covers only `External`,
    /// which DOES refuse, so the non-refusing case had no test anywhere and a
    /// wrong `Rotation` value shipped unnoticed.
    #[test]
    fn the_shared_flag_follows_the_per_variant_rule() {
        let gate = BackendWriteGate::new();
        let as_authz_sees_it = gate.fast_path_handle();
        assert!(!as_authz_sees_it.load(Ordering::Relaxed));

        gate.try_acquire(BackendWriteLockReason::Backup {
            destination: "s3_backup".into(),
            started_at: Utc::now(),
        })
        .expect("free gate");
        assert!(gate.is_held(), "the gate is held");
        assert!(
            !as_authz_sees_it.load(Ordering::Relaxed),
            "a backup must leave the flag false: it is read BOTH by AuthZ to \
             refuse user writes and by X-Server-Status as `readonly`, so a \
             true here quiesces the instance and shows every client a \
             maintenance banner for the whole backup"
        );

        gate.release();
        gate.try_acquire(migration()).expect("free gate");
        assert!(
            as_authz_sees_it.load(Ordering::Relaxed),
            "a migration must flip it — it relocates the objects writes land on"
        );
        gate.release();
        assert!(
            !as_authz_sees_it.load(Ordering::Relaxed),
            "release clears it"
        );
    }

    #[test]
    fn free_gate_accepts_acquire() {
        let gate = BackendWriteGate::new();
        assert!(!gate.is_held());
        assert!(gate.try_acquire(migration()).is_ok());
        assert!(gate.is_held());
        assert_eq!(gate.held_by().unwrap().kind(), "migration");
    }

    #[test]
    fn second_acquire_returns_current_holder() {
        let gate = BackendWriteGate::new();
        gate.try_acquire(migration()).unwrap();
        let err = gate
            .try_acquire(BackendWriteLockReason::External {
                admin_id: Uuid::nil(),
                label: "nightly backup".into(),
                acquired_at: Utc::now(),
                expires_at: Utc::now() + chrono::Duration::hours(1),
            })
            .unwrap_err();
        // The caller receives the current migration reason, not the
        // one they tried to install — so a 409 can surface "held by
        // whom" to the operator.
        assert_eq!(err.0.kind(), "migration");
    }

    #[test]
    fn release_frees_the_gate() {
        let gate = BackendWriteGate::new();
        gate.try_acquire(migration()).unwrap();
        let prev = gate.release().unwrap();
        assert_eq!(prev.kind(), "migration");
        assert!(!gate.is_held());
        // A fresh acquire now succeeds.
        gate.try_acquire(migration()).unwrap();
    }

    #[test]
    fn fast_path_mirrors_reason() {
        let gate = BackendWriteGate::new();
        let fast = gate.fast_path_handle();
        assert!(!fast.load(Ordering::Relaxed));
        gate.try_acquire(migration()).unwrap();
        assert!(fast.load(Ordering::Relaxed));
        gate.release();
        assert!(!fast.load(Ordering::Relaxed));
    }

    #[test]
    fn seeded_from_held_state_matches_both_fields() {
        let gate = BackendWriteGate::new_seeded(Some(migration()));
        assert!(gate.is_held());
        assert!(gate.fast_path_handle().load(Ordering::Relaxed));
        assert_eq!(gate.held_by().unwrap().kind(), "migration");
    }

    #[test]
    fn try_update_requires_held() {
        let gate = BackendWriteGate::new();
        assert!(gate.try_update(migration()).is_err());
        gate.try_acquire(migration()).unwrap();
        gate.try_update(BackendWriteLockReason::Rotation {
            entry: "s3-a".into(),
        })
        .unwrap();
        assert_eq!(gate.held_by().unwrap().kind(), "rotation");
    }
}
