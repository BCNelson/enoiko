//! Restoring a bundle — §3 of `docs/plan/backup-and-restore.md`.
//!
//! The sequence is **restore → migrate → verify → stop**, and the ordering is
//! the correctness property:
//!
//! * into a GREEN database, never over the live one, so a failure at any step
//!   costs nothing;
//! * migrations run in green BEFORE verification, because verifying first
//!   would promote a database whose migrations were never shown to apply —
//!   which is §4's whole premise and the case an older bundle exercises;
//! * and then it stops. **Promotion is a separate command.** A deferred job
//!   is by definition overdue, but an irreversible pivot is not something to
//!   fold into the end of a long-running restore: the decision belongs after
//!   the evidence, not before it.
//!
//! `scripts/restore.sh` stays for now — §3 replaces it only once the
//! verification gate and `promote` land. What this adds over it is the
//! pre-flight (which refuses a bundle this binary cannot read, before
//! touching anything) and the green-side isolation.

use std::path::Path;

use crate::application::dtos::backup_dto::RestoreCapabilities;
use crate::common::errors::DomainError;
use crate::infrastructure::services::backup_bundle::{BundleError, BundleReader};

/// What a prepared (not yet promoted) restore produced.
#[derive(Debug, Clone)]
pub struct RestoreReport {
    /// The database the dump was restored into. Still green: nothing points
    /// at it.
    pub target_database: String,
    /// `migration_head` the bundle carried, for the operator line.
    pub bundle_head: String,
    /// Whether migrations had to run, i.e. whether this was an older bundle.
    pub migrations_applied: bool,
}

pub struct RestoreService {
    /// Connection to the SERVER (maintenance database), used to create the
    /// green database. Restoring never touches the live one.
    admin_url: String,
}

impl RestoreService {
    pub fn new(admin_url: String) -> Self {
        Self { admin_url }
    }

    /// Restore `bundle` into a fresh `target_database`, migrate it, and stop.
    ///
    /// Does NOT promote. Returns what an operator needs to decide whether to.
    pub async fn prepare(
        &self,
        bundle: &Path,
        target_database: &str,
        caps: &RestoreCapabilities,
    ) -> Result<RestoreReport, DomainError> {
        // ── 1. Pre-flight, before anything is created ────────────────
        //
        // Cheapest refusals first: a bundle this binary cannot restore is
        // turned away by a string compare, not after a database exists and a
        // multi-gigabyte dump has been hashed.
        let reader = BundleReader::open(bundle).map_err(bundle_err)?;
        reader.preflight(caps).map_err(bundle_err)?;
        let manifest = reader.manifest().clone();

        // ── 2. The green database ────────────────────────────────────
        self.create_database(target_database).await?;

        // ── 3. pg_restore, WITHOUT --create ──────────────────────────
        //
        // `--create` would take the database name from the DUMP, so an old
        // bundle would resurrect the old name — the fork-rename trap in §1
        // § Naming. The target is named by the caller and created above.
        let target_url = self.database_url(target_database);
        let status = tokio::process::Command::new("pg_restore")
            .args(["--no-owner", "--no-privileges", "--dbname", &target_url])
            .arg(reader.layout().dump())
            .status()
            .await
            .map_err(|e| {
                DomainError::internal_error(
                    "Restore",
                    format!("pg_restore could not be started ({e}) — is it on PATH?"),
                )
            })?;
        if !status.success() {
            return Err(DomainError::internal_error(
                "Restore",
                format!(
                    "pg_restore exited with {status} restoring into `{target_database}`. The \
                     green database is left in place for inspection; nothing was promoted."
                ),
            ));
        }

        // ── 4. Migrations, in green, before verification ─────────────
        let green = sqlx::PgPool::connect(&target_url).await.map_err(|e| {
            DomainError::internal_error("Restore", format!("connecting to the green database: {e}"))
        })?;
        let head_before = Self::head_of(&green).await;
        sqlx::migrate!().run(&green).await.map_err(|e| {
            DomainError::internal_error(
                "Restore",
                format!(
                    "migrating the restored database failed: {e}. This is the case §4 exists \
                     to catch early — the bundle restored but its schema cannot be brought \
                     forward. Nothing was promoted."
                ),
            )
        })?;
        let head_after = Self::head_of(&green).await;
        green.close().await;

        Ok(RestoreReport {
            target_database: target_database.to_string(),
            bundle_head: manifest.migration_head,
            migrations_applied: head_before != head_after,
        })
    }

