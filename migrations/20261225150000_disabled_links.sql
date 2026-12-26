-- =============================================================
-- Reversibly disabled public links
-- =============================================================
-- docs/plan/plugin-actions-and-permissions.md § Step 6 (`links.disable`).
--
-- A link's authority is its token grant in storage.role_grants
-- (subject_type = 'token'). Disabling MOVES those rows here, in one
-- transaction, and stamps the link; enabling moves them back unchanged (same
-- id, role, expiry). The access check is untouched: a disabled link has no
-- grant, so it reads nothing, without a filter on the hottest query in the
-- system. The purge of expired grants never sees these rows, so a link
-- disabled for longer than its grace period still comes back.

ALTER TABLE storage.shares
    ADD COLUMN IF NOT EXISTS disabled_at TIMESTAMPTZ NULL;

CREATE TABLE IF NOT EXISTS storage.disabled_link_grants (
    id              UUID PRIMARY KEY,
    share_id        UUID        NOT NULL REFERENCES storage.shares (id) ON DELETE CASCADE,
    resource_type   TEXT        NOT NULL,
    resource_id     UUID        NOT NULL,
    role            storage.grant_role NOT NULL,
    granted_by      UUID        NOT NULL,
    granted_at      TIMESTAMPTZ NOT NULL,
    expires_at      TIMESTAMPTZ NULL
);

CREATE INDEX IF NOT EXISTS idx_disabled_link_grants_share
    ON storage.disabled_link_grants (share_id);

-- The reverse cascade (migration 20260801000001) deletes a link whose last
-- token grant is deleted, so a revoked link leaves no stranded row. A
-- DISABLED link's grant is moved, not revoked: without this guard, disabling
-- a link would delete it, and the ON DELETE CASCADE above would take the
-- stashed grant with it — the link gone for good. `disable_links_of` stamps
-- `disabled_at` before it moves the grants, in the same transaction, so the
-- guard sees it.
CREATE OR REPLACE FUNCTION storage.cleanup_share_on_last_role_grant_delete()
RETURNS trigger AS $$
BEGIN
    IF OLD.subject_type = 'token' THEN
        DELETE FROM storage.shares s
         WHERE s.id = OLD.subject_id
           AND s.disabled_at IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM storage.role_grants rg
                WHERE rg.subject_type = 'token'
                  AND rg.subject_id   = OLD.subject_id
           );
    END IF;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;
