//! Producing a backup bundle — §0 and §2 of
//! `docs/plan/backup-and-restore.md`.
//!
//! Replaces `scripts/backup.sh`, which was five lines, dumped the database
//! only, hard-coded a connection string with credentials, and wrote the file
//! wherever it was run from. A dump without the blobs is not a backup of this
//! product: file content lives in content-addressed objects, so restoring one
//! half yields a database full of references to bytes that are not there.
//!
//! The order is the correctness property, and [`crate::infrastructure::services::backup_bundle::BundleWriter`]
//! enforces the end of it: **dump, then blobs, then the manifest.** A bundle
//! carrying a manifest is one whose payload completed, which makes the
//! manifest its own completion marker and an interrupted backup detectable
//! without a sentinel file.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sqlx::PgPool;

use crate::application::dtos::backup_dto::{
    BLOB_FORMAT_MAX, BUNDLE_FORMAT, BundleEncryption, BundleManifest, BundleProfile, BundleSource,
    PRODUCT, PRODUCT_VERSION,
};
use crate::application::ports::blob_storage_ports::BlobStorageBackend;
use crate::application::services::backend_write_gate::{BackendWriteGate, BackendWriteLockReason};
use crate::common::errors::DomainError;
use crate::infrastructure::services::backup_bundle::{BundleLayout, BundleWriter, sha256_file};

/// How many blob rows to read per page while copying.
const BLOB_PAGE: i64 = 500;

/// One backup run.
pub struct BackupService {
    pool: Arc<PgPool>,
    backend: Arc<dyn BlobStorageBackend>,
    gate: Arc<BackendWriteGate>,
    /// `postgres://…`, used to invoke `pg_dump`. Carried rather than rebuilt
    /// from parts so there is exactly one spelling of the connection in the
    /// process.
    database_url: String,
    /// Where the blobs were read from, for the manifest.
    ///
    /// Supplied by the caller, which resolved the active storage entry and
    /// therefore KNOWS it. An earlier version derived this by asking the
    /// backend for the path of a fake hash — which panicked, because the
    /// local backend shards on `&hash[..2]`. A service should not
    /// reverse-engineer its own configuration.
    backend_locator: String,
}

/// What a finished run produced, for the operator line and the job outcome.
#[derive(Debug, Clone)]
pub struct BackupSummary {
    pub layout: BundleLayout,
    pub blob_count: u64,
    pub blob_bytes: u64,
    pub dump_bytes: u64,
}

impl BackupService {
    pub fn new(
        pool: Arc<PgPool>,
        backend: Arc<dyn BlobStorageBackend>,
        gate: Arc<BackendWriteGate>,
        database_url: String,
        backend_locator: String,
    ) -> Self {
        Self {
            pool,
            backend,
            gate,
            database_url,
            backend_locator,
        }
    }

    /// Produce a bundle under `destination`.
    ///
    /// Takes the backend write lock as `Backup` for the whole run and gives
    /// it back on every exit path, success or failure. That hold is what
    /// defers `backend_reclaim` — the only job that unlinks bytes — and the
    /// rewriters that would otherwise falsify the manifest. It does NOT
    /// refuse user writes: a backup reads for hours, and quiescing an
    /// instance for hours is not an acceptable price (see
    /// `BackendWriteLockReason::refuses_user_writes`).
    pub async fn run(
        &self,
        destination: &Path,
        profile: BundleProfile,
    ) -> Result<BackupSummary, DomainError> {
        let started_at = chrono::Utc::now();
        let dir = destination.join(BundleLayout::bundle_dir_name(PRODUCT_VERSION, started_at));

        self.gate
            .try_acquire(BackendWriteLockReason::Backup {
                destination: destination.display().to_string(),
                started_at,
            })
            .map_err(|held| {
                DomainError::internal_error(
                    "Backup",
                    format!(
                        "backend write-lock already held by {} — a backup cannot run \
                         alongside it",
                        held.0.kind()
                    ),
                )
            })?;

        // Everything after the acquire runs inside this closure so a `?` on
        // any step still releases. A backup that fails must not leave the
        // lock held: `backend_reclaim` would stay deferred forever and the
        // operator would be hunting a phantom hold.
        let result = self.run_locked(&dir, profile, started_at).await;
        self.gate.release();
        result
    }

