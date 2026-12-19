//! `encryption_consistency` — is every stored object under a key we hold?
//!
//! # The failure it exists for
//!
//! A key rotation re-encrypts objects under the new head pair, one at a time.
//! Every pair in `OXICLOUD_STORAGE_<entry>_ENCRYPTION_KEY` is a read candidate
//! and the LAST is the write head, so the documented sequence ends "then drop
//! the OLD pair". Dropping it before `backend_rotate` has finished leaves every
//! unreached object encrypted under a fingerprint nobody holds.
//!
//! The symptom is **partial**: objects already rotated read fine, the rest
//! return 500s, and it looks like random corruption rather than a
//! configuration mistake. The data is intact the whole time — only the key is
//! gone.
//!
//! # Why it is a job and not a boot check
//!
//! `storage_key_probe` samples the oldest few objects at boot and refuses to
//! start when they are unreadable. That catches a key removed outright, where
//! nearly everything is affected. It cannot catch the tail: with a fraction `p`
//! unreadable, `k` samples miss with probability `(1 - p)^k`, so a rotation
//! that is 95% done slips past three samples roughly 86% of the time.
//!
//! Boot cannot fix that by sampling harder — the only certain answer is to look
//! at every object, and doing O(n) ranged reads before answering `/ready` is
//! not a boot's job. So the exhaustive answer lives here.
//!
//! # Why it is affordable
//!
//! Nothing in the database records a key fingerprint — no migration mentions
//! one — so the answer lives only in each object's 15-byte OXCPT header.
//! [`EncryptedBlobBackend::key_coverage`] reads exactly those 15 bytes: no
//! decryption, no full read. That is what separates this from
//! `backend_consistency ?deep=true`, which fetches and re-hashes every object
//! and can take hours.
//!
//! Three tiers, then:
//!
//! | check | reads | catches |
//! |---|---|---|
//! | `backend_consistency` (shallow) | existence by key | missing objects |
//! | **this** | 15 bytes per object | objects under an unheld key |
//! | `backend_consistency ?deep=true` | every byte | the above, plus bit-rot |
//!
//! # Honest about what it cannot say
//!
//! Pre-K2 objects have no header, so the header cannot judge them: they are
//! counted as `unknown` rather than guessed at. A false "missing key" would
//! have an operator hunting a key that was never gone, which is worse than
//! admitting the gap.
//!
//! Recoverable, like `backend_consistency` and for the same reason: it is an
//! O(n) sweep against a possibly-remote backend, and a sweep that gives up
//! halfway must pause at a cursor rather than report success over a subset.

use std::sync::Arc;

use async_trait::async_trait;
use sqlx::PgPool;

use crate::common::config::NamedStorageEntry;
use crate::infrastructure::scheduler::{
    JobLock, JobParam, JobRegistry, JobRunArgs, JobStore, JobStoreProvider, Mutates, NO_LOCK,
    RecoverableJobHandler, RunOutcome, RunStatus, record_or_log,
};
use crate::infrastructure::services::encrypted_blob_backend::KeyCoverage;
use crate::infrastructure::services::entry_backend::build_entry_backend_typed;

pub const ENCRYPTION_CONSISTENCY_JOB_NAME: &str = "encryption_consistency";

/// Objects per batch. Each costs one ranged read of 15 bytes, so the batch is
/// about bounding the cancel-poll interval rather than memory.
const BATCH_SIZE: i64 = 500;

pub struct EncryptionConsistencyCheck {
    pool: Arc<PgPool>,
    storage_entries: Vec<NamedStorageEntry>,
    storage_path_fallback: String,
    /// The entry to audit when the caller names none — the active one at boot.
    default_entry: String,
}

impl EncryptionConsistencyCheck {
    pub fn new(
        pool: Arc<PgPool>,
        storage_entries: Vec<NamedStorageEntry>,
        storage_path_fallback: String,
        default_entry: String,
    ) -> Self {
        Self {
            pool,
            storage_entries,
            storage_path_fallback,
            default_entry,
        }
    }

