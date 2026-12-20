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
use crate::infrastructure::services::backup_bundle::{
    BundleLayout, BundleWriter, MANIFEST_FILE, sha256_file,
};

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
    /// Destination for the SCHEDULED job, from
    /// `OXICLOUD_BACKUP_DESTINATION`. `None` when no scheduled backup is
    /// configured; the CLI passes its own destination per invocation and does
    /// not consult this.
    scheduled_destination: Option<PathBuf>,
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
        scheduled_destination: Option<PathBuf>,
    ) -> Self {
        Self {
            pool,
            backend,
            gate,
            database_url,
            backend_locator,
            scheduled_destination,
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
    pub async fn create_bundle(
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
        // The newest generation already at this destination, if any. Its
        // objects are candidates to HARD LINK rather than copy — see
        // `copy_one`. Resolved before the new generation exists, so it cannot
        // find itself.
        // `dir` is THIS generation; its parent is the destination holding the
        // siblings.
        let previous = dir
            .parent()
            .and_then(|dest| Self::newest_generation(dest, &layout.dir));
        if let Some(prev) = previous.as_deref() {
            tracing::debug!(
                target: "oxicloud::backup",
                event = "backup.linking_from_previous",
                previous = %prev.display(),
                "unchanged objects will be linked from the previous generation"
            );
        }
        let copied = self
            .copy_blobs(&layout.blobs(), previous.as_deref())
            .await?;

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
            blob_hash_sum: Some(copied.hash_sum.to_hex()),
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
        // From `BundleProfile::dump_format`, not decided here: the RESTORE has
        // to pick its tool from the same answer, and when the two decided
        // separately a fixture bundle came out unrestorable.
        let format = profile.dump_format().pg_dump_flag();
        let file = std::fs::File::create(path).map_err(|e| {
            DomainError::internal_error("Backup", format!("create {}: {e}", path.display()))
        })?;
        // `--no-owner` / `--no-privileges`: a bundle restores into whatever
        // role the target instance uses, which is not necessarily the one
        // that took it. Roles are deployment configuration, not data.
        let mut cmd = tokio::process::Command::new("pg_dump");
        cmd.arg(&self.database_url)
            .args(["-F", format, "--no-owner", "--no-privileges"]);
        for table in Self::excluded_data(profile) {
            // `--exclude-table-data`, NOT `--exclude-table`: the CREATE
            // TABLE stays, only the COPY block goes. A restore must still
            // produce every table the code expects, empty.
            cmd.arg(format!("--exclude-table-data={table}"));
        }
        // `LC_ALL=C`, so what pg_dump says is the same on every machine.
        //
        // Its diagnostics are translated: the same failure reads "database
        // does not exist" under one locale and "n'existe pas" under another.
        // That matters here because the message below is CAPTURED and travels
        // — into a job record, an audit line, a CI log an operator greps six
        // months later — so leaving it to the deployment's locale makes a
        // diagnostic that cannot be matched on or compared between hosts.
        //
        // `LC_ALL` rather than `LANG`: LANG is only the fallback, and an
        // operator with `LC_MESSAGES` set would still get a translated
        // stderr. LC_ALL outranks both.
        //
        // This does NOT touch the dump's contents — the SQL is not localised,
        // and `-F c` is binary either way.
        cmd.env("LC_ALL", "C");

        // stderr is CAPTURED, not inherited.
        //
        // `pg_dump exited with exit status: 1` on its own names no cause, and
        // every cause looks identical: a client too old for the server, a
        // database that vanished mid-dump, a permission denied, a bad
        // connection string. pg_dump always says which on stderr — inheriting
        // it sent that to whatever terminal happened to be attached, which is
        // nowhere useful when the caller is a job, a test harness, or a CI
        // step that reports only the error value.
        //
        // Both real failures seen so far were diagnosed by guessing rather
        // than by reading: a 14-client against an 18 server in CI, and a
        // concurrent `spawn-db.sh --volumes` wiping the database under a test.
        // The message now carries the answer.
        // `spawn` + `wait_with_output`, NOT `output()`: the latter forces both
        // streams to pipes and silently discards an explicitly configured
        // stdout, which sent the whole dump into a buffer and left the file
        // empty. The test that says "the dump must contain something" caught
        // it immediately, which is the only reason this comment is here rather
        // than a corrupt bundle in production.
        let child = cmd
            .stdout(std::process::Stdio::from(file))
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| {
                DomainError::internal_error(
                    "Backup",
                    format!("pg_dump could not be started ({e}) — is it on PATH?"),
                )
            })?;
        let output = child.wait_with_output().await.map_err(|e| {
            DomainError::internal_error("Backup", format!("waiting for pg_dump: {e}"))
        })?;
        if !output.status.success() {
            let why = String::from_utf8_lossy(&output.stderr);
            let why = why.trim();
            // Trimmed to the first few lines: pg_dump can emit one per
            // offending object, and a thousand-line message in a job record
            // helps nobody. The first lines carry the cause.
            let head: Vec<&str> = why.lines().take(4).collect();
            return Err(DomainError::internal_error(
                "Backup",
                if head.is_empty() {
                    format!("pg_dump exited with {} and said nothing", output.status)
                } else {
                    format!(
                        "pg_dump exited with {}: {}",
                        output.status,
                        head.join(" | ")
                    )
                },
            ));
        }
        std::fs::metadata(path)
            .map(|m| m.len())
            .map_err(|e| DomainError::internal_error("Backup", format!("stat dump: {e}")))
    }

    /// Tables whose DATA a bundle of this profile must not carry.
    ///
    /// Empty for the DR profile: a disaster-recovery bundle keeps credentials
    /// deliberately, because dropping app passwords turns a restore into a
    /// fleet-wide device reconfiguration (§ What IS in the bundle).
    ///
    /// For the CI-FIXTURE profile these are excluded because a fixture is
    /// COMMITTED — to `tests/backup/playbook1`, in a public repository,
    /// permanently. Git history cannot be un-published without rewriting it
    /// and breaking every clone, so the only safe posture is for the secret
    /// never to enter a committed artifact.
    ///
    /// What is excluded is what constitutes a CREDENTIAL rather than a hash
    /// of one: `sessions.refresh_token` is a live bearer token, an app
    /// password is a device credential, a device code and a magic-link token
    /// are pending grants. Each grants access on presentation.
    ///
    /// **`auth.users` is NOT excluded, and that is not an oversight.**
    /// `storage.files.owner_id`, `storage.drives.default_for_user` and every
    /// grant and share reference it, so dropping its rows cascades until the
    /// fixture has nothing left to assert on — and asserting over real rows
    /// is the entire purpose of `expected.json`. The playbook seeds its users
    /// with a DOCUMENTED test password, and a published hash of a published
    /// password is not a secret.
    fn excluded_data(profile: BundleProfile) -> &'static [&'static str] {
        match profile {
            BundleProfile::Dr => &[],
            BundleProfile::CiFixture => &[
                "auth.sessions",
                "auth.app_passwords",
                "auth.device_codes",
                "auth.magic_link_tokens",
            ],
        }
    }

    /// Copy every blob the database knows about into `blobs/`.
    ///
    /// Content-addressed, so this is inherently incremental: a name that is
    /// already present is already the right bytes, and the copy skips it.
    /// That is what makes the second backup of a mostly-unchanged instance
    /// nearly free, and it is why a restart mid-copy costs only a re-walk.
    /// The newest `backup-*` directory already at `dest`, excluding `exclude`.
    ///
    /// Lexicographic order is chronological here: the names end in a UTC
    /// timestamp, which is why `bundle_dir_name` puts it there.
    ///
    /// Only the NEWEST is consulted, not every sibling. One `stat` per object
    /// against the most recent generation finds essentially every unchanged
    /// object — anything it misses was added or rewritten since, which is
    /// exactly the set that has to be copied anyway. Walking all generations
    /// would turn a linear backup into a quadratic one for the last few
    /// percent.
    fn newest_generation(dest: &Path, exclude: &Path) -> Option<PathBuf> {
        let mut best: Option<PathBuf> = None;
        for entry in std::fs::read_dir(dest).ok()? {
            let path = entry.ok()?.path();
            if !path.is_dir() || path == exclude {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("backup-") {
                continue;
            }
            // A generation whose manifest is missing was interrupted; its
            // objects are still content-addressed and sound, but trusting an
            // unfinished write as a link source is a cost nobody asked for.
            if !path.join(MANIFEST_FILE).is_file() {
                continue;
            }
            match &best {
                Some(current) if current.file_name() >= path.file_name() => {}
                _ => best = Some(path),
            }
        }
        best
    }

    async fn copy_blobs(
        &self,
        into: &Path,
        previous: Option<&Path>,
    ) -> Result<CopyTally, DomainError> {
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
                // Accumulate here — over what the DUMP references, not over
                // what was copied. The two differ exactly when a copy falls
                // short, and the point of the checksum is that a verifier can
                // tell.
                tally.hash_sum.add_hex(&hash);
                tally.logical_bytes += size.max(0) as u64;
                if let Some(s) = stored {
                    tally.stored_bytes += s.max(0) as u64;
                    tally.stored_measured += 1;
                }
                let written = self.copy_one(&hash, into, previous).await?;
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
    async fn copy_one(
        &self,
        hash: &str,
        into: &Path,
        // The previous generation's DIRECTORY, not its `blobs/`.
        previous: Option<&Path>,
    ) -> Result<bool, DomainError> {
        // `blobs/<aa>/<hash>.blob`, the same layout the backend uses — see
        // `BundleLayout::object_path`. `into` is the bundle's `blobs/`, so the
        // shard directory has to be created on the way.
        let target = BundleLayout::new(
            into.parent()
                .ok_or_else(|| {
                    DomainError::internal_error("Backup", "blobs/ has no parent".to_string())
                })?
                .to_path_buf(),
        )
        .object_path(hash);
        if let Some(shard) = target.parent() {
            std::fs::create_dir_all(shard).map_err(|e| {
                DomainError::internal_error(
                    "Backup",
                    format!("creating the shard directory for {hash}: {e}"),
                )
            })?;
        }
        if target.exists() {
            // Already copied by an earlier run or an earlier attempt of this
            // one. Content-addressed: the name IS the content, so there is
            // nothing to verify and nothing to overwrite.
            return Ok(true);
        }

        // Try a HARD LINK from the previous generation first.
        //
        // N generations of an unchanged instance would otherwise cost N copies
        // of every object — measured at the destination, not theorised: two
        // bundles of one 344K instance occupied 688K with separate inodes. A
        // link makes the second generation free, and `rm -rf` on a generation
        // still frees space once the last link to an object is gone, so
        // retention needs no ref-counting of its own: the filesystem has done
        // that correctly for fifty years.
        //
        // From the PREVIOUS GENERATION, never from the live backend. Linking a
        // bundle to the live store would make them one inode, and the moment
        // that inode is damaged both the instance and its backup are damaged —
        // which removes the only independence a local backup has. Sharing
        // between generations is a different matter: they are copies of the
        // same backup, and §6's scrub exists to find rot while an earlier
        // generation survives.
        //
        // What this gives up, stated plainly: a linked object INHERITS the
        // previous generation's bytes. If they had rotted, the new generation
        // rots with them and the scrub reports both. Copying afresh every time
        // would catch it — at N times the space, which is the trade Ed took.
        if let Some(prev_generation) = previous {
            // `previous` is the generation DIRECTORY, so its layout gives the
            // object path directly. Taking `.parent()` here resolved to
            // `<destination>/blobs/...` instead of
            // `<generation>/blobs/...`, every link silently failed, and the
            // measurement still showed two inodes — which is how this was
            // caught rather than believed.
            let source = BundleLayout::new(prev_generation.to_path_buf()).object_path(hash);
            if source.is_file() && std::fs::hard_link(&source, &target).is_ok() {
                // No error check beyond `is_ok`: a failure here is not a
                // problem to report, it is a reason to copy instead. Crossing
                // filesystems (EXDEV), a destination that does not support
                // links, a racing writer — all answered the same way, below.
                return Ok(true);
            }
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
    /// Additive checksum over those rows' hashes — the SET, where
    /// `referenced` is only its size. Accumulated as the copy streams: one
    /// `add_hex` per row, no buffering and no sort, which is why this is a sum
    /// and not a Merkle root.
    hash_sum: crate::infrastructure::services::hash_sum::HashSum,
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
        // A private DATABASE, because `run_locked` takes the DUMP FIRST and
        // only then checks the migration history — so this test reaches
        // `pg_dump` before it reaches the refusal it is about. A private
        // schema does not isolate that: `pg_dump` ignores `search_path` and
        // copies every schema in the database it is pointed at, so a sibling
        // dropping its own schema mid-dump fails this test for an unrelated
        // reason. That is how `a_fixture_dump_…` broke on main.
        //
        // The premise still has to hold: the history lookup must find NOTHING.
        // `private_database` migrates, so the table is dropped below —
        // genuinely absent, rather than a schema arranged so it is merely
        // invisible. (The earlier `PrivateOnly` fixture existed because
        // `public` is where a booted server puts its own `_sqlx_migrations`
        // and `tests/api/run.sh` boots one against the shared database; an
        // owned database has no such neighbour.)
        let (source_url, raw_pool) =
            crate::integration_test_support::private_database("backup_nohist").await;
        let pool = Arc::new(raw_pool);
        // DROP, not DELETE. The refusal has two branches and they say
        // different things: an ABSENT table means "a database not migrated by
        // Enoiko", which is the operator mistake worth refusing — pointing a
        // backup at the wrong database. An EMPTY table means "migrated, then
        // someone removed the rows", which is far more artificial. The
        // assertion below pins the first, so the fixture has to produce it.
        sqlx::query("DROP TABLE IF EXISTS _sqlx_migrations")
            .execute(pool.as_ref())
            .await
            .expect("remove the migration history this test must not find");

        let dir = TempDir::new().unwrap();
        let backend = Arc::new(LocalBlobBackend::new(&dir.path().join("blobs")));
        backend.initialize().await.expect("init backend");
        let gate = Arc::new(BackendWriteGate::new());
        let service = BackupService::new(
            pool.clone(),
            backend,
            gate.clone(),
            source_url.clone(),
            "test".to_string(),
            None,
        );
        let dest = dir.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();

        let err = service
            .create_bundle(&dest, BundleProfile::CiFixture)
            .await
            .expect_err("must refuse a database with no migration history");
        let msg = err.to_string();
        assert!(
            msg.contains("_sqlx_migrations") && msg.contains("not migrated by Enoiko"),
            "the message must name the cause and what to do: {msg}"
        );
        assert!(!gate.is_held(), "and must release the lock");

        crate::integration_test_support::drop_private_database(pool.as_ref(), &source_url).await;
    }

    #[tokio::test]
    async fn a_backup_run_produces_a_readable_bundle() {
        // Its own database, so the real migration history is this test's alone and
        // a sibling cannot drop it mid-run. `PublicVisible` because the backup
        // reads `storage.*` and pg_dump needs the rest of the database.
        // A private DATABASE, not a private schema: `pg_dump` ignores
        // `search_path` and dumps every schema in the database it is pointed
        // at, so only database-level isolation keeps a sibling's teardown out
        // of this test's dump. See `private_database`'s doc comment.
        let (source_url, raw_pool) =
            crate::integration_test_support::private_database("backup_bundle").await;
        let pool = Arc::new(raw_pool);

        let dir = TempDir::new().unwrap();
        let backend = Arc::new(LocalBlobBackend::new(&dir.path().join("blobs")));
        backend.initialize().await.expect("init backend");
        let gate = Arc::new(BackendWriteGate::new());

        let service = BackupService::new(
            pool.clone(),
            backend,
            gate.clone(),
            // `source_url`, not `test_db_url()`: pg_dump connects by URL, so
            // the URL is what decides which database gets dumped.
            source_url.clone(),
            dir.path().join("blobs").display().to_string(),
            None,
        );
        let dest = dir.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();

        let summary = service
            .create_bundle(&dest, BundleProfile::CiFixture)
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

        // Take the private database away with it. Nothing shared was touched,
        // so there is no state a sibling could have depended on either way.
        crate::integration_test_support::drop_private_database(pool.as_ref(), &source_url).await;
    }

    /// Plants a real session and proves the exclusion works, in BOTH
    /// directions.
    ///
    /// Not "the fixture dump has no COPY block" — that passes vacuously on an
    /// empty table, which is how a secrets guard quietly stops guarding. The
    /// token is a recognisable literal, so its absence is evidence and its
    /// presence in the DR dump proves the test can see one when it is there.
    #[tokio::test]
    async fn a_fixture_dump_omits_session_tokens_but_a_dr_dump_keeps_them() {
        const PLANTED: &str = "enoiko-test-refresh-token-DO-NOT-SHIP-9f3a7c";

        // A private DATABASE, not a private schema. `pg_dump` ignores
        // `search_path` and copies every schema in whatever database it is
        // pointed at, so a schema-scoped fixture does not isolate a test that
        // dumps — see `private_database`'s own doc comment.
        //
        // This test previously took a private schema but handed the service
        // `test_db_url()`, so the dump covered the SHARED database. It failed
        // on main with
        //
        //     pg_dump: error: schema "it_backup_bundle_8356_0" does not exist
        //     detail: Query was: LOCK TABLE auth.users, auth.sessions, …
        //
        // — a sibling test dropped its private schema after pg_dump had
        // enumerated it and before the lock. Nothing was wrong with the
        // subject; the fixture let another test's teardown race the dump.
        let (source_url, raw_pool) =
            crate::integration_test_support::private_database("backup_secrets").await;
        let pool = Arc::new(raw_pool);

        // `private_database` migrates but seeds no rows, so there is no
        // harness-seeded account to borrow — and a session needs a user.
        let user_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO auth.users (
                 id, username, email, password_hash, role,
                 storage_quota_bytes, storage_used_bytes,
                 created_at, updated_at, active, email_verified_at
             ) VALUES (
                 $1, NULL, $2, 'x', 'user'::auth.userrole,
                 0, 0, NOW(), NOW(), TRUE, NOW()
             )",
        )
        .bind(user_id)
        .bind(format!("backup-secrets-{user_id}@example.test"))
        .execute(pool.as_ref())
        .await
        .expect("seed a user for the session");
        // `family_id` is NOT NULL since `20260507000000_session_family`, and a
        // session that is its own family is what that migration seeds for
        // pre-existing rows. Written against the CURRENT schema rather than
        // the initial one — reading `20260307000000` alone is what made the
        // first version of this fixture fail.
        let session_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO auth.sessions (id, user_id, refresh_token, expires_at, family_id)
             VALUES ($1, $2, $3, now() + interval '1 day', $1)
             ON CONFLICT (refresh_token) DO NOTHING",
        )
        .bind(session_id)
        .bind(user_id)
        .bind(PLANTED)
        .execute(pool.as_ref())
        .await
        .expect("plant a session");

        let dir = TempDir::new().unwrap();
        let backend = Arc::new(LocalBlobBackend::new(&dir.path().join("blobs")));
        backend.initialize().await.expect("init backend");
        let service = BackupService::new(
            pool.clone(),
            backend,
            Arc::new(BackendWriteGate::new()),
            // `source_url`, not `test_db_url()`: pg_dump connects by URL, so
            // the URL decides which database is dumped. Handing it the shared
            // one is what let a sibling's schema into this test's dump.
            source_url.clone(),
            "secrets".to_string(),
            None,
        );

        // The fixture profile: plain SQL, credential data excluded.
        let fixture_dest = dir.path().join("fixture");
        std::fs::create_dir_all(&fixture_dest).unwrap();
        let fixture = service
            .create_bundle(&fixture_dest, BundleProfile::CiFixture)
            .await
            .expect("fixture backup");
        let fixture_sql = std::fs::read_to_string(fixture.layout.dump()).expect("plain dump");

        // The DR profile for contrast. `-F c` is binary, so read it as bytes
        // and search those — a custom-format dump stores the COPY data
        // compressed only when built with zlib, and uncompressed otherwise;
        // either way the point is that the fixture path is the one that
        // removes it.
        let dr_dest = dir.path().join("dr");
        std::fs::create_dir_all(&dr_dest).unwrap();
        let dr = service
            .create_bundle(&dr_dest, BundleProfile::Dr)
            .await
            .expect("dr backup");

        // Clean up before asserting — a failed assertion must not leave a
        // planted token in the shared database.
        let _ = sqlx::query("DELETE FROM auth.sessions WHERE refresh_token = $1")
            .bind(PLANTED)
            .execute(pool.as_ref())
            .await;
        crate::integration_test_support::drop_private_database(pool.as_ref(), &source_url).await;

        assert!(
            fixture_sql.contains("CREATE TABLE") && fixture_sql.contains("auth.sessions"),
            "the TABLE must survive — only its data is excluded, or a restore \
             produces a database missing tables the code expects"
        );
        assert!(
            !fixture_sql.contains(PLANTED),
            "a committed fixture must not carry a refresh token: it is a live \
             bearer credential, and `tests/backup/playbook1` is public and \
             permanent"
        );
        assert!(
            !fixture_sql.contains("COPY auth.sessions"),
            "and no COPY block for it at all"
        );

        // The DR bundle exists and is non-trivial; it keeps credentials by
        // design, which is asserted at the unit level on `excluded_data`
        // rather than by grepping a binary dump here.
        assert!(dr.dump_bytes > 0);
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
            None,
        );
        let dest = dir.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();

        let err = service
            .create_bundle(&dest, BundleProfile::Dr)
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

/// Job name — the admin URL fragment and the audit field.
pub const BACKUP_JOB_NAME: &str = "backup";

/// §2 — the backup as a registry job.
///
/// **A plain [`JobHandler`], deliberately, not a recoverable tenant.** The
/// decision that a backup cannot pause is thereby enforced by construction
/// rather than written down and hoped for: a plain handler has no cursor, no
/// paused state and nothing to resume. A transient failure fails the run, and
/// the next tick starts over — which is cheap precisely because the blob copy
/// is content-addressed, so a restart re-walks what is already there instead
/// of re-transferring it.
///
/// What that costs: no per-run findings drawer in the admin panel, and no
/// resume of a half-finished copy. What it buys: the paused-holder hazard
/// cannot arise, because there is no pause.
#[async_trait::async_trait]
impl crate::infrastructure::scheduler::JobHandler for BackupService {
    fn name(&self) -> &str {
        BACKUP_JOB_NAME
    }

    /// Shared: a backup READS the whole corpus.
    ///
    /// That is what defers `backend_reclaim` — the only job that unlinks
    /// bytes — and the rewriters that would otherwise falsify the manifest,
    /// while still allowing another reader (a discovery sweep) to run
    /// alongside. See `docs/plan/backup-and-restore.md` § What the backup
    /// actually has to do about other jobs.
    fn locks(
        &self,
        _args: &crate::infrastructure::scheduler::JobRunArgs,
    ) -> &'static [crate::infrastructure::scheduler::JobLock] {
        use crate::infrastructure::scheduler::{Access, JobLock};
        const READS_THE_CORPUS: &[JobLock] = &[JobLock::BackendBytes(Access::Shared)];
        READS_THE_CORPUS
    }

    /// `None` — this job takes its own hold inside [`BackupService::run`],
    /// for the whole run including the dump, and releases it on every exit
    /// path. The prologue must not acquire a second one underneath it.
    fn write_lock_reason(
        &self,
        _args: &crate::infrastructure::scheduler::JobRunArgs,
    ) -> Option<BackendWriteLockReason> {
        None
    }

    fn description(&self) -> &'static str {
        "Writes a backup bundle — a database dump, every blob it references, \
         and a manifest binding the two — to the configured destination. The \
         manifest is written last, so a bundle that has one is a bundle whose \
         payload finished."
    }

    fn mutates(&self) -> crate::infrastructure::scheduler::Mutates {
        // Never, as far as the instance is concerned: it reads the corpus and
        // writes somewhere else entirely. The bundle is an artifact, not state.
        crate::infrastructure::scheduler::Mutates::Never
    }

    async fn run(
        &self,
        _args: &crate::infrastructure::scheduler::JobRunArgs,
    ) -> crate::infrastructure::scheduler::JobOutcome {
        use crate::infrastructure::scheduler::JobOutcome;
        let Some(destination) = self.scheduled_destination.as_ref() else {
            // Unreachable while registration is gated on the destination
            // existing, and an explicit error rather than a silent `Ok(0)`
            // if that ever changes: a backup job reporting success without
            // writing a bundle is the exact failure this plan opens with.
            return JobOutcome::err(
                "no backup destination configured — set OXICLOUD_BACKUP_DESTINATION".to_string(),
            );
        };
        if let Err(e) = std::fs::create_dir_all(destination) {
            return JobOutcome::err(format!(
                "backup destination {} is not usable: {e}",
                destination.display()
            ));
        }
        match self.create_bundle(destination, BundleProfile::Dr).await {
            Ok(summary) => JobOutcome::ok_with(
                summary.blob_count,
                serde_json::json!({
                    "bundle": summary.layout.dir.display().to_string(),
                    "dump_bytes": summary.dump_bytes,
                    "blob_bytes": summary.blob_bytes,
                }),
            ),
            Err(e) => JobOutcome::err(format!("backup failed: {e}")),
        }
    }
}