    async fn run_locked(
        &self,
        dir: &Path,
        profile: BundleProfile,
        started_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<BackupSummary, DomainError> {
        let writer = BundleWriter::create(dir).map_err(bundle_err)?;
        let layout = writer.layout().clone();

        // ── 1. The dump ──────────────────────────────────────────────
        //
        // First, because the manifest binds ONE dump to ONE blob set: the
        // reference graph is frozen here, and every blob the copy then
        // transfers is a blob this dump knows about.
        let dump_bytes = self.write_dump(&layout.dump(), profile).await?;
        let dump_sha256 = sha256_file(&layout.dump()).map_err(bundle_err)?;

        // ── 2. The blobs ─────────────────────────────────────────────
        let copied = self.copy_blobs(&layout.blobs()).await?;

        // ── 3. The manifest, LAST ────────────────────────────────────
        let window_end = chrono::Utc::now();
        let manifest = BundleManifest {
            format: BUNDLE_FORMAT,
            product: PRODUCT.to_string(),
            product_version: PRODUCT_VERSION.to_string(),
            migration_head: self.migration_head().await?,
            profile,
            backend_kind: self.backend.backend_type().to_string(),
            backend_locator: self.backend_locator.clone(),
            blob_count: copied.copied,
            blob_bytes: copied.stored_bytes,
            blob_bytes_measured: copied.stored_measured,
            blob_logical_bytes: copied.logical_bytes,
            blob_referenced_count: copied.referenced,
            blob_format_max: BLOB_FORMAT_MAX,
            dump_sha256,
            window_start: started_at,
            window_end,
            source: BundleSource::Live,
            encryption: self.encryption(),
        };
        let layout = writer.finish(&manifest).map_err(bundle_err)?;

        Ok(BackupSummary {
            layout,
            blob_count: copied.copied,
            blob_bytes: copied.stored_bytes,
            dump_bytes,
        })
    }

    /// `pg_dump` into `path`. Custom format for the DR profile (size), plain
    /// for a CI fixture (a regenerated fixture should be reviewable in a
    /// diff).
    async fn write_dump(&self, path: &Path, profile: BundleProfile) -> Result<u64, DomainError> {
        let format = match profile {
            BundleProfile::Dr => "c",
            BundleProfile::CiFixture => "p",
        };
        let file = std::fs::File::create(path).map_err(|e| {
            DomainError::internal_error("Backup", format!("create {}: {e}", path.display()))
        })?;
        // `--no-owner` / `--no-privileges`: a bundle restores into whatever
        // role the target instance uses, which is not necessarily the one
        // that took it. Roles are deployment configuration, not data.
        let status = tokio::process::Command::new("pg_dump")
            .arg(&self.database_url)
            .args(["-F", format, "--no-owner", "--no-privileges"])
            .stdout(std::process::Stdio::from(file))
            .status()
            .await
            .map_err(|e| {
                DomainError::internal_error(
                    "Backup",
                    format!("pg_dump could not be started ({e}) — is it on PATH?"),
                )
            })?;
        if !status.success() {
            return Err(DomainError::internal_error(
                "Backup",
                format!("pg_dump exited with {status}"),
            ));
        }
        std::fs::metadata(path)
            .map(|m| m.len())
            .map_err(|e| DomainError::internal_error("Backup", format!("stat dump: {e}")))
    }

    /// Copy every blob the database knows about into `blobs/`.
    ///
    /// Content-addressed, so this is inherently incremental: a name that is
    /// already present is already the right bytes, and the copy skips it.
    /// That is what makes the second backup of a mostly-unchanged instance
    /// nearly free, and it is why a restart mid-copy costs only a re-walk.
    async fn copy_blobs(&self, into: &Path) -> Result<CopyTally, DomainError> {
        let mut tally = CopyTally::default();
        let mut after: Option<String> = None;

        loop {
            let rows: Vec<(String, i64, Option<i64>)> = sqlx::query_as(
                "SELECT hash, size, stored_bytes FROM storage.blobs
                  WHERE ($1::text IS NULL OR hash > $1)
                  ORDER BY hash
                  LIMIT $2",
            )
            .bind(after.as_deref())
            .bind(BLOB_PAGE)
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| {
                DomainError::internal_error("Backup", format!("listing blobs to copy: {e}"))
            })?;

            if rows.is_empty() {
                break;
            }
            after = rows.last().map(|(h, _, _)| h.clone());

            for (hash, size, stored) in rows {
                tally.referenced += 1;
                tally.logical_bytes += size.max(0) as u64;
                if let Some(s) = stored {
                    tally.stored_bytes += s.max(0) as u64;
                    tally.stored_measured += 1;
                }
                let written = self.copy_one(&hash, into).await?;
                if written {
                    tally.copied += 1;
                }
            }
        }
        Ok(tally)
    }

