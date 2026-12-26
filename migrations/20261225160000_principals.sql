-- ════════════════════════════════════════════════════════════════════════════
-- auth.principals — whoever can be recorded as the author of a change
-- ════════════════════════════════════════════════════════════════════════════
-- Design: docs/plan/plugin-actions-and-permissions.md § "The principal".
--
-- The author columns of files and folders referenced auth.users, so a plugin
-- (which is not a user and must never become one) could only be recorded as
-- NULL: its moves and folders showed no author at all. They now reference
-- this table, which holds one row per user and one per plugin.
--
-- Why a table of its own, and not a plugin row in auth.users: a plugin there
-- would be a user to every query that lists, counts, searches or
-- authenticates users, unless each remembered to exclude it. Here no user
-- query can see a plugin, because none reads this table.
--
-- Users keep their rows in step through triggers, so no write path has to
-- remember to insert one. Deleting a user deletes its principal, and the
-- author columns are nulled as before (ON DELETE SET NULL): same meaning,
-- "that account is gone".
--
-- The principal goes BEFORE the user, not after. Deleting a user cascades
-- to their personal drive and its folders and files; an AFTER trigger ran
-- once those drives were gone, and its SET NULL then updated rows whose
-- drive no longer existed, which the drive foreign key refused, so deleting
-- any user with a personal drive failed. BEFORE, the author columns are
-- nulled while everything still exists, and the cascade runs after. A plugin's row is never deleted: an uninstall
-- stamps `removed_at`, so history still names who did it.
--
-- Restores: pg_dump creates triggers and foreign keys AFTER loading data, so
-- a restore copies both tables as they were and the trigger never fires on
-- the restored users.
-- ════════════════════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS auth.principals (
    id           UUID        PRIMARY KEY,
    kind         TEXT        NOT NULL CHECK (kind IN ('user', 'plugin')),
    -- The plugin's manifest id; NULL for a user.
    plugin_id    TEXT        NULL UNIQUE,
    -- The plugin's manifest name when last loaded; NULL for a user, whose
    -- name lives on auth.users and changes there.
    display_name TEXT        NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- When the plugin was uninstalled. A later reinstall of the same id
    -- clears it: the actor id is derived from the plugin id, so it is the
    -- same principal.
    removed_at   TIMESTAMPTZ NULL,
    CONSTRAINT principals_plugin_has_id
        CHECK ((kind = 'plugin') = (plugin_id IS NOT NULL)),
    CONSTRAINT principals_plugin_has_name
        CHECK ((kind = 'plugin') = (display_name IS NOT NULL)),
    CONSTRAINT principals_only_plugins_are_removed
        CHECK (kind = 'plugin' OR removed_at IS NULL)
);

COMMENT ON TABLE auth.principals IS
    'Everyone who can be recorded as the author of a change: one row per '
    'user (kept by triggers on auth.users) and one per plugin (registered '
    'when it loads). Author columns reference this, never auth.users, so a '
    'plugin is an author without being a user.';

INSERT INTO auth.principals (id, kind)
SELECT id, 'user' FROM auth.users
ON CONFLICT (id) DO NOTHING;

CREATE OR REPLACE FUNCTION auth.principal_for_new_user() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO auth.principals (id, kind) VALUES (NEW.id, 'user')
    ON CONFLICT (id) DO NOTHING;
    RETURN NEW;
END;
$$;

CREATE OR REPLACE FUNCTION auth.principal_for_deleted_user() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM auth.principals WHERE id = OLD.id AND kind = 'user';
    -- A BEFORE DELETE trigger must return OLD, or the delete is skipped.
    RETURN OLD;
END;
$$;

DROP TRIGGER IF EXISTS users_principal_insert ON auth.users;
CREATE TRIGGER users_principal_insert
    AFTER INSERT ON auth.users
    FOR EACH ROW EXECUTE FUNCTION auth.principal_for_new_user();

DROP TRIGGER IF EXISTS users_principal_delete ON auth.users;
CREATE TRIGGER users_principal_delete
    BEFORE DELETE ON auth.users
    FOR EACH ROW EXECUTE FUNCTION auth.principal_for_deleted_user();

-- Repoint the author columns. Each FK is found by its column, not by name,
-- so a constraint renamed by an earlier migration is still the one dropped.
-- Every existing value references a user, and every user now has a
-- principal, so the new constraints validate.
DO $$
DECLARE
    col RECORD;
    fk  TEXT;
BEGIN
    FOR col IN
        SELECT * FROM (VALUES
            ('files',   'created_by'),
            ('files',   'updated_by'),
            ('files',   'content_modified_by'),
            ('folders', 'created_by'),
            ('folders', 'updated_by')
        ) AS t(tbl, colname)
    LOOP
        FOR fk IN
            SELECT c.conname
            FROM pg_constraint c
            JOIN pg_attribute a
              ON a.attrelid = c.conrelid AND a.attnum = ANY (c.conkey)
            WHERE c.contype = 'f'
              AND c.conrelid = format('storage.%I', col.tbl)::regclass
              AND c.confrelid = 'auth.users'::regclass
              AND a.attname = col.colname
        LOOP
            EXECUTE format('ALTER TABLE storage.%I DROP CONSTRAINT %I', col.tbl, fk);
        END LOOP;
        -- Re-runnable: the test schema script applies every migration again.
        IF NOT EXISTS (
            SELECT 1 FROM pg_constraint
            WHERE conname = format('%s_%s_principal_fkey', col.tbl, col.colname)
        ) THEN
            EXECUTE format(
                'ALTER TABLE storage.%I ADD CONSTRAINT %I FOREIGN KEY (%I) '
                'REFERENCES auth.principals (id) ON DELETE SET NULL',
                col.tbl, format('%s_%s_principal_fkey', col.tbl, col.colname), col.colname
            );
        END IF;
    END LOOP;
END;
$$;

COMMENT ON COLUMN storage.folders.created_by IS
    'Who originally created the folder: a user or a plugin (auth.principals). '
    'NULL when that user has since been deleted.';
COMMENT ON COLUMN storage.folders.updated_by IS
    'Who last touched the folder (rename, move, metadata change): a user or '
    'a plugin. Same write-path discipline as updated_at.';
COMMENT ON COLUMN storage.files.created_by IS
    'Who originally uploaded the file: a user or a plugin (auth.principals). '
    'NULL when that user has since been deleted.';
COMMENT ON COLUMN storage.files.updated_by IS
    'Who last touched the file (rename, move, overwrite, restore): a user or '
    'a plugin. Same write-path discipline as updated_at.';