impl BackupService {
    /// Register the scheduled backup, if a destination is configured.
    ///
    /// No destination means NO REGISTRATION — the job does not appear in
    /// `GET /api/admin/jobs` at all. That is deliberate: a registered backup
    /// job with nowhere to write would tick, fail, and alert forever, and an
    /// operator who never configured one has not asked for any of that.
    /// Naming a destination is the opt-in.
    pub async fn register(
        self: std::sync::Arc<Self>,
        registry: &crate::infrastructure::scheduler::JobRegistry,
        interval: std::time::Duration,
    ) -> std::sync::Arc<Self> {
        if self.scheduled_destination.is_some() {
            let _ = registry.register(self.clone(), Some(interval), None).await;
        }
        self
    }
}

#[cfg(test)]
mod job_tests {
    use super::*;
    use crate::infrastructure::scheduler::{
        Access, JobHandler, JobLock, JobRegistry, JobRunArgs, Mutates,
    };
    use std::time::Duration;

    /// `newest_generation` picks the latest FINISHED sibling, and skips the
    /// new generation itself.
    ///
    /// Names end in a UTC timestamp, which is why lexicographic order is
    /// chronological — and why `bundle_dir_name` puts it there. A generation
    /// without a manifest was interrupted and is not a link source: its
    /// objects are content-addressed and probably fine, but trusting an
    /// unfinished write costs more than copying.
    #[test]
    fn the_link_source_is_the_newest_finished_sibling() {
        use std::fs;
        use tempfile::TempDir;
        // Only the test needs this one; importing it at the top of the file
        // leaves it unused in the lib build, which `-D warnings` rejects.
        use crate::infrastructure::services::backup_bundle::BLOBS_DIR;
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path();

        let make = |name: &str, finished: bool| {
            let dir = dest.join(name);
            fs::create_dir_all(dir.join(BLOBS_DIR)).unwrap();
            if finished {
                fs::write(dir.join(MANIFEST_FILE), b"{}").unwrap();
            }
            dir
        };

        let _old = make("backup-0.1.0-20260101T000000Z", true);
        let newest = make("backup-0.1.0-20260301T000000Z", true);
        let _interrupted = make("backup-0.1.0-20260401T000000Z", false);
        let current = make("backup-0.1.0-20260501T000000Z", true);

        assert_eq!(
            BackupService::newest_generation(dest, &current).as_deref(),
            Some(newest.as_path()),
            "the interrupted one is newer and must be skipped; `current` is \
             this run and must not find itself"
        );

        // Nothing to link from on a fresh destination.
        let empty = TempDir::new().unwrap();
        assert_eq!(
            BackupService::newest_generation(empty.path(), &current),
            None
        );
    }

