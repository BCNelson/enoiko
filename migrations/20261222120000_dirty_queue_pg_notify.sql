-- ════════════════════════════════════════════════════════════════════════════
-- LISTEN/NOTIFY wakeups for dirty queues (`tree_etag_dirty`, `search_index_dirty`)
-- ════════════════════════════════════════════════════════════════════════════
-- Both background workers (`TreeEtagFlushService`, `ContentIndexWorker`)
-- previously polled their dirty queues on short fixed timers (500 ms / 1500 ms).
-- On an idle instance that generated continuous Seq Scans — and in the case of
-- `TreeEtagFlushService`, its monolithic CTE forced a full Seq Scan of
-- `storage.folders` even when `storage.tree_etag_dirty` was empty.
--
-- These statement-level AFTER INSERT triggers emit a lightweight `pg_notify`
-- only when a statement actually inserts at least one row into the queue.
-- PostgreSQL delivers the notification only after the writing transaction
-- commits, and deduplicates identical channel+payload notifications within
-- the same transaction.
--
-- Intentionally NO `pg_trigger_depth() > 1` guard: rows are inserted into
-- `storage.tree_etag_dirty` and `storage.search_index_dirty` from triggers on
-- `storage.files` and `storage.folders`, so trigger depth is already >= 1 when
-- these triggers fire.

CREATE OR REPLACE FUNCTION storage.notify_tree_etag_dirty()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM new_rows) THEN
        PERFORM pg_notify('tree_etag_dirty', '');
    END IF;
    RETURN NULL;
END;
$$;

DROP TRIGGER IF EXISTS trg_notify_tree_etag_dirty ON storage.tree_etag_dirty;
CREATE TRIGGER trg_notify_tree_etag_dirty
    AFTER INSERT ON storage.tree_etag_dirty
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION storage.notify_tree_etag_dirty();

CREATE OR REPLACE FUNCTION storage.notify_search_index_dirty()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM new_rows) THEN
        PERFORM pg_notify('search_index_dirty', '');
    END IF;
    RETURN NULL;
END;
$$;

DROP TRIGGER IF EXISTS trg_notify_search_index_dirty ON storage.search_index_dirty;
CREATE TRIGGER trg_notify_search_index_dirty
    AFTER INSERT ON storage.search_index_dirty
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION storage.notify_search_index_dirty();
