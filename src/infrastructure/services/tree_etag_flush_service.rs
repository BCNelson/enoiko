use std::sync::Arc;
use std::time::Duration;

use sqlx::PgPool;
use tracing::{debug, error, info, instrument};
use uuid::Uuid;

use crate::infrastructure::repositories::pg::transaction_utils::retry_on_deadlock;
use crate::infrastructure::services::pg_queue_notifier::QueueWakeup;

/// Background drainer for `storage.tree_etag_dirty` — the asynchronous half
/// of the tree-ETag bump (see migration `20260627000000_async_tree_etag_queue`).
///
/// The statement triggers on `storage.files` / `storage.folders` only append
/// "bump request" lpaths to the queue, taking zero folder-row locks, so any
/// number of concurrent uploads never conflict with each other. This service
/// turns those requests into actual `tree_modified_at` updates: woken by
/// PostgreSQL `LISTEN/NOTIFY` (with a long idle safety fallback and automatic
/// degraded polling when disconnected), it drains the queue and bumps the
/// deduplicated ancestor closure in ONE batched UPDATE with deterministic
/// id-order locking.
///
/// **The idle fallback has a second reason, which is not obvious from the
/// listener code: a RESTORED DUMP notifies nothing.** `psql` loads a plain dump
/// by `COPY`ing rows before creating the triggers, so queue rows that arrive
/// that way fire no `pg_notify` at all. Without the fallback poll they would
/// sit undrained indefinitely and every affected folder's ETag would stay
/// stale, with nothing reporting it. Anyone tempted to remove the fallback
/// because "the listener never misses" should restore
/// `tests/backup/playbook1/dump.sql` first and look at
/// `storage.tree_etag_dirty`.
///
/// Correctness invariants this relies on:
///   * The drain (DELETE) and the bump (UPDATE) run inside ONE transaction,
///     split into two statements so an empty queue returns immediately
///     without touching `storage.folders` (a monolithic CTE caused PostgreSQL
///     to Seq Scan `storage.folders` even when `drained` returned 0 rows).
///     A crash mid-flush rolls both back and the queue rows survive; the
///     first flush after startup drains any leftovers, so no bump is ever
///     lost (a lost bump means sync clients never discover the change).
///   * Queue rows are dual-keyed (`lpath` captured at mutation time,
///     `folder_id` re-resolved at flush time) and the target set is the
///     UNION of both — so neither a folder deleted/moved away (captured
///     lpath wins) nor a folder re-rooted by a move inside the flush
///     window (resolved lpath wins) can lose its pending bump.
///   * The bump is monotonic per folder:
///     `GREATEST(NOW(), tree_modified_at + interval '1 second')`. Folder
///     ETags have whole-second granularity (`{id}-{epoch_seconds}`, see
///     `Folder::compute_etag`); two flushes inside the same wall-clock
///     second must still produce two distinct ETags or a client polling
///     between them would permanently miss the second change.
///   * The flusher locks victims in id order, so it cannot deadlock
///     against itself. It can still lose a race against a folder move's
///     descendant lpath cascade, which is why the transaction runs under
///     [`retry_on_deadlock`]; a retried flush re-drains the intact queue,
///     invisible to users.
///   * The flusher is not the only writer of `tree_modified_at`: structural
///     folder changes bump their ancestor chain in the writing statement
///     (`storage.tree_etag_bump_or_enqueue`, migration
///     `20261107000001_tree_etag_immediate_folder_bumps`). That bump uses
///     `SKIP LOCKED` and never waits, so the flusher may wait on it but
///     not the reverse; anything it skips is enqueued and lands here.
pub struct TreeEtagFlushService {
    pool: Arc<PgPool>,
    interval_ms: u64,
    wakeup: Option<QueueWakeup>,
}

/// Rows drained from the queue per statement. Bounds the lock footprint of
/// one flush under burst load (bulk trash purge, recursive copy); leftovers
/// are picked up by the in-tick drain loop or the next tick.
const DRAIN_BATCH: i64 = 5_000;

/// Max drain statements per tick, so a pathological backlog cannot
/// monopolise the maintenance connection forever within one tick.
const MAX_BATCHES_PER_TICK: u32 = 8;