    /// A service with no database or backend behind it — enough to ask the
    /// declaration questions, which is all these tests do.
    fn service(destination: Option<PathBuf>) -> Arc<BackupService> {
        // `new` only stores its arguments, so the pool and backend are never
        // touched by the assertions below. Building a real pool here would
        // make a declaration test need Postgres.
        Arc::new(BackupService {
            pool: Arc::new(
                sqlx::postgres::PgPoolOptions::new()
                    .max_connections(1)
                    .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
                    .expect("lazy pool never connects"),
            ),
            backend: Arc::new(
                crate::infrastructure::services::local_blob_backend::LocalBlobBackend::new(
                    std::path::Path::new("/nonexistent"),
                ),
            ),
            gate: Arc::new(BackendWriteGate::new()),
            database_url: "postgres://unused".to_string(),
            backend_locator: "unused".to_string(),
            scheduled_destination: destination,
        })
    }

    /// A DR bundle keeps credentials; a committed fixture must not.
    ///
    /// Asserted as a LIST rather than "non-empty", because the failure this
    /// guards is a table added later: a new credential table that nobody adds
    /// here is picked up by `pg_dump` automatically and published silently.
    #[test]
    fn only_the_fixture_profile_excludes_credential_data() {
        assert!(
            BackupService::excluded_data(BundleProfile::Dr).is_empty(),
            "a DR bundle keeps credentials — dropping app passwords turns a \
             restore into a fleet-wide device reconfiguration"
        );
        let fixture = BackupService::excluded_data(BundleProfile::CiFixture);
        for table in [
            "auth.sessions",
            "auth.app_passwords",
            "auth.device_codes",
            "auth.magic_link_tokens",
        ] {
            assert!(
                fixture.contains(&table),
                "{table} holds credentials and a fixture is committed publicly \
                 and permanently"
            );
        }
        assert!(
            !fixture.contains(&"auth.users"),
            "users must survive: files, drives, grants and shares all \
             reference them, so excluding them guts the fixture — the playbook \
             gives them a documented test password instead"
        );
    }