    /// `CREATE DATABASE`, refusing to touch one that already exists.
    ///
    /// A restore into an existing database is how someone overwrites the live
    /// one by typo. The green side is always new.
    async fn create_database(&self, name: &str) -> Result<(), DomainError> {
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(DomainError::validation_error(format!(
                "`{name}` is not a usable database name — letters, digits, `_` and `-` only"
            )));
        }
        let admin = sqlx::PgPool::connect(&self.admin_url).await.map_err(|e| {
            DomainError::internal_error(
                "Restore",
                format!("connecting to the maintenance database: {e}"),
            )
        })?;
        let exists: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM pg_database WHERE datname = $1")
                .bind(name)
                .fetch_optional(&admin)
                .await
                .map_err(|e| {
                    DomainError::internal_error("Restore", format!("checking for `{name}`: {e}"))
                })?;
        if exists.is_some() {
            admin.close().await;
            return Err(DomainError::validation_error(format!(
                "database `{name}` already exists — a restore never writes into an existing \
                 database, because that is how a live one gets overwritten by a typo. Pick \
                 another name or drop it deliberately."
            )));
        }
        // Not parameterisable: CREATE DATABASE takes an identifier, not a
        // value. The name is validated above, which is why that check is a
        // refusal rather than a warning.
        sqlx::query(&format!("CREATE DATABASE \"{name}\""))
            .execute(&admin)
            .await
            .map_err(|e| {
                DomainError::internal_error("Restore", format!("creating `{name}`: {e}"))
            })?;
        admin.close().await;
        Ok(())
    }

    /// Swap the database component of the admin URL for `name`.
    fn database_url(&self, name: &str) -> String {
        match self.admin_url.rfind('/') {
            Some(i) => format!("{}/{name}", &self.admin_url[..i]),
            None => format!("{}/{name}", self.admin_url),
        }
    }

    /// `None` when the table is absent — a bundle from a database that was
    /// never migrated by Enoiko, which §0 refuses to produce but an older one
    /// may still exist.
    async fn head_of(pool: &sqlx::PgPool) -> Option<i64> {
        sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(pool)
            .await
            .ok()
            .flatten()
    }
}

/// A bundle refusal reaches the operator with its own wording.
///
/// `BundleError` and `RestoreRefusal` are already written for a human —
/// which head, which product, which count — so this only changes the type.
/// Rewrapping them in a generic "restore failed" would throw away the part
/// that tells somebody what to do.
fn bundle_err(e: BundleError) -> DomainError {
    DomainError::validation_error(e.to_string())
}

/// What the post-flight gate found.
///
/// Two classes, and the split is the decision from §3: **`data_loss` blocks a
/// promote; everything else is reported and does not.** A restore that
/// refuses on regenerable state would reject every older bundle for reasons
/// that are not failures — a thumbnail not yet imported, a `stored_bytes`
/// still NULL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    /// Blobs the restored database references that are NOT in the bundle.
    /// This is `blob_missing_from_backend`, and it is `data_loss`.
    pub missing: Vec<String>,
    /// Objects in the bundle that nothing references. Reclaimable, expected
    /// after a backup that raced a deletion, and explicitly NOT a refusal.
    pub orphaned: u64,
    /// Blob rows the restored database holds.
    pub referenced: u64,
    /// Migrations this binary knows that the restored database has NOT
    /// applied.
    ///
    /// Non-zero means the restore did not FINISH: `pg_restore` can succeed
    /// while the migrate step fails, leaving a database whose schema was
    /// never brought forward. Found by running the real thing — `verify`
    /// answered only the blob question, so it blessed exactly that database
    /// with "0 referenced, 0 missing, may be promoted", and an operator
    /// following the printed instruction would have promoted it.
    pub pending_migrations: u64,
}