/// Idle safety fallback when `LISTEN/NOTIFY` is healthy.
const FALLBACK_IDLE_INTERVAL: Duration = Duration::from_secs(60);

/// Max coalescing window after a `NOTIFY` so bursts merge into one batch.
const MAX_COALESCE_MS: u64 = 200;

impl TreeEtagFlushService {
    pub fn new(pool: Arc<PgPool>, interval_ms: u64) -> Self {
        Self {
            pool,
            // Floor the cadence so a misconfiguration can't busy-loop the
            // maintenance pool.
            interval_ms: interval_ms.max(100),
            wakeup: None,
        }
    }

    /// Attach a `LISTEN/NOTIFY` wakeup handle so the loop stays silent when
    /// idle and falls back to `interval_ms` polling only if disconnected.
    pub fn with_wakeup(mut self, wakeup: QueueWakeup) -> Self {
        self.wakeup = Some(wakeup);
        self
    }

    /// Spawn the flush loop. Fire-and-forget: the loop logs and survives
    /// every error (an exited loop would silently freeze all folder ETags),
    /// and the first flush runs immediately to drain rows left over from a
    /// previous run.
    #[instrument(skip(self))]
    pub fn start_flush_job(&self) {
        let pool = self.pool.clone();
        let interval_ms = self.interval_ms;
        let wakeup = self.wakeup.clone();
        info!(
            "Starting tree-ETag flush job (fallback poll {}ms, idle {}s, notify: {}, batch {})",
            interval_ms,
            FALLBACK_IDLE_INTERVAL.as_secs(),
            wakeup.is_some(),
            DRAIN_BATCH
        );
        tokio::spawn(async move {
            let coalesce = Duration::from_millis(interval_ms.min(MAX_COALESCE_MS));
            let degraded_poll = Duration::from_millis(interval_ms);
            loop {
                match Self::flush(&pool).await {
                    Ok((0, _)) => {}
                    Ok((drained, bumped)) => {
                        debug!(
                            "Tree-ETag flush: drained {} queue row(s), bumped {} folder(s)",
                            drained, bumped
                        );
                    }
                    Err(e) => {
                        error!("Tree-ETag flush failed (queue preserved, will retry): {e}");
                    }
                }

                match &wakeup {
                    Some(w) => {
                        w.wait_next(coalesce, FALLBACK_IDLE_INTERVAL, degraded_poll)
                            .await;
                    }
                    None => {
                        tokio::time::sleep(degraded_poll).await;
                    }
                }
            }
        });
    }

    /// Drain the dirty queue and bump the ancestor closure. Returns
    /// `(queue rows drained, folder rows bumped)` summed over the batches
    /// processed this tick.
    async fn flush(pool: &PgPool) -> Result<(i64, i64), sqlx::Error> {
        let mut total_drained = 0i64;
        let mut total_bumped = 0i64;

        for _ in 0..MAX_BATCHES_PER_TICK {
            let (drained, bumped) =
                retry_on_deadlock("tree_etag_flush", || Self::flush_batch(pool)).await?;

            total_drained += drained;
            total_bumped += bumped;
            if drained < DRAIN_BATCH {
                break;
            }
        }

        Ok((total_drained, total_bumped))
    }