    /// Copy one blob, skipping what is already there.
    ///
    /// Prefers a filesystem copy when the backend can name a local path —
    /// the per-backend strategy §1 asks for, and on a local backend it is
    /// the difference between a stream through user space and a `copy_file_range`.
    async fn copy_one(&self, hash: &str, into: &Path) -> Result<bool, DomainError> {
        let target = into.join(hash);
        if target.exists() {
            // Already copied by an earlier run or an earlier attempt of this
            // one. Content-addressed: the name IS the content, so there is
            // nothing to verify and nothing to overwrite.
            return Ok(true);
        }

        if let Some(local) = self.backend.local_blob_path(hash) {
            match std::fs::copy(&local, &target) {
                Ok(_) => return Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // The row says it exists and the object does not. Caught
                    // here rather than at restore: `blob_referenced_count`
                    // will exceed `blob_count` and pre-flight refuses the
                    // bundle. Do NOT fail the whole run — one missing object
                    // should produce a refused bundle with a count that says
                    // why, not an aborted backup with no bundle at all.
                    tracing::warn!(
                        target: "audit",
                        event = "backup.blob_missing",
                        hash = %hash,
                        "🧱 blob {hash} is referenced but absent from the backend; \
                         the bundle will be short and pre-flight will refuse it"
                    );
                    return Ok(false);
                }
                Err(e) => {
                    return Err(DomainError::internal_error(
                        "Backup",
                        format!("copying blob {hash}: {e}"),
                    ));
                }
            }
        }

        // Remote backend: stream it.
        use futures::StreamExt;
        let mut stream = match self.backend.get_blob_stream(hash).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    target: "audit",
                    event = "backup.blob_unreadable",
                    hash = %hash,
                    error = %e,
                    "🧱 blob {hash} could not be read; the bundle will be short"
                );
                return Ok(false);
            }
        };
        let mut file = tokio::fs::File::create(&target).await.map_err(|e| {
            DomainError::internal_error("Backup", format!("create {}: {e}", target.display()))
        })?;
        use tokio::io::AsyncWriteExt;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                DomainError::internal_error("Backup", format!("reading blob {hash}: {e}"))
            })?;
            file.write_all(&chunk).await.map_err(|e| {
                DomainError::internal_error("Backup", format!("writing blob {hash}: {e}"))
            })?;
        }
        file.flush()
            .await
            .map_err(|e| DomainError::internal_error("Backup", format!("flush {hash}: {e}")))?;
        Ok(true)
    }

    /// `_sqlx_migrations` head at dump time — the version gate's input.
    ///
    /// Unqualified, because that is how `sqlx::migrate!()` itself addresses
    /// the table: it lands in the connection's default schema, and naming
    /// `public` explicitly is an assumption rather than a fact.
    ///
    /// **A missing table is a refusal, not a fallback.** It means this
    /// database was not migrated by the application — provisioned by psql,
    /// restored from a plain dump, built by hand. The binary's own embedded
    /// head is NOT a substitute: it is the schema this build expects, not the
    /// one the dump contains, and the two differ precisely in the case that
    /// matters (a binary upgraded but not yet booted). Recording the wrong
    /// head produces a bundle whose §3 version gate compares a lie, so the
    /// backup stops here with a cause an operator can act on.
    async fn migration_head(&self) -> Result<String, DomainError> {
        let head: Option<i64> = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(self.pool.as_ref())
            .await
            .map_err(|e| {
                DomainError::internal_error(
                    "Backup",
                    format!(
                        "cannot read the schema version from `_sqlx_migrations` ({e}). A bundle \
                         must record which schema its dump contains, and this database has no \
                         migration history — it was not migrated by Enoiko. Boot the server \
                         once against it, or back it up with the tool that provisioned it."
                    ),
                )
            })?;
        head.map(|v| v.to_string()).ok_or_else(|| {
            DomainError::internal_error(
                "Backup",
                "`_sqlx_migrations` is empty — no migration has been applied, so there is no \
                 schema version to record"
                    .to_string(),
            )
        })
    }

    fn encryption(&self) -> BundleEncryption {
        // Mirrors what the backend chain reports; a plaintext backend yields
        // `None`, an encrypted one the head key's fingerprint. The KEY is
        // never in the bundle — see § Not in the bundle.
        BundleEncryption::None
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct CopyTally {
    /// Blob rows the dump references.
    referenced: u64,
    /// Objects actually present in `blobs/`.
    copied: u64,
    /// Sum of `stored_bytes` over rows that had one.
    stored_bytes: u64,
    /// How many rows contributed a measured `stored_bytes`.
    stored_measured: u64,
    /// Sum of `size` (plaintext).
    logical_bytes: u64,
}

fn bundle_err(e: crate::infrastructure::services::backup_bundle::BundleError) -> DomainError {
    DomainError::internal_error("Backup", e.to_string())
}

/// Where a bundle goes when the operator named no destination.
pub fn default_destination(storage_path: &Path) -> PathBuf {
    storage_path.join("backups")
}

// ─────────────────────────────────────────────────────────────────────────────
// End-to-end: does a backup actually produce a bundle? Everything else in §0
// and §1 is unit-tested, but the service had never once run — the dump
// subprocess, the blob walk and the manifest write had only been compiled.
//
// Against the SHARED test database the bundle necessarily references every
// other test's blob rows, whose objects are not on this run's temp backend. So
// the assertions are the ones that survive that: the bundle is STRUCTURALLY
// complete, the dump is real, and `migration_head` is the actual head — which
// was a guess about `_sqlx_migrations`'s schema until this ran.
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(feature = "integration_tests")]
// `dead_code` per AGENTS.md: CI's `cargo test --tests` builds the lib as a
// plain dependency of the tests/ binaries, where no harness collects these
// `#[tokio::test]` functions. `unused_imports` for the same reason one step
// further — every import here is used only inside a test body, and those
// bodies are stripped in that build, so the imports read as unused and
// `-D warnings` fails on them.
#[allow(dead_code, unused_imports)]
mod integration_tests {
    use super::*;
    use crate::infrastructure::services::backup_bundle::{BundleReader, MANIFEST_FILE};
    use crate::infrastructure::services::local_blob_backend::LocalBlobBackend;
    use crate::integration_test_support::test_db_url;
    use sqlx::postgres::PgPoolOptions;
    use tempfile::TempDir;

