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

/// Where an unqualified table name may resolve.
///
/// `PrivateOnly` is the stricter one, and the only one a test asserting the
/// ABSENCE of a table may use: with `public` on the path, a `_sqlx_migrations`
/// that a booted server left in `public` — `tests/api/run.sh` boots one against
/// this same database — satisfies the lookup and the refusal never fires.
pub enum SchemaFallback {
    /// `"<private>", public` — extensions and shared objects stay reachable.
    PublicVisible,
    /// `"<private>"` alone. Nothing outside the test's own schema is visible.
    PrivateOnly,
}

/// A pool whose UNQUALIFIED table lookups resolve to a schema of this test's
/// own, created here and dropped by `drop_private_schema`.
///
/// Integration tests in one binary run concurrently against one database, so
/// a test that creates, seeds or drops `_sqlx_migrations` in `public` is
/// mutating every sibling's world. Three of them did, and the symptoms named
/// three different causes: "relation does not exist" (a sibling dropped it),
/// "duplicate key" (a sibling created it first), and — the one that matters —
/// a backup SUCCEEDING in the test that asserts it is refused, because a
/// sibling had seeded history the refusal is defined by its absence.
///
/// A private schema removes the shared object rather than sequencing access to
/// it: `search_path` makes each test's `_sqlx_migrations` a different table,
/// so there is nothing left to race over and no ordering to get right.
pub async fn private_schema_pool(tag: &str, fallback: SchemaFallback) -> (sqlx::PgPool, String) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);

    // Process id and a counter: unique across concurrent test binaries as
    // well as across tests inside one.
    let schema = format!(
        "it_{tag}_{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );

    let bootstrap = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&test_db_url())
        .await
        .expect("connect to test DB — run tests/common/spawn-db.sh first");
    sqlx::query(&format!("CREATE SCHEMA IF NOT EXISTS \"{schema}\""))
        .execute(&bootstrap)
        .await
        .expect("create the test's private schema");
    bootstrap.close().await;

    let path = match fallback {
        SchemaFallback::PublicVisible => format!("\"{schema}\", public"),
        SchemaFallback::PrivateOnly => format!("\"{schema}\""),
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        // Per CONNECTION, not per pool: a pooled connection that reset its
        // session would otherwise go back to the default path mid-test.
        .after_connect(move |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query(&format!("SET search_path TO {path}"))
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&test_db_url())
        .await
        .expect("connect to test DB — run tests/common/spawn-db.sh first");

    (pool, schema)
}

/// A DATABASE of this test's own, migrated by the embedded migrator.
///
/// A private schema is enough when the subject reads its own tables. It is NOT
/// enough for anything that takes a whole-database dump: `pg_dump` ignores
/// `search_path` and copies every schema, so a sibling's rows land in the dump
/// and the bundle's blob count is compared against THEIR references.
/// `copy_one` is right to let such a bundle come out short, and pre-flight is
/// right to refuse it — so a round-trip test cannot assert success while
/// anything else shares the database. Not even an empty one can: the foreign
/// rows are in the dump whether or not this test adds any.
///
/// Migrations run here rather than `seed_migration_history`, which makes the
/// history genuine — real versions, real checksums, applied in order — at the
/// cost of some seconds. Returns the URL to hand a service, plus a pool.
pub async fn private_database(tag: &str) -> (String, sqlx::PgPool) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);

    let name = format!(
        "oxicloud_test_it_{tag}_{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    // Keep the discriminator in the name: `test_db_url`'s guard is what stops
    // these helpers from ever pointing at a real database.
    assert!(name.contains(TEST_DB_DISCRIMINATOR));

    let url = test_db_url();
    let (prefix, _) = url.rsplit_once('/').expect("a database URL has a path");
    let admin_url = format!("{prefix}/postgres");
    let own_url = format!("{prefix}/{name}");

    let admin = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&admin_url)
        .await
        .expect("connect to the maintenance database");
    // CREATE DATABASE cannot run inside a transaction, nor from within the
    // database it targets — hence the separate maintenance connection.
    sqlx::query(&format!("CREATE DATABASE \"{name}\""))
        .execute(&admin)
        .await
        .expect("create the test's private database");
    admin.close().await;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect(&own_url)
        .await
        .expect("connect to the test's private database");
    sqlx::migrate!()
        .run(&pool)
        .await
        .expect("migrate the test's private database");

    (own_url, pool)
}

/// Drop a database `private_database` created.
///
/// The pool must be closed first: Postgres refuses to drop a database that
/// still has a session on it, and a pool holds idle connections open. Takes it
/// by reference — a service under test holds a clone, so the caller cannot
/// hand over the last handle — and `close` only needs `&self`. Closing one
/// handle closes the shared pool, which is exactly what is wanted here.
pub async fn drop_private_database(pool: &sqlx::PgPool, url: &str) {
    pool.close().await;
    let (prefix, name) = url.rsplit_once('/').expect("a database URL has a path");
    let admin = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&format!("{prefix}/postgres"))
        .await
        .expect("connect to the maintenance database");
    let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
        .execute(&admin)
        .await;
    admin.close().await;
}

/// Drop a schema `private_schema_pool` created, with whatever it holds.
pub async fn drop_private_schema(pool: &sqlx::PgPool, schema: &str) {
    let _ = sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(pool)
        .await;
}

/// Seed `_sqlx_migrations` exactly as a booted server would.
///
/// The harness applies migrations with psql, so the table does not exist.
/// Both the versions AND the checksums come from the embedded migrator: a
/// synthetic single row makes sqlx re-run the initial schema against a
/// database that already has it, and a synthetic checksum fails sqlx's
/// validation of applied migrations.
///
/// Call this on a `private_schema_pool`: the CREATE below is unqualified, so
/// it lands in whichever schema leads that pool's `search_path`.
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

// There is deliberately no `clear_migration_history`. It existed, dropping
// `_sqlx_migrations` so that the test asserting its absence would see what it
// expected "whatever another test left behind" — which is a global DROP issued
// to win a race, and it lost both ways: it made the refusal test's premise
// depend on scheduling, and it pulled the table out from under the two tests
// that had just seeded it. `private_schema_pool` makes the table private
// instead, so absence is a property of the test's own schema.