impl VerifyReport {
    /// May this restore be promoted?
    ///
    /// Two independent conditions, because they fail independently: nothing
    /// the database references may be absent from the bundle, AND the schema
    /// must be fully brought forward. A database with no blobs passes the
    /// first VACUOUSLY, which is how the second came to exist.
    pub fn promotable(&self) -> bool {
        self.missing.is_empty() && self.pending_migrations == 0
    }
}

impl RestoreService {
    /// Prove the restored pair coherent: every blob the database references
    /// is present in the bundle.
    ///
    /// This is `backend_consistency`'s question with the bundle's `blobs/`
    /// directory standing in for the backend — the same substitution §6 makes
    /// for a scrub, and the reason it needs no live instance.
    ///
    /// It deliberately does NOT re-hash the objects. A bundle's blob names
    /// ARE their content addresses, and the scrub (§6) is where bit-rot
    /// verification belongs; doing it here would make every restore pay a
    /// full read of the corpus for a check that has its own schedule.
    pub async fn verify(
        &self,
        target_database: &str,
        bundle: &Path,
    ) -> Result<VerifyReport, DomainError> {
        let reader = BundleReader::open(bundle).map_err(bundle_err)?;
        let blobs_dir = reader.layout().blobs();

        let green = sqlx::PgPool::connect(&self.database_url(target_database))
            .await
            .map_err(|e| {
                DomainError::internal_error(
                    "Restore",
                    format!("connecting to the restored database: {e}"),
                )
            })?;

        let mut missing = Vec::new();
        let mut referenced = 0u64;
        let mut after: Option<String> = None;
        loop {
            let rows: Vec<(String,)> = sqlx::query_as(
                "SELECT hash FROM storage.blobs
                  WHERE ($1::text IS NULL OR hash > $1)
                  ORDER BY hash
                  LIMIT 500",
            )
            .bind(after.as_deref())
            .fetch_all(&green)
            .await
            .map_err(|e| {
                DomainError::internal_error("Restore", format!("listing restored blobs: {e}"))
            })?;
            if rows.is_empty() {
                break;
            }
            after = rows.last().map(|(h,)| h.clone());
            for (hash,) in rows {
                referenced += 1;
                if !blobs_dir.join(&hash).exists() {
                    // Capped: an operator needs examples, not a hundred
                    // thousand hashes. The COUNT is what decides the gate.
                    if missing.len() < 20 {
                        missing.push(hash);
                    } else {
                        missing.push(String::from("…"));
                        break;
                    }
                }
            }
            if missing.len() > 20 {
                break;
            }
        }
        // Has the schema actually been brought forward? `pg_restore` can
        // succeed while the migrate step fails, and the blob question cannot
        // see the difference — least of all on a database with no blobs.
        let applied: Vec<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
            .fetch_all(&green)
            .await
            .unwrap_or_default();
        let pending = sqlx::migrate!()
            .iter()
            .filter(|m| !applied.contains(&m.version))
            .count() as u64;

        green.close().await;

        // Orphans: objects present with no row. Counted, never fatal.
        let present = std::fs::read_dir(&blobs_dir)
            .map_err(|e| {
                DomainError::internal_error(
                    "Restore",
                    format!("reading {}: {e}", blobs_dir.display()),
                )
            })?
            .filter_map(Result::ok)
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .count() as u64;

        Ok(VerifyReport {
            orphaned: present.saturating_sub(referenced.saturating_sub(missing.len() as u64)),
            missing,
            referenced,
            pending_migrations: pending,
        })
    }