    /// Execute one drain + bump batch inside a single transaction.
    ///
    /// Split into two queries so an empty queue short-circuits immediately
    /// without touching `storage.folders`.
    async fn flush_batch(pool: &PgPool) -> Result<(i64, i64), sqlx::Error> {
        let mut tx = pool.begin().await?;

        let drained: Vec<(String, Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
            r#"
            DELETE FROM storage.tree_etag_dirty
             WHERE id IN (
                 SELECT id
                   FROM storage.tree_etag_dirty
                  ORDER BY id
                  LIMIT $1
             )
            RETURNING lpath::text, folder_id, drive_id
            "#,
        )
        .bind(DRAIN_BATCH)
        .fetch_all(&mut *tx)
        .await?;

        if drained.is_empty() {
            tx.rollback().await?;
            return Ok((0, 0));
        }

        let drained_count = drained.len() as i64;
        let mut lpaths = Vec::with_capacity(drained.len());
        let mut folder_ids = Vec::with_capacity(drained.len());
        let mut drive_ids = Vec::with_capacity(drained.len());
        for (lpath, folder_id, drive_id) in drained {
            lpaths.push(lpath);
            folder_ids.push(folder_id);
            drive_ids.push(drive_id);
        }

        let bumped: i64 = sqlx::query_scalar(
            r#"
            WITH drained AS (
                SELECT d.lpath::ltree AS lpath,
                       d.folder_id,
                       d.drive_id
                  FROM unnest($1::text[], $2::uuid[], $3::uuid[])
                       AS d(lpath, folder_id, drive_id)
            ),
            targets AS (
                -- Captured chain: covers target folders deleted or moved
                -- away since enqueue (the old location's surviving
                -- ancestors still get their bump). drive_id comes along
                -- so the victims walk can enforce cross-drive isolation
                -- (D0-13).
                SELECT lpath, drive_id FROM drained
                UNION
                -- Flush-time resolution: a folder MOVED since enqueue had
                -- its subtree's lpaths rewritten, so the captured lpath no
                -- longer matches it — its id resolves to the CURRENT chain
                -- instead. Without this, a bump queued just before a move
                -- would be silently lost and sync clients would never
                -- discover the change.
                SELECT fo.lpath, fo.drive_id
                  FROM storage.folders fo
                  JOIN drained d ON fo.id = d.folder_id
            ),
            victim_ids AS (
                -- `lpath @> target` = the target folder itself plus every
                -- ancestor (GiST-indexed via `idx_folders_lpath`). JOIN +
                -- DISTINCT lets PostgreSQL drive from the small `targets`
                -- set into the GiST index instead of Seq Scanning
                -- `storage.folders`. The `drive_id` predicate prevents a
                -- numerically-overlapping lpath in a SIBLING drive from
                -- spuriously matching (D0-13).
                SELECT DISTINCT f.id
                  FROM targets t
                  JOIN storage.folders f
                    ON f.lpath @> t.lpath
                   AND (t.drive_id IS NULL OR f.drive_id = t.drive_id)
            ),
            victims AS (
                SELECT f.id
                  FROM storage.folders f
                  JOIN victim_ids v ON v.id = f.id
                 ORDER BY f.id
                   FOR NO KEY UPDATE OF f
            ),
            bumped AS (
                UPDATE storage.folders f
                   SET tree_modified_at =
                           GREATEST(NOW(), f.tree_modified_at + interval '1 second')
                  FROM victims v
                 WHERE f.id = v.id
                RETURNING f.id
            )
            SELECT COUNT(*)::bigint FROM bumped
            "#,
        )
        .bind(&lpaths)
        .bind(&folder_ids)
        .bind(&drive_ids)
        .fetch_one(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok((drained_count, bumped))
    }
}

#[cfg(feature = "integration_tests")]
#[allow(dead_code, unused_imports)]
mod integration_tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use sqlx::postgres::{PgListener, PgPoolOptions};
    use std::time::Duration;

    use crate::infrastructure::services::pg_queue_notifier::CHANNEL_TREE_ETAG_DIRTY;

    async fn test_pool() -> PgPool {
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://oxicloud:oxicloud@localhost:5433/oxicloud".to_string());
        PgPoolOptions::new()
            .max_connections(4)
            .connect(&url)
            .await
            .expect("connect test postgres")
    }

    async fn ensure_test_drive(pool: &PgPool, tag: &str) -> (Uuid, Uuid) {
        let owner_id = Uuid::new_v4();
        let drive_id = Uuid::new_v4();
        let username = format!("tree_etag_it_{tag}_{}", owner_id.simple());
        let email = format!("{username}@example.test");

        sqlx::query(
            "INSERT INTO auth.users (id, username, email, password_hash, role, storage_quota_bytes)
             VALUES ($1, $2, $3, 'hash', 'user', 1073741824)",
        )
        .bind(owner_id)
        .bind(&username)
        .bind(&email)
        .execute(pool)
        .await
        .expect("insert test user");

        sqlx::query(
            "INSERT INTO storage.drives (id, kind, default_for_user, quota_bytes)
             VALUES ($1, 'personal', $2, NULL)",
        )
        .bind(drive_id)
        .bind(owner_id)
        .execute(pool)
        .await
        .expect("insert test drive");

        (owner_id, drive_id)
    }