    /// Registered with `None` interval, like every sibling detector: the weekly
    /// `consistency_batch` auto-dispatches anything whose name ends in
    /// `_consistency`. Giving it its own schedule would double-run it and drop
    /// the "via consistency_batch" label in the admin UI.
    pub async fn register_recoverable_job(
        self: Arc<Self>,
        registry: &JobRegistry,
        provider: &Arc<dyn JobStoreProvider>,
    ) -> Arc<Self> {
        registry
            .register_recoverable_job(self.clone(), provider.clone(), None)
            .await;
        self
    }

    /// Which files reference a blob, so a finding names what is affected
    /// rather than only a hash an operator cannot look up.
    async fn affected_files(&self, hash: &str) -> Vec<String> {
        sqlx::query_scalar::<_, String>(
            "SELECT name FROM storage.files WHERE blob_hash = $1 AND is_trashed = false LIMIT 10",
        )
        .bind(hash)
        .fetch_all(&*self.pool)
        .await
        .unwrap_or_default()
    }
}

#[async_trait]
impl RecoverableJobHandler for EncryptionConsistencyCheck {
    /// Nothing. It reads 15 bytes per object and writes nothing at all;
    /// a concurrent rotation rewriting an object is not a problem, because
    /// either framing is a complete, valid answer about that object.
    fn locks(&self, _args: &JobRunArgs) -> &'static [JobLock] {
        NO_LOCK
    }

    fn name(&self) -> &str {
        ENCRYPTION_CONSISTENCY_JOB_NAME
    }

    fn description(&self) -> &'static str {
        "Reads the 15-byte header of every stored object and reports any \
         encrypted under a key fingerprint this server does not hold. The \
         usual cause is a key rotation whose OLD pair was removed from the \
         environment before `backend_rotate` finished — the objects it had \
         not reached are then unreadable while everything else works, which \
         presents as random corruption. No decryption and no full read, so it \
         is far cheaper than `backend_consistency ?deep=true`; it answers only \
         the key question. Read-only in every mode."
    }

    fn mutates(&self) -> Mutates {
        // Never, in any mode. There is no repair: restoring a key is an
        // operator action on the environment, and this job could not do it
        // even if asked.
        Mutates::Never
    }

    fn parameters(&self) -> &'static [JobParam] {
        const PARAMS: &[JobParam] = &[JobParam::string(
            "storage",
            "Which declared storage entry to audit. Defaults to the active \
             one. Auditing a non-active entry is useful before switching to \
             it — the keys for an entry you have never read from are exactly \
             the ones nobody has tested.",
        )];
        PARAMS
    }

    async fn run_resumable(
        &self,
        store: &dyn JobStore,
        args: &JobRunArgs,
        resume_cursor: Option<Vec<u8>>,
    ) -> RunOutcome {
        let entry_name = args
            .get_str("storage")
            .map(str::to_string)
            .unwrap_or_else(|| self.default_entry.clone());

        let Some(entry) = self.storage_entries.iter().find(|e| e.name == entry_name) else {
            return RunOutcome::Failed {
                message: format!(
                    "storage entry '{entry_name}' is not declared in \
                     OXICLOUD_STORAGE_ENTRIES"
                ),
            };
        };

        // A TYPED backend, built from the entry declaration — the same thing
        // `backend_migration` does, and for the same reason: the header view
        // lives on `EncryptedBlobBackend`, and the decorated trait object does
        // not expose it. Reading raw headers through the cache decorator would
        // also be wrong, since the cache stores decrypted bytes.
        let backend =
            build_entry_backend_typed(entry, std::path::Path::new(&self.storage_path_fallback));

        // Resume where a previous run stopped. The cursor is the last hash
        // examined; ordering by hash is stable under concurrent inserts in a
        // way `created_at` is not, so a resumed run cannot skip a row that
        // arrived mid-sweep.
        let mut cursor: Option<String> = match resume_cursor {
            Some(bytes) if !bytes.is_empty() => match String::from_utf8(bytes) {
                Ok(s) => Some(s),
                Err(e) => {
                    return RunOutcome::Failed {
                        message: format!("resume cursor is not valid UTF-8: {e}"),
                    };
                }
            },
            _ => None,
        };

        let mut scanned: u64 = 0;
        let mut covered: u64 = 0;
        let mut unknown: u64 = 0;
        let mut absent: u64 = 0;
        let mut unreadable: u64 = 0;
        let mut no_key: u64 = 0;
        // Which fingerprints are missing, and how many objects each affects —
        // the number an operator needs, because one absent pair explains every
        // one of its objects and restoring it fixes them all at once.
        let mut missing_fps: std::collections::BTreeMap<String, u64> = Default::default();

        loop {
            match store.status().await {
                Ok(RunStatus::CancelRequested) => {
                    return RunOutcome::Paused {
                        cursor: cursor.unwrap_or_default().into_bytes(),
                    };
                }
                Ok(_) => {}
                Err(e) => {
                    return RunOutcome::Failed {
                        message: format!("status poll: {e}"),
                    };
                }
            }

            let batch: Vec<String> = match sqlx::query_scalar(
                "SELECT hash FROM storage.blobs \
                 WHERE ref_count > 0 AND ($1::text IS NULL OR hash > $1) \
                 ORDER BY hash ASC LIMIT $2",
            )
            .bind(cursor.as_deref())
            .bind(BATCH_SIZE)
            .fetch_all(&*self.pool)
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    return RunOutcome::Failed {
                        message: format!("listing blobs: {e}"),
                    };
                }
            };

            if batch.is_empty() {
                break;
            }

            for hash in &batch {
                scanned += 1;
                match backend.key_coverage(hash).await {
                    KeyCoverage::Covered => covered += 1,
                    KeyCoverage::Unknown => unknown += 1,
                    KeyCoverage::Absent => absent += 1,
                    // Not evidence about keys — a backend that cannot be read
                    // says nothing about which key would open it. Counted so a
                    // run over an unreachable backend cannot look clean.
                    KeyCoverage::Unreadable(_) => unreadable += 1,
                    KeyCoverage::NoKey { key_fp } => {
                        no_key += 1;
                        *missing_fps.entry(key_fp.clone()).or_insert(0) += 1;

                        let affected = self.affected_files(hash).await;
                        record_or_log(
                            store,
                            ENCRYPTION_CONSISTENCY_JOB_NAME,
                            "blob_key_unavailable",
                            "data_loss",
                            None,
                            serde_json::json!({
                                "hash":           hash,
                                "key_fp":         key_fp,
                                "entry":          entry_name,
                                "affected_files": affected,
                                "remedy":         "restore this key fingerprint to \
                                                   OXICLOUD_STORAGE_<entry>_ENCRYPTION_KEY; \
                                                   the data is intact and the object is not corrupt",
                            }),
                        )
                        .await;
                    }
                }
            }

            cursor = batch.last().cloned();

            // Short page means the end. Not an EMPTY page: a sweep that waits
            // for one pays an extra round trip every run, and the backup
            // suite's paged sweeps settled this the same way.
            if (batch.len() as i64) < BATCH_SIZE {
                break;
            }
        }

        if no_key > 0 {
            tracing::error!(
                target: "audit",
                event = "encryption_consistency.keys_missing",
                reason = "no_matching_pair",
                entry = %entry_name,
                objects = no_key,
                fingerprints = missing_fps.len(),
                "🔑 objects are encrypted under key(s) this server does not hold"
            );
        }

        let mut extra = serde_json::Map::new();
        extra.insert("entry".into(), entry_name.into());
        extra.insert("scanned".into(), scanned.into());
        extra.insert("covered".into(), covered.into());
        extra.insert("no_key".into(), no_key.into());
        extra.insert("unknown_legacy".into(), unknown.into());
        extra.insert("absent".into(), absent.into());
        extra.insert("unreadable".into(), unreadable.into());
        extra.insert(
            "missing_fingerprints".into(),
            serde_json::Value::Object(
                missing_fps
                    .into_iter()
                    .map(|(fp, n)| (fp, serde_json::Value::from(n)))
                    .collect(),
            ),
        );
        RunOutcome::Completed { extra_stats: extra }
    }
}