    /// Promote a verified restore: point the live configuration at it.
    ///
    /// Takes the report rather than re-deriving it, so promoting something
    /// unverified is not expressible — the caller must have run [`Self::verify`]
    /// and must hand over what it said.
    ///
    /// **This is the only irreversible step**, which is why it is a separate
    /// call rather than the tail of `prepare`: the decision belongs after the
    /// evidence. An operator promotes something they have already seen pass.
    pub fn promote(&self, report: &VerifyReport, target_database: &str) -> Result<(), DomainError> {
        // Two refusals, each naming its own cause. "Not promotable" alone
        // would send an operator looking for missing blobs when the real
        // problem is an unfinished restore, and those have different remedies.
        if report.pending_migrations > 0 {
            return Err(DomainError::validation_error(format!(
                "refusing to promote `{target_database}`: {} migration(s) have not been \
                 applied to it. The dump was restored but its schema was never brought \
                 forward, which is an UNFINISHED restore rather than an incoherent one. \
                 Re-run the restore and read its error; the green database is left in \
                 place for inspection.",
                report.pending_migrations
            )));
        }
        if !report.missing.is_empty() {
            return Err(DomainError::validation_error(format!(
                "refusing to promote `{target_database}`: {} blob(s) the restored database \
                 references are absent from the bundle — examples: {}. That is data loss, \
                 not regenerable state. The green database is left in place for inspection.",
                report.missing.len(),
                report.missing.join(", ")
            )));
        }
        // The pivot itself is configuration, not data: the operator points
        // `DATABASE_URL` (or the deployment's equivalent) at
        // `target_database` and restarts. Enoiko does not rewrite its own
        // connection string — a process that re-points itself mid-flight has
        // two sources of truth for which database it is serving, and the one
        // on disk wins at the next restart.
        tracing::info!(
            target: "audit",
            event = "restore.promoted",
            database = %target_database,
            referenced = report.referenced,
            orphaned = report.orphaned,
            "✅ `{target_database}` verified and cleared for promotion: point the \
             deployment's connection at it and restart"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The split that §3 turns on: missing blobs block a promote, orphans do
    /// not. Refusing on regenerable state would reject every older bundle for
    /// reasons that are not failures.
    #[test]
    fn only_missing_blobs_block_a_promote() {
        let svc = RestoreService::new("postgres://u:p@localhost:5432/postgres".to_string());

        let clean = VerifyReport {
            missing: vec![],
            orphaned: 7,
            referenced: 100,
            pending_migrations: 0,
        };
        assert!(clean.promotable(), "orphans are reclaimable, not fatal");
        assert!(svc.promote(&clean, "green").is_ok());

        let lossy = VerifyReport {
            missing: vec!["abc123".to_string()],
            orphaned: 0,
            referenced: 100,
            pending_migrations: 0,
        };
        assert!(!lossy.promotable());
        let err = svc.promote(&lossy, "green").expect_err("must refuse");
        assert!(
            err.to_string().contains("data loss") && err.to_string().contains("abc123"),
            "the refusal must say it is data loss and name an example: {err}"
        );
    }

    /// The bug a real run found. `pg_restore` succeeded, the migrate step
    /// failed, and `verify` answered only the blob question — "0 referenced,
    /// 0 missing" — so it declared an UNFINISHED restore promotable, and the
    /// CLI printed "may be promoted" over the top of a failed restore.
    ///
    /// An empty database passes the blob check vacuously, which is exactly
    /// why the schema condition is independent rather than a refinement.
    #[test]
    fn an_unfinished_restore_is_not_promotable_however_clean_its_blobs_look() {
        let svc = RestoreService::new("postgres://u:p@localhost:5432/postgres".to_string());
        let unfinished = VerifyReport {
            missing: vec![],
            orphaned: 0,
            referenced: 0,
            pending_migrations: 12,
        };
        assert!(
            !unfinished.promotable(),
            "no blobs missing is not the same as a finished restore"
        );
        let err = svc.promote(&unfinished, "green").expect_err("must refuse");
        assert!(
            err.to_string().contains("UNFINISHED") && err.to_string().contains("12 migration"),
            "the refusal must name the real cause rather than a blob problem: {err}"
        );
    }

    /// The database URL is rewritten, not appended to: restoring into
    /// `enoiko_green` must not produce `…/enoiko/enoiko_green`.
    #[test]
    fn the_target_url_replaces_the_database() {
        let svc = RestoreService::new("postgres://u:p@localhost:5432/postgres".to_string());
        assert_eq!(
            svc.database_url("enoiko_green"),
            "postgres://u:p@localhost:5432/enoiko_green"
        );
    }

    /// Identifier validation is a refusal, not a sanitisation, because the
    /// name is interpolated into `CREATE DATABASE` — it cannot be a bind
    /// parameter, so the only safe posture is to reject anything that is not
    /// plainly an identifier.
    #[tokio::test]
    async fn a_hostile_database_name_is_refused() {
        let svc = RestoreService::new("postgres://u:p@localhost:5432/postgres".to_string());
        for name in [
            "a\"; DROP DATABASE enoiko; --",
            "has space",
            "quote\"inside",
        ] {
            let err = svc
                .create_database(name)
                .await
                .expect_err("must refuse a name that is not an identifier");
            assert!(
                err.to_string().contains("not a usable database name"),
                "{name}: {err}"
            );
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// The round trip, which is the only thing that proves either half: take a
// bundle with the backup service, restore it with the restore service, and
// migrate it. Until this ran, §0 and §3 were two sets of unit tests that had
// never met.
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(feature = "integration_tests")]
// See AGENTS.md: CI builds the lib as a dependency of the tests/ binaries,
// where nothing collects these, so both the helpers and their imports read as
// unused under `-D warnings`.
#[allow(dead_code, unused_imports)]
mod integration_tests {
    use super::*;
    use crate::application::dtos::backup_dto::{
        BLOB_FORMAT_MAX, BUNDLE_FORMAT, BundleProfile, PRODUCT,
    };
    use crate::application::ports::blob_storage_ports::BlobStorageBackend;
    use crate::application::services::backend_write_gate::BackendWriteGate;
    use crate::infrastructure::services::backup_service::BackupService;
    use crate::infrastructure::services::local_blob_backend::LocalBlobBackend;
    use crate::integration_test_support::test_db_url;
    use std::sync::Arc;
    use tempfile::TempDir;

    /// `postgres://…/postgres` on the same server — where `CREATE DATABASE`
    /// has to be issued from, since it cannot run inside the database being
    /// created.
    fn admin_url() -> String {
        let url = test_db_url();
        let i = url.rfind('/').expect("a database component");
        format!("{}/postgres", &url[..i])
    }

    fn caps_for(head: i64) -> RestoreCapabilities {
        RestoreCapabilities {
            product: PRODUCT.to_string(),
            manifest_format: BUNDLE_FORMAT,
            migration_head: head,
            blob_format_max: BLOB_FORMAT_MAX,
        }
    }

    #[tokio::test]
    async fn a_bundle_this_code_wrote_restores_into_a_green_database() {
        // A DATABASE of its own, not just a schema. `pg_dump` ignores
        // `search_path`, so a dump taken from the shared database carries
        // every sibling's `storage.blobs` rows — and this test then asserts a
        // restore SUCCEEDS, while pre-flight correctly refuses a bundle whose
        // blob count falls short of what its dump references. Three foreign
        // rows were enough to fail it, and an empty test would fail the same
        // way, because the rows are in the dump either way.
        //
        // Migrating it here also retires the synthetic history for this test:
        // the versions and checksums are the real ones, applied in order.
        let (source_url, raw_pool) =
            crate::integration_test_support::private_database("roundtrip").await;
        let pool = Arc::new(raw_pool);

        let dir = TempDir::new().unwrap();
        let backend = Arc::new(LocalBlobBackend::new(&dir.path().join("blobs")));
        backend.initialize().await.expect("init backend");
        let backup = BackupService::new(
            pool.clone(),
            backend,
            Arc::new(BackendWriteGate::new()),
            // `source_url`, not `test_db_url()`: pg_dump connects by URL, so
            // this is what decides which database the dump describes.
            source_url.clone(),
            "roundtrip".to_string(),
            None,
        );
        let dest = dir.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let summary = backup
            .create_bundle(&dest, BundleProfile::Dr)
            .await
            .expect("backup must succeed");

        // Unique per run: these tests share one server with every sibling.
        let target = format!(
            "enoiko_restore_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let restore = RestoreService::new(admin_url());
        let report = restore
            .prepare(
                &summary.layout.dir,
                &target,
                // A binary at least as new as the bundle, which is the
                // "equal head" case; the older-bundle case is §4's.
                &caps_for(20_991_231_000_000),
            )
            .await;

        // Clean up before asserting, so a failed assertion does not leave a
        // database behind on the shared server.
        let admin = sqlx::PgPool::connect(&admin_url()).await.expect("admin");
        let _ = sqlx::query(&format!(
            "DROP DATABASE IF EXISTS \"{target}\" WITH (FORCE)"
        ))
        .execute(&admin)
        .await;
        admin.close().await;
        crate::integration_test_support::drop_private_database(pool.as_ref(), &source_url).await;

        let report = report.expect("restore must succeed");
        assert_eq!(report.target_database, target);
        assert_eq!(report.bundle_head, "20261215120000");
    }

    /// Pre-flight refuses before creating anything. The database must not
    /// exist afterwards — a refused restore that leaves a half-built green
    /// side behind is a refusal an operator has to clean up after.
    #[tokio::test]
    async fn a_bundle_from_the_future_is_refused_before_a_database_exists() {
        let (raw_pool, schema) = crate::integration_test_support::private_schema_pool(
            "restore_future",
            crate::integration_test_support::SchemaFallback::PublicVisible,
        )
        .await;
        let pool = Arc::new(raw_pool);
        crate::integration_test_support::seed_migration_history(pool.as_ref()).await;

        let dir = TempDir::new().unwrap();
        let backend = Arc::new(LocalBlobBackend::new(&dir.path().join("blobs")));
        backend.initialize().await.expect("init backend");
        let backup = BackupService::new(
            pool.clone(),
            backend,
            Arc::new(BackendWriteGate::new()),
            test_db_url(),
            "roundtrip".to_string(),
            None,
        );
        let dest = dir.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let summary = backup
            .create_bundle(&dest, BundleProfile::Dr)
            .await
            .expect("backup must succeed");

        let target = format!(
            "enoiko_refused_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let restore = RestoreService::new(admin_url());
        // A binary OLDER than the bundle: the asymmetric rule refuses.
        let err = restore
            .prepare(&summary.layout.dir, &target, &caps_for(20_200_101_000_000))
            .await
            .expect_err("a newer bundle must be refused");

        let admin = sqlx::PgPool::connect(&admin_url()).await.expect("admin");
        let created: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM pg_database WHERE datname = $1")
                .bind(&target)
                .fetch_optional(&admin)
                .await
                .expect("query pg_database");
        let _ = sqlx::query(&format!(
            "DROP DATABASE IF EXISTS \"{target}\" WITH (FORCE)"
        ))
        .execute(&admin)
        .await;
        crate::integration_test_support::drop_private_schema(pool.as_ref(), &schema).await;
        admin.close().await;

        assert!(
            err.to_string().contains("newer than this binary"),
            "the refusal must name the cause: {err}"
        );
        assert!(
            created.is_none(),
            "pre-flight must refuse BEFORE creating the green database — a \
             refusal should leave nothing to clean up"
        );
    }
}
