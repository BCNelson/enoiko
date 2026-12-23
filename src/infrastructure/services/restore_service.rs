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

use crate::application::dtos::backup_dto::{DumpFormat, RestoreCapabilities};
use crate::application::ports::blob_storage_ports::BlobStorageBackend;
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

        // ── 3. Replay the dump, WITHOUT --create ─────────────────────
        //
        // `--create` would take the database name from the DUMP, so an old
        // bundle would resurrect the old name — the fork-rename trap in §1
        // § Naming. The target is named by the caller and created above.
        //
        // The TOOL comes from the manifest's profile, because the format does:
        // `pg_restore` reads archive formats only and rejects a plain dump
        // outright ("input file appears to be a text format dump"). A fixture
        // bundle is plain SQL on purpose — reviewable in a diff, greppable by
        // the recorder's credential sweep — so it has to go through `psql`,
        // and deciding that here from `DumpFormat` is what keeps the two sides
        // from disagreeing again.
        let target_url = self.database_url(target_database);
        let dump = reader.layout().dump();
        let (tool, status) = match manifest.profile.dump_format() {
            DumpFormat::Custom => (
                "pg_restore",
                tokio::process::Command::new("pg_restore")
                    .args(["--no-owner", "--no-privileges", "--dbname", &target_url])
                    .arg(&dump)
                    .status()
                    .await,
            ),
            DumpFormat::PlainSql => (
                "psql",
                tokio::process::Command::new("psql")
                    .args([
                        // ON_ERROR_STOP, because psql's DEFAULT is to carry on
                        // past a failed statement and exit 0 — a half-restored
                        // database reported as a success, which is the one
                        // outcome a restore must never produce.
                        "--set",
                        "ON_ERROR_STOP=1",
                        // All or nothing: a dump that fails halfway leaves the
                        // green database empty rather than partially filled.
                        "--single-transaction",
                        "--quiet",
                        "--dbname",
                        &target_url,
                        "--file",
                    ])
                    .arg(&dump)
                    .status()
                    .await,
            ),
        };
        let status = status.map_err(|e| {
            DomainError::internal_error(
                "Restore",
                format!("{tool} could not be started ({e}) — is it on PATH?"),
            )
        })?;
        if !status.success() {
            return Err(DomainError::internal_error(
                "Restore",
                format!(
                    "{tool} exited with {status} restoring into `{target_database}`. The \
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
    /// Drop a database this service created.
    ///
    /// The other half of `create_database`, and public because §7's exercise
    /// is the restore path MINUS the promote: it needs to tear down the green
    /// side it just verified, and a job reaching for `DROP DATABASE` itself
    /// would be a second implementation of the one operation here that is
    /// irreversible.
    ///
    /// `WITH (FORCE)` because a pool may still hold an idle connection to it;
    /// without it the drop fails with "database is being accessed by other
    /// users" and leaves a scratch database behind on every run.
    pub async fn drop_database(&self, name: &str) -> Result<(), DomainError> {
        if !Self::is_safe_identifier(name) {
            return Err(DomainError::validation_error(format!(
                "`{name}` is not a valid database identifier"
            )));
        }
        let admin = sqlx::PgPool::connect(&self.admin_url).await.map_err(|e| {
            DomainError::internal_error("Restore", format!("connecting as admin: {e}"))
        })?;
        let result = sqlx::query(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
            .execute(&admin)
            .await;
        admin.close().await;
        result.map_err(|e| {
            DomainError::internal_error("Restore", format!("dropping `{name}`: {e}"))
        })?;
        Ok(())
    }

    /// Is this safe to interpolate into `CREATE`/`DROP DATABASE`?
    ///
    /// Those take an IDENTIFIER, not a value, so there is no bind parameter to
    /// use and the name is validated instead — which is why both call sites
    /// check rather than warn. One function because both of them must agree:
    /// a name `create` accepts and `drop` refuses is a database nobody can
    /// remove.
    fn is_safe_identifier(name: &str) -> bool {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }

    async fn create_database(&self, name: &str) -> Result<(), DomainError> {
        if !Self::is_safe_identifier(name) {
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
/// What an `import_blobs` run did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ImportReport {
    /// Objects written into the backend by this run.
    pub imported: u64,
    /// Objects already present, so already correct — the name is the content.
    pub skipped: u64,
    /// Bytes the backend reports written, which is the FRAMED size (OXCPT
    /// header, nonce and tag), not the logical one. The same number
    /// `storage.blobs.stored_bytes` carries, per §0b.
    pub stored_bytes: u64,
}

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
    /// Import the bundle's blob objects into a live backend.
    ///
    /// The other half of a restore. `verify` proves the objects are in the
    /// BUNDLE; this is what puts them where a running server will look for
    /// them, and without it a restored database lists every file at the right
    /// size and serves none of their bytes.
    ///
    /// **Through the backend API, never a `cp` into `.blobs`.** The local
    /// backend writes each object into `.dedup_temp/` and `rename(2)`s it into
    /// place only once the bytes are down (`local_blob_backend.rs:286-298`),
    /// so importing this way inherits atomicity for free — plus S3 and Azure
    /// working without a second implementation, plus the backend's own
    /// layout, which is sharded by hash prefix while the bundle is flat.
    ///
    /// **Every object is re-hashed before it is accepted, and this is the one
    /// place that must be.** A content-addressed store cannot notice
    /// corruption later: let bad bytes occupy `<hash>`, and dedup will SKIP a
    /// future legitimate upload of that same content — the name is already
    /// present — and serve the corruption forever, to every file that dedupes
    /// against it. `verify` skips re-hashing deliberately (bit-rot has its own
    /// schedule, §6) because it only reads; an import writes, so it pays.
    ///
    /// Idempotent by construction: the name IS the content, so an object
    /// already present is already correct, and a half-finished import leaves
    /// objects nothing references — harmless, and `backend_reclaim` collects
    /// them. There is nothing to roll back, hence no pivot for this half.
    pub async fn import_blobs(
        &self,
        bundle: &Path,
        backend: &dyn BlobStorageBackend,
    ) -> Result<ImportReport, DomainError> {
        let reader = BundleReader::open(bundle).map_err(bundle_err)?;

        let mut report = ImportReport::default();
        let mut imported_hashes = Vec::new();

        // One bucket at a time: `blobs/<aa>/<hash>.blob` mirrors the backend's
        // own layout, and scanning per shard keeps peak memory at a fraction
        // of the corpus listing rather than all of it.
        for shard in reader.shards().map_err(bundle_err)? {
            for (hash, path) in reader.objects_in(&shard).map_err(bundle_err)? {
                let hash = hash.as_str();

                if backend.blob_exists(hash).await? {
                    report.skipped += 1;
                    continue;
                }

                // Re-hash BEFORE the name is occupied. A mismatch means the
                // bundle itself is damaged, so refuse the whole import rather
                // than carry on: the operator needs to go back to another copy,
                // and a partial import they believe is complete is how a restore
                // turns into silent data loss.
                let actual =
                    crate::infrastructure::services::blob_handler::BlobHandler::hash_file(&path)
                        .await
                        .map_err(|e| {
                            DomainError::internal_error(
                                "Restore",
                                format!("re-hashing {hash}: {e}"),
                            )
                        })?;
                if actual != hash {
                    tracing::error!(
                        target: "audit",
                        event = "restore.blob_corrupt",
                        reason = "hash_mismatch",
                        expected = %hash,
                        actual = %actual,
                        "🧱 bundle object {hash} hashes to {actual}; refusing the import"
                    );
                    return Err(DomainError::internal_error(
                        "Restore",
                        format!(
                            "bundle object {hash} hashes to {actual}. The bundle is damaged —                          restore from another copy. Nothing was written under a wrong name,                          so the backend is unchanged by this object."
                        ),
                    ));
                }

                // Stage a COPY, because `put_blob` consumes what it is given:
                // the local backend `rename(2)`s the source into place, or
                // copy-and-deletes it across filesystems, and deletes it outright
                // when the target already exists. Handing it the bundle's own
                // object would make a restore EAT THE BACKUP as it went — and a
                // half-finished import would then leave neither a whole bundle
                // nor a whole backend. Found by asserting idempotency: the second
                // run reported nothing to skip, because the first had emptied the
                // bundle's `blobs/`.
                let staged = tempfile::Builder::new()
                    .prefix("enoiko-restore-")
                    .tempfile()
                    .map_err(|e| {
                        DomainError::internal_error("Restore", format!("staging {hash}: {e}"))
                    })?;
                std::fs::copy(&path, staged.path()).map_err(|e| {
                    DomainError::internal_error("Restore", format!("staging {hash}: {e}"))
                })?;
                // `TempPath` removes the file on drop if it is still there, which
                // covers the error paths; on success `put_blob` has moved it and
                // the removal is a no-op tempfile ignores.
                let staged = staged.into_temp_path();

                let stored = backend.put_blob(hash, &staged).await?;
                report.imported += 1;
                report.stored_bytes += stored;
                imported_hashes.push(hash.to_string());
            }
        }

        // Durability once, at the end: a per-object fsync would make a large
        // corpus crawl, and an import that is lost to a crash is simply run
        // again — it is idempotent.
        backend.sync_blobs(&imported_hashes).await?;

        tracing::info!(
            target: "audit",
            event = "restore.blobs_imported",
            imported = report.imported,
            skipped = report.skipped,
            stored_bytes = report.stored_bytes,
            "🧱 imported {} objects ({} already present)",
            report.imported,
            report.skipped,
        );
        Ok(report)
    }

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
                // `blobs/<aa>/<hash>.blob` first, then the flat name: a
                // bundle written before the layout matched the backend has
                // its objects directly under `blobs/`, and a verify that
                // only knew the new shape would call every one of them
                // MISSING — reporting data loss against a bundle that is
                // whole. Two `stat`s rather than a set of every hash, so a
                // corpus of millions costs no memory here.
                let present =
                    reader.layout().object_path(&hash).exists() || blobs_dir.join(&hash).exists();
                if !present {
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
        // Objects the bundle actually holds, counted the way they are
        // stored: one shard at a time, so this stays flat in memory however
        // large the corpus.
        let mut present = 0u64;
        for shard in reader.shards().map_err(bundle_err)? {
            present += reader.objects_in(&shard).map_err(bundle_err)?.len() as u64;
        }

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
    // The constants live on the DTO, not on the bundle module that
    // re-imports them privately.
    use crate::application::dtos::backup_dto::{
        BUNDLE_FORMAT, BundleEncryption, BundleManifest, BundleProfile, BundleSource, PRODUCT,
    };
    use crate::infrastructure::services::backup_bundle::BundleWriter;
    use crate::infrastructure::services::local_blob_backend::LocalBlobBackend;
    use std::path::PathBuf;
    use tempfile::TempDir;

    /// A whole bundle holding exactly the objects given as `(name, bytes)`.
    ///
    /// The name is written as given rather than derived from the bytes, which
    /// is the point: a corrupt bundle is one whose object does NOT hash to the
    /// name it is filed under, and a fixture that computes the name can never
    /// express that.
    fn bundle_with(root: &Path, objects: &[(&str, &[u8])]) -> PathBuf {
        let writer = BundleWriter::create(root.join("bundle")).expect("create");
        std::fs::write(writer.layout().dump(), b"-- dump --").expect("dump");
        for (name, bytes) in objects {
            std::fs::write(writer.layout().blobs().join(name), bytes).expect("object");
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
            blob_hash_sum: None,
            blob_format_max: 1,
            dump_sha256: String::new(),
            window_start: chrono::DateTime::from_timestamp(1_765_000_000, 0).unwrap(),
            window_end: chrono::DateTime::from_timestamp(1_765_000_042, 0).unwrap(),
            source: BundleSource::Live,
            encryption: BundleEncryption::None,
        };
        writer.finish(&manifest).expect("finish").dir
    }

    fn blake3_of(bytes: &[u8]) -> String {
        blake3::hash(bytes).to_hex().to_string()
    }

    /// The poisoning rule from §3, and the reason `import_blobs` re-hashes
    /// where `verify` deliberately does not.
    ///
    /// If bytes that do not hash to `<name>` are allowed to occupy `<name>`,
    /// dedup will SKIP a future legitimate upload of that content — the name
    /// is already present — and serve the corruption to every file that
    /// dedupes against it, forever, with no later check able to notice.
    ///
    /// So the assertion is not merely "it returned an error": it is that the
    /// name is still FREE afterwards. An import that refused but left the
    /// object behind would satisfy a status-only assertion and poison the
    /// store anyway.
    #[tokio::test]
    async fn an_object_that_does_not_hash_to_its_name_is_refused_and_not_stored() {
        let tmp = TempDir::new().unwrap();
        let honest = b"the content this object claims to be".as_slice();
        let name = blake3_of(honest);
        // Filed under `name`, holding something else entirely.
        let bundle = bundle_with(tmp.path(), &[(name.as_str(), b"tampered")]);

        let backend = LocalBlobBackend::new(&tmp.path().join("store"));
        backend.initialize().await.expect("init");

        let svc = RestoreService::new("postgres://u:p@localhost:5432/postgres".to_string());
        let err = svc
            .import_blobs(&bundle, &backend)
            .await
            .expect_err("a mismatched object must be refused");
        let msg = err.to_string();
        assert!(
            msg.contains(&name) && msg.contains("damaged"),
            "the message must name the object and say the bundle is damaged: {msg}"
        );

        assert!(
            !backend.blob_exists(&name).await.expect("exists"),
            "THE POINT: the content-addressed name must still be free. Storing \
             the bytes and reporting an error would poison every future upload \
             of the real content."
        );
    }

    /// Ed asked whether a restore into encryption-at-rest works. It does, and
    /// this is why rather than an assurance.
    ///
    /// The two halves have to be symmetric, and they are symmetric by
    /// accident of a decision made elsewhere:
    ///
    ///   * ON THE WAY OUT, `EncryptedBlobBackend::local_blob_path` returns
    ///     `None` ("encrypted blobs cannot be served directly from disk"), so
    ///     the backup's `copy_one` falls through to `get_blob_stream`, which
    ///     DECRYPTS. A bundle therefore holds plaintext — which is also what
    ///     makes `import_blobs`' re-hash correct instead of rejecting every
    ///     object, since the name is the hash of the plaintext.
    ///   * ON THE WAY IN, `put_blob` reads that plaintext, frames and
    ///     encrypts it, and stores it under the PLAINTEXT hash, so dedup and
    ///     `blob_exists` keep working.
    ///
    /// The last assertion is the one that keeps this test honest: it reads the
    /// bytes OFF DISK and insists they are not the plaintext. Without it the
    /// test would pass just as happily against a backend that had quietly
    /// stopped encrypting, which is the failure that matters here — a bundle
    /// restored into what an operator believes is encrypted storage.
    #[tokio::test]
    async fn an_import_into_an_encrypted_backend_round_trips() {
        use crate::infrastructure::services::encrypted_blob_backend::EncryptedBlobBackend;
        use futures::StreamExt;
        use std::sync::Arc;

        let tmp = TempDir::new().unwrap();
        let content = b"plaintext that must come back out".as_slice();
        let name = blake3_of(content);
        let bundle = bundle_with(tmp.path(), &[(name.as_str(), content)]);

        let inner = Arc::new(LocalBlobBackend::new(&tmp.path().join("store")));
        inner.initialize().await.expect("init inner");
        let key = EncryptedBlobBackend::generate_key();
        let backend = EncryptedBlobBackend::new_single_aes(inner.clone(), &key);

        let svc = RestoreService::new("postgres://u:p@localhost:5432/postgres".to_string());
        let report = svc
            .import_blobs(&bundle, &backend)
            .await
            .expect("import into an encrypted backend");
        assert_eq!(report.imported, 1);

        // It is addressable by the PLAINTEXT hash — encryption operates on the
        // payload, never on the key, or dedup would break.
        assert!(backend.blob_exists(&name).await.expect("exists"));

        // And it reads back as what went in.
        let mut stream = backend.get_blob_stream(&name).await.expect("stream");
        let mut got = Vec::new();
        while let Some(chunk) = stream.next().await {
            got.extend_from_slice(&chunk.expect("chunk"));
        }
        assert_eq!(
            got.as_slice(),
            content,
            "the plaintext must survive the trip"
        );

        // THE POINT: what landed on disk is not the plaintext. `stored_bytes`
        // is larger than the content for the same reason — the OXCPT header,
        // nonce and tag.
        let on_disk = std::fs::read(inner.blob_path(&name)).expect("read the stored object");
        assert_ne!(
            on_disk.as_slice(),
            content,
            "the object on disk must be ENCRYPTED; a backend that silently \
             stopped encrypting would satisfy every assertion above"
        );
        assert!(
            on_disk.starts_with(b"OXCPT"),
            "and framed, so a later read knows how to undo it: {:?}",
            &on_disk[..on_disk.len().min(8)]
        );
        assert!(
            report.stored_bytes > content.len() as u64,
            "stored_bytes counts the framed size, not the logical one"
        );
    }

    /// The happy path, and idempotency in the same test because the second
    /// run is what proves the first one wrote under the right name: `skipped`
    /// can only be 1 if `blob_exists` finds what `put_blob` stored.
    #[tokio::test]
    async fn a_sound_object_imports_once_and_is_skipped_thereafter() {
        let tmp = TempDir::new().unwrap();
        let content = b"honest bytes".as_slice();
        let name = blake3_of(content);
        let bundle = bundle_with(tmp.path(), &[(name.as_str(), content)]);

        let backend = LocalBlobBackend::new(&tmp.path().join("store"));
        backend.initialize().await.expect("init");
        let svc = RestoreService::new("postgres://u:p@localhost:5432/postgres".to_string());

        let first = svc.import_blobs(&bundle, &backend).await.expect("import");
        assert_eq!(first.imported, 1, "the object must be imported");
        assert_eq!(first.skipped, 0);
        assert!(backend.blob_exists(&name).await.expect("exists"));

        let second = svc
            .import_blobs(&bundle, &backend)
            .await
            .expect("re-import");
        assert_eq!(second.imported, 0, "nothing left to do");
        assert_eq!(
            second.skipped, 1,
            "the name IS the content, so a present object is already correct"
        );
    }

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
        // DERIVED, not pinned. A literal here has to be hand-updated by every
        // migration, and was — `55fe26e7` bumped it to 20261222120000 this
        // morning and `20261223120000_ctag_maintained_by_trigger.sql` broke it
        // again the same day. The embedded migrator already knows the head, and
        // `integration_test_support.rs` already iterates it, so the assertion
        // can ask instead of being told.
        let expected_head = sqlx::migrate!()
            .iter()
            .last()
            .expect("migrations are embedded")
            .version
            .to_string();
        assert_eq!(report.bundle_head, expected_head);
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