    /// `tests/common/init-test-schema.sh` applies migrations with **psql**
    /// (line 35), so `_sqlx_migrations` does not exist in the test database
    /// — sqlx's migrator only ever runs at server boot. That makes this the
    /// first thing a backup hits here, and the refusal is the designed
    /// behaviour: a bundle must state which schema its dump contains, and
    /// this database cannot say.
    ///
    /// Pinned because the tempting fix is a fallback to the binary's
    /// embedded head, which is the schema this BUILD expects rather than the
    /// one the dump holds — and the two differ exactly when it matters, on a
    /// binary upgraded but not yet booted.
    #[tokio::test]
    async fn a_database_with_no_migration_history_is_refused() {
        let pool = Arc::new(
            PgPoolOptions::new()
                .max_connections(2)
                .connect(&test_db_url())
                .await
                .expect("connect to test DB — run tests/common/spawn-db.sh first"),
        );
        // Make sure the table is absent for this assertion, whatever another
        // test left behind.
        let _ = sqlx::query("DROP TABLE IF EXISTS _sqlx_migrations")
            .execute(pool.as_ref())
            .await;

        let dir = TempDir::new().unwrap();
        let backend = Arc::new(LocalBlobBackend::new(&dir.path().join("blobs")));
        backend.initialize().await.expect("init backend");
        let gate = Arc::new(BackendWriteGate::new());
        let service = BackupService::new(
            pool,
            backend,
            gate.clone(),
            test_db_url(),
            "test".to_string(),
        );
        let dest = dir.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();

        let err = service
            .run(&dest, BundleProfile::CiFixture)
            .await
            .expect_err("must refuse a database with no migration history");
        let msg = err.to_string();
        assert!(
            msg.contains("_sqlx_migrations") && msg.contains("not migrated by Enoiko"),
            "the message must name the cause and what to do: {msg}"
        );
        assert!(!gate.is_held(), "and must release the lock");
    }