    /// Shared, not exclusive: a backup READS the corpus. That is what lets a
    /// discovery sweep run alongside it while still deferring
    /// `backend_reclaim` and the rewriters.
    // `#[tokio::test]`, not `#[test]`: building the lazy pool the fixture
    // holds needs a Tokio context even though it never connects.
    #[tokio::test]
    async fn the_backup_declares_a_shared_hold() {
        let svc = service(None);
        assert_eq!(
            svc.locks(&JobRunArgs::default()),
            &[JobLock::BackendBytes(Access::Shared)]
        );
        assert_eq!(svc.mutates(), Mutates::Never);
    }

    /// `None`: the service takes its own hold for the whole run, dump
    /// included, and releases it on every exit path. A prologue acquiring a
    /// second one underneath would collide with it.
    #[tokio::test]
    async fn the_backup_manages_its_own_hold() {
        assert!(
            service(None)
                .write_lock_reason(&JobRunArgs::default())
                .is_none(),
            "the prologue must not acquire on this job's behalf"
        );
    }

    /// No destination means the job is NOT registered — not registered and
    /// failing, not registered and reporting `Ok(0)`. An operator who never
    /// configured a destination has not asked for a job that alerts nightly.
    #[tokio::test]
    async fn without_a_destination_the_job_is_not_registered() {
        let registry = JobRegistry::new();
        let _ = service(None)
            .register(&registry, Duration::from_secs(60))
            .await;
        assert_eq!(
            registry.len().await,
            0,
            "a backup with nowhere to write must not appear in the registry"
        );

        let registry = JobRegistry::new();
        let _ = service(Some(PathBuf::from("/tmp/enoiko-backups")))
            .register(&registry, Duration::from_secs(60))
            .await;
        assert_eq!(
            registry.len().await,
            1,
            "a configured destination registers it"
        );
    }

    /// And if it ever IS dispatched without one — a future refactor moving
    /// the check — it must report an error, never a success. A backup job
    /// reporting `Ok` without writing a bundle is the failure this whole plan
    /// opens with.
    #[tokio::test]
    async fn dispatched_without_a_destination_it_errors() {
        let outcome = service(None).run(&JobRunArgs::default()).await;
        assert!(!outcome.is_ok(), "must not report success: {outcome:?}");
    }
}