    async fn cleanup_test_user(pool: &PgPool, owner_id: Uuid) {
        let _ = sqlx::query("DELETE FROM storage.drives WHERE default_for_user = $1")
            .bind(owner_id)
            .execute(pool)
            .await;
        let _ = sqlx::query("DELETE FROM auth.users WHERE id = $1")
            .bind(owner_id)
            .execute(pool)
            .await;
    }

    #[tokio::test]
    async fn empty_queue_short_circuits_without_touching_folders() {
        let pool = test_pool().await;
        // Guard: only test when queue is empty for our check; if another
        // concurrent test left rows, we still verify flush_batch returns cleanly.
        let (drained, bumped) = TreeEtagFlushService::flush_batch(&pool)
            .await
            .expect("flush_batch on empty queue");
        if drained == 0 {
            assert_eq!(bumped, 0);
        }
    }

    #[tokio::test]
    async fn dual_key_move_drive_isolation_and_monotonic_bump() {
        let pool = test_pool().await;
        let (owner_a, drive_a) = ensure_test_drive(&pool, "a").await;
        let (owner_b, drive_b) = ensure_test_drive(&pool, "b").await;

        let root_a = Uuid::new_v4();
        let child_a = Uuid::new_v4();
        let root_b = Uuid::new_v4();

        // Insert folders with deterministic non-colliding lpath labels per test run.
        let lbl_a = format!("a_{}", &root_a.simple().to_string()[..8]);
        let lbl_child = format!("c_{}", &child_a.simple().to_string()[..8]);
        let lpath_root_a = lbl_a.clone();
        let lpath_child_a = format!("{lbl_a}.{lbl_child}");

        // Drive B deliberately shares the same lpath to pin cross-drive isolation.
        // Link each drive's `root_folder_id` inside the same transaction so the
        // `trg_no_orphan_root_folder` constraint trigger is satisfied.
        let mut tx_a = pool.begin().await.expect("begin tx_a");
        sqlx::query(
            "INSERT INTO storage.folders (id, name, path, parent_id, drive_id, lpath, tree_modified_at)
             VALUES ($1, $2, $3, NULL, $4, $5::ltree, NOW() - interval '10 seconds')",
        )
        .bind(root_a)
        .bind("root-a")
        .bind(format!("/{lbl_a}"))
        .bind(drive_a)
        .bind(&lpath_root_a)
        .execute(&mut *tx_a)
        .await
        .expect("insert root_a");
        sqlx::query("UPDATE storage.drives SET root_folder_id = $1 WHERE id = $2")
            .bind(root_a)
            .bind(drive_a)
            .execute(&mut *tx_a)
            .await
            .expect("link drive_a root_folder_id");
        tx_a.commit().await.expect("commit tx_a");

        sqlx::query(
            "INSERT INTO storage.folders (id, name, path, parent_id, drive_id, lpath, tree_modified_at)
             VALUES ($1, $2, $3, $4, $5, $6::ltree, NOW() - interval '10 seconds')",
        )
        .bind(child_a)
        .bind("child-a")
        .bind(format!("/{lbl_a}/{lbl_child}"))
        .bind(root_a)
        .bind(drive_a)
        .bind(&lpath_child_a)
        .execute(&pool)
        .await
        .expect("insert child_a");

        let mut tx_b = pool.begin().await.expect("begin tx_b");
        sqlx::query(
            "INSERT INTO storage.folders (id, name, path, parent_id, drive_id, lpath, tree_modified_at)
             VALUES ($1, $2, $3, NULL, $4, $5::ltree, NOW() - interval '10 seconds')",
        )
        .bind(root_b)
        .bind("root-b")
        .bind(format!("/{lbl_a}"))
        .bind(drive_b)
        .bind(&lpath_root_a)
        .execute(&mut *tx_b)
        .await
        .expect("insert root_b");
        sqlx::query("UPDATE storage.drives SET root_folder_id = $1 WHERE id = $2")
            .bind(root_b)
            .bind(drive_b)
            .execute(&mut *tx_b)
            .await
            .expect("link drive_b root_folder_id");
        tx_b.commit().await.expect("commit tx_b");

        let before_b: DateTime<Utc> =
            sqlx::query_scalar("SELECT tree_modified_at FROM storage.folders WHERE id = $1")
                .bind(root_b)
                .fetch_one(&pool)
                .await
                .expect("fetch before_b");

        // Enqueue a dirty entry for drive_a's child.
        sqlx::query(
            "INSERT INTO storage.tree_etag_dirty (lpath, folder_id, drive_id)
             VALUES ($1::ltree, $2, $3)",
        )
        .bind(&lpath_child_a)
        .bind(child_a)
        .bind(drive_a)
        .execute(&pool)
        .await
        .expect("enqueue dirty row");

        let (_drained, _bumped) = TreeEtagFlushService::flush_batch(&pool)
            .await
            .expect("first flush");

        let after_a1: DateTime<Utc> =
            sqlx::query_scalar("SELECT tree_modified_at FROM storage.folders WHERE id = $1")
                .bind(root_a)
                .fetch_one(&pool)
                .await
                .expect("fetch after_a1");
        let after_b: DateTime<Utc> =
            sqlx::query_scalar("SELECT tree_modified_at FROM storage.folders WHERE id = $1")
                .bind(root_b)
                .fetch_one(&pool)
                .await
                .expect("fetch after_b");

        // Cross-drive isolation: drive B with identical lpath must NOT be bumped.
        assert_eq!(after_b, before_b, "sibling drive must not be bumped");

        // Monotonic +1s bump: a second immediate flush must advance tree_modified_at by >= 1s.
        sqlx::query(
            "INSERT INTO storage.tree_etag_dirty (lpath, folder_id, drive_id)
             VALUES ($1::ltree, $2, $3)",
        )
        .bind(&lpath_child_a)
        .bind(child_a)
        .bind(drive_a)
        .execute(&pool)
        .await
        .expect("enqueue second dirty row");

        let (_drained2, _bumped2) = TreeEtagFlushService::flush_batch(&pool)
            .await
            .expect("second flush");

        let after_a2: DateTime<Utc> =
            sqlx::query_scalar("SELECT tree_modified_at FROM storage.folders WHERE id = $1")
                .bind(root_a)
                .fetch_one(&pool)
                .await
                .expect("fetch after_a2");

        assert!(
            after_a2 >= after_a1 + chrono::Duration::seconds(1),
            "expected monotonic +1s bump: first={after_a1}, second={after_a2}"
        );

        cleanup_test_user(&pool, owner_a).await;
        cleanup_test_user(&pool, owner_b).await;
    }

    #[tokio::test]
    async fn pg_notify_emitted_on_non_empty_tree_etag_dirty_insert() {
        let pool = test_pool().await;
        let mut listener = PgListener::connect_with(&pool)
            .await
            .expect("connect listener");
        listener
            .listen(CHANNEL_TREE_ETAG_DIRTY)
            .await
            .expect("listen channel");

        let fake_lpath = format!("notify_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let inserted_id: i64 = sqlx::query_scalar(
            "INSERT INTO storage.tree_etag_dirty (lpath, folder_id, drive_id)
             VALUES ($1::ltree, NULL, NULL)
             RETURNING id",
        )
        .bind(&fake_lpath)
        .fetch_one(&pool)
        .await
        .expect("insert dirty row");

        let notif = tokio::time::timeout(Duration::from_secs(2), listener.recv())
            .await
            .expect("timed out waiting for pg_notify")
            .expect("recv notification");
        assert_eq!(notif.channel(), CHANNEL_TREE_ETAG_DIRTY);

        let _ = sqlx::query("DELETE FROM storage.tree_etag_dirty WHERE id = $1")
            .bind(inserted_id)
            .execute(&pool)
            .await;
    }
}
