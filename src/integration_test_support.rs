//! Shared helpers for `#[cfg(feature = "integration_tests")]` test modules.
//!
//! Compiled only when the build is invoked with `--features integration_tests`.
//! The module exists so the OnceCell that guards pre-suite cleanup is
//! singleton across the whole lib test binary — without it, each test
//! file would have its own cell and module-B's first test could nuke
//! module-A's in-flight rows.

use sqlx::PgPool;

/// Substring the DATABASE_URL must contain for integration tests to
/// run. Both the local docker-compose-test database (`oxicloud_test`
/// on port 5433) and the GitHub Actions postgres service (`oxicloud_test`
/// on the default port) use this name — checking the substring is
/// portable across both. Port-based guards would break CI.
pub const TEST_DB_DISCRIMINATOR: &str = "oxicloud_test";

pub const DEFAULT_TEST_DB: &str =
    "postgres://oxicloud_test:oxicloud_test@localhost:5433/oxicloud_test";

/// Resolve the test DB URL, panicking if it doesn't recognisably point
/// at a test database. Without this guard, a `DATABASE_URL` in `.env`
/// (loaded by `set dotenv-load` in the justfile) would leak into the
/// test run and mutate the real dev DB.
pub fn test_db_url() -> String {
    let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| DEFAULT_TEST_DB.to_string());
    assert!(
        url.contains(TEST_DB_DISCRIMINATOR),
        "DATABASE_URL ({url}) does not point to a test database \
         (expected substring '{TEST_DB_DISCRIMINATOR}'). Refusing to \
         run integration tests — they would mutate the real DB. Run \
         via `just test-integration`, or unset DATABASE_URL to use \
         the default test pool at port 5433."
    );
    url
}

/// Once-per-process cleanup of stale test rows from prior runs.
///
/// Naming convention (`rust-test-<slug>-<uuid8>`) keeps this LIKE scan
/// safe — no real group can match. Runs synchronously inside the
/// OnceCell so concurrent test threads block until the first caller
/// finishes; subsequent calls are zero-cost.
///
/// Order matters: `storage.role_grants` rows go first because there's
/// no FK from there to `auth.subject_groups` (the service's `delete`
/// path does this transactionally; here we bypass the service).
static CLEANUP_ONCE: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

pub async fn ensure_clean_test_db(pool: &PgPool) {
    CLEANUP_ONCE
        .get_or_init(|| async {
            let _ = sqlx::query(
                "DELETE FROM storage.role_grants
                  WHERE subject_type = 'group'
                    AND subject_id IN (
                        SELECT id FROM auth.subject_groups WHERE name LIKE 'rust-test-%'
                    )",
            )
            .execute(pool)
            .await;
            let _ = sqlx::query("DELETE FROM auth.subject_groups WHERE name LIKE 'rust-test-%'")
                .execute(pool)
                .await;
        })
        .await;
}

/// Seed `_sqlx_migrations` exactly as a booted server would.
///
/// The harness applies migrations with psql, so the table does not exist.
/// Both the versions AND the checksums come from the embedded migrator: a
/// synthetic single row makes sqlx re-run the initial schema against a
/// database that already has it, and a synthetic checksum fails sqlx's
/// validation of applied migrations.
pub async fn seed_migration_history(pool: &sqlx::PgPool) {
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
    .execute(pool)
    .await
    .expect("create _sqlx_migrations");

    for m in sqlx::migrate!().iter() {
        sqlx::query(
            "INSERT INTO _sqlx_migrations
                 (version, description, success, checksum, execution_time)
             VALUES ($1, $2, true, $3, 0)
             ON CONFLICT (version) DO NOTHING",
        )
        .bind(m.version)
        .bind(m.description.as_ref())
        .bind(m.checksum.as_ref())
        .execute(pool)
        .await
        .expect("record a migration");
    }
}

/// Drop it again — the sibling tests assert its ABSENCE, and they share a
/// database.
pub async fn clear_migration_history(pool: &sqlx::PgPool) {
    let _ = sqlx::query("DROP TABLE IF EXISTS _sqlx_migrations")
        .execute(pool)
        .await;
}