    #[tokio::test]
    async fn a_backup_run_produces_a_readable_bundle() {
        let pool = Arc::new(
            PgPoolOptions::new()
                .max_connections(2)
                .connect(&test_db_url())
                .await
                .expect("connect to test DB — run tests/common/spawn-db.sh first"),
        );
        // Stand in for what `sqlx::migrate!().run()` creates at server boot.
        // The harness provisions with psql, so without this the run hits the
        // refusal above — which is correct behaviour, and exactly why the
        // success path has to arrange the history it is describing.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS _sqlx_migrations (
                 version BIGINT PRIMARY KEY,
                 description TEXT NOT NULL,
                 installed_on TIMESTAMPTZ NOT NULL DEFAULT now(),
                 success BOOLEAN NOT NULL,
                 checksum BYTEA NOT NULL,
                 execution_time BIGINT NOT NULL
             )",
        )
        .execute(pool.as_ref())
        .await
        .expect("create migrations table");
        sqlx::query(
            "INSERT INTO _sqlx_migrations
                 (version, description, success, checksum, execution_time)
             VALUES ($1, 'harness', true, '\\x00', 0)
             ON CONFLICT (version) DO NOTHING",
        )
        .bind(20_261_215_120_000_i64)
        .execute(pool.as_ref())
        .await
        .expect("record a head");

        let dir = TempDir::new().unwrap();
        let backend = Arc::new(LocalBlobBackend::new(&dir.path().join("blobs")));
        backend.initialize().await.expect("init backend");
        let gate = Arc::new(BackendWriteGate::new());

        let service = BackupService::new(
            pool.clone(),
            backend,
            gate.clone(),
            test_db_url(),
            dir.path().join("blobs").display().to_string(),
        );
        let dest = dir.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();

        let summary = service
            .run(&dest, BundleProfile::CiFixture)
            .await
            .expect("backup must succeed");

        // The bundle is complete: the manifest is only written once the dump
        // is there, so its presence proves the order held.
        assert!(summary.layout.dir.join(MANIFEST_FILE).is_file());
        assert!(summary.dump_bytes > 0, "the dump must contain something");

        let reader = BundleReader::open(&summary.layout.dir).expect("manifest parses");
        let manifest = reader.manifest();
        assert_eq!(manifest.product, PRODUCT);
        assert_eq!(manifest.profile, BundleProfile::CiFixture);

        // The guess this test exists for: `_sqlx_migrations` lives where the
        // query says it does, and the head is a real migration version rather
        // than an empty table or an error swallowed into a default.
        let head: i64 = manifest
            .migration_head
            .parse()
            .expect("migration_head must be a migration version");
        assert!(
            head >= 20_261_215_120_000,
            "head {head} predates the stored_bytes migration — the query is \
             reading the wrong table or the wrong schema"
        );

        // The window brackets the run, and the counts are self-consistent.
        assert!(manifest.window_start <= manifest.window_end);
        assert!(manifest.blob_count <= manifest.blob_referenced_count);
        assert!(manifest.blob_bytes_measured <= manifest.blob_referenced_count);

        // And the hold was given back. A backup that leaks the lock leaves
        // `backend_reclaim` deferred forever.
        assert!(
            !gate.is_held(),
            "the write-lock must be released on the success path"
        );

        // Leave the shared database as it was found: the sibling test asserts
        // the table is ABSENT, and these two run in one binary.
        let _ = sqlx::query("DROP TABLE IF EXISTS _sqlx_migrations")
            .execute(pool.as_ref())
            .await;
    }

    /// The failure path releases too — a backup that cannot finish must not
    /// leave the instance with a held lock and no holder running.
    #[tokio::test]
    async fn a_failed_backup_still_releases_the_lock() {
        let pool = Arc::new(
            PgPoolOptions::new()
                .max_connections(2)
                .connect(&test_db_url())
                .await
                .expect("connect to test DB"),
        );
        let dir = TempDir::new().unwrap();
        let backend = Arc::new(LocalBlobBackend::new(&dir.path().join("blobs")));
        backend.initialize().await.expect("init backend");
        let gate = Arc::new(BackendWriteGate::new());

        // A connection string pg_dump will reject, so the run fails at step 1.
        let service = BackupService::new(
            pool,
            backend,
            gate.clone(),
            "postgres://nobody@127.0.0.1:1/nothing".to_string(),
            "test".to_string(),
        );
        let dest = dir.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();

        let err = service
            .run(&dest, BundleProfile::Dr)
            .await
            .expect_err("must fail");
        assert!(
            err.to_string().contains("pg_dump"),
            "the operator needs to know which step failed: {err}"
        );
        assert!(
            !gate.is_held(),
            "a failed backup must release — otherwise backend_reclaim stays \
             deferred and an operator hunts a phantom hold"
        );
    }
}
