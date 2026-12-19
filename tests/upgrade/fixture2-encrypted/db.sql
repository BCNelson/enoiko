--
-- PostgreSQL database dump
--

\restrict QsvDeOLgkLFl5Jf1e6WgfF5hgt1eaEdeGG7RcZfLvb58zTPv7uoKu3ghx3HDZbS

-- Dumped from database version 18.2
-- Dumped by pg_dump version 18.4 (Homebrew)

SET statement_timeout = 0;
SET lock_timeout = 0;
SET idle_in_transaction_session_timeout = 0;
SET transaction_timeout = 0;
SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SELECT pg_catalog.set_config('search_path', '', false);
SET check_function_bodies = false;
SET xmloption = content;
SET client_min_messages = warning;
SET row_security = off;

--
-- Name: audio; Type: SCHEMA; Schema: -; Owner: -
--

CREATE SCHEMA audio;


--
-- Name: auth; Type: SCHEMA; Schema: -; Owner: -
--

CREATE SCHEMA auth;


--
-- Name: caldav; Type: SCHEMA; Schema: -; Owner: -
--

CREATE SCHEMA caldav;


--
-- Name: carddav; Type: SCHEMA; Schema: -; Owner: -
--

CREATE SCHEMA carddav;


--
-- Name: collab; Type: SCHEMA; Schema: -; Owner: -
--

CREATE SCHEMA collab;


--
-- Name: faces; Type: SCHEMA; Schema: -; Owner: -
--

CREATE SCHEMA faces;


--
-- Name: jobs; Type: SCHEMA; Schema: -; Owner: -
--

CREATE SCHEMA jobs;


--
-- Name: notif; Type: SCHEMA; Schema: -; Owner: -
--

CREATE SCHEMA notif;


--
-- Name: storage; Type: SCHEMA; Schema: -; Owner: -
--

CREATE SCHEMA storage;


--
-- Name: citext; Type: EXTENSION; Schema: -; Owner: -
--

CREATE EXTENSION IF NOT EXISTS citext WITH SCHEMA public;


--
-- Name: EXTENSION citext; Type: COMMENT; Schema: -; Owner: -
--

COMMENT ON EXTENSION citext IS 'data type for case-insensitive character strings';


--
-- Name: ltree; Type: EXTENSION; Schema: -; Owner: -
--

CREATE EXTENSION IF NOT EXISTS ltree WITH SCHEMA public;


--
-- Name: EXTENSION ltree; Type: COMMENT; Schema: -; Owner: -
--

COMMENT ON EXTENSION ltree IS 'data type for hierarchical tree-like structures';


--
-- Name: pg_trgm; Type: EXTENSION; Schema: -; Owner: -
--

CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA public;


--
-- Name: EXTENSION pg_trgm; Type: COMMENT; Schema: -; Owner: -
--

COMMENT ON EXTENSION pg_trgm IS 'text similarity measurement and index searching based on trigrams';


--
-- Name: device_code_status; Type: TYPE; Schema: auth; Owner: -
--

CREATE TYPE auth.device_code_status AS ENUM (
    'pending',
    'authorized',
    'denied',
    'expired'
);


--
-- Name: magic_link_status; Type: TYPE; Schema: auth; Owner: -
--

CREATE TYPE auth.magic_link_status AS ENUM (
    'pending',
    'used',
    'expired'
);


--
-- Name: userrole; Type: TYPE; Schema: auth; Owner: -
--

CREATE TYPE auth.userrole AS ENUM (
    'owner',
    'admin',
    'user'
);


--
-- Name: grant_role; Type: TYPE; Schema: storage; Owner: -
--

CREATE TYPE storage.grant_role AS ENUM (
    'owner',
    'editor',
    'contributor',
    'commenter',
    'viewer'
);


--
-- Name: TYPE grant_role; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON TYPE storage.grant_role IS 'Role-keyed grant strength. Declaration order is sort order: ORDER BY role ASC yields owner → viewer (strongest → weakest), matching the share-dialog and shared-with-me UX. Adding a new role is ALTER TYPE ADD VALUE; renaming is ALTER TYPE RENAME VALUE. Dropping or reordering is not supported — adjust the roster only by append.';


--
-- Name: enqueue_cleanup_after_grant_removed(); Type: FUNCTION; Schema: auth; Owner: -
--

CREATE FUNCTION auth.enqueue_cleanup_after_grant_removed() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    -- `ON CONFLICT DO UPDATE SET enqueued_at = EXCLUDED.enqueued_at`
    -- (instead of DO NOTHING) is the drain-race guard: a revoke
    -- that fires between the drain's SELECT and its DELETE bumps
    -- `enqueued_at`, so the drain's stale (user_id, enqueued_at)
    -- DELETE no-ops and the user is re-swept on the next tick.
    -- `DO NOTHING` would leave the drain racing with the enqueue
    -- and silently losing the second revoke's cleanup signal.
    --
    -- `WHERE EXISTS (SELECT 1 FROM auth.users …)` is the delete-
    -- user cascade guard. The admin user-delete flow deletes the
    -- user row first (which CASCADEs to `auth.user_favorites` /
    -- `auth.user_recent_files` / `auth.cleanup_queue` itself,
    -- closing the leak the normal way) and THEN deletes the
    -- user's `role_grants` rows explicitly (role_grants has no FK
    -- back to auth.users because subject_id is polymorphic). That
    -- second DELETE fires this trigger with a `subject_id` that
    -- no longer exists in auth.users within the same transaction,
    -- and the INSERT below would 500 on the FK — a correctness
    -- bug Hurl tests surface via the `admin/users` delete path.
    -- Skipping the INSERT when the user is already gone is safe:
    -- their favorites/recent rows cascaded away with the user,
    -- so there is nothing left to sweep.
    IF OLD.subject_type = 'user' THEN
        INSERT INTO auth.cleanup_queue (user_id)
        SELECT OLD.subject_id
        WHERE EXISTS (SELECT 1 FROM auth.users WHERE id = OLD.subject_id)
        ON CONFLICT (user_id) DO UPDATE
            SET enqueued_at = EXCLUDED.enqueued_at;
    ELSIF OLD.subject_type = 'group' THEN
        -- Recursive expansion over nested groups. The
        -- `subject_group_members` row holds EXACTLY one of
        -- `member_user_id` / `member_group_id` (xor
        -- CHECK in the table) — the CTE walks `member_group_id`
        -- edges and the final SELECT projects `member_user_id`
        -- leaves. ON CONFLICT folds a user who belongs to several
        -- nested groups all under the revoked parent into one
        -- queue row; the DO UPDATE bumps the timestamp so the
        -- same drain-race guard applies.
        --
        -- The join against `auth.users` filters out already-deleted
        -- members for the same reason the user-subject branch
        -- guards above. A revoked group grant whose members
        -- include a just-deleted user would otherwise 500 on the
        -- FK.
        INSERT INTO auth.cleanup_queue (user_id)
        WITH RECURSIVE reachable_groups(group_id) AS (
            SELECT OLD.subject_id
            UNION
            SELECT sgm.member_group_id
            FROM auth.subject_group_members sgm
            JOIN reachable_groups rg ON sgm.group_id = rg.group_id
            WHERE sgm.member_group_id IS NOT NULL
        )
        SELECT DISTINCT sgm.member_user_id
        FROM auth.subject_group_members sgm
        JOIN reachable_groups rg ON sgm.group_id = rg.group_id
        JOIN auth.users u ON u.id = sgm.member_user_id
        WHERE sgm.member_user_id IS NOT NULL
        ON CONFLICT (user_id) DO UPDATE
            SET enqueued_at = EXCLUDED.enqueued_at;
    END IF;
    -- 'token' subjects: nothing to enqueue (no per-user state).
    RETURN OLD;
END;
$$;


--
-- Name: FUNCTION enqueue_cleanup_after_grant_removed(); Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON FUNCTION auth.enqueue_cleanup_after_grant_removed() IS 'Fans a role_grants DELETE into per-user queue rows. User subjects enqueue themselves; group subjects fan out through transitive subject_group_members. Token subjects skipped (no per-user state).';


--
-- Name: is_session_active(timestamp with time zone); Type: FUNCTION; Schema: auth; Owner: -
--

CREATE FUNCTION auth.is_session_active(expires_at timestamp with time zone) RETURNS boolean
    LANGUAGE plpgsql IMMUTABLE
    AS $$
BEGIN
  RETURN expires_at > now();
END;
$$;


--
-- Name: log_calendar_sync_changes_del(); Type: FUNCTION; Schema: caldav; Owner: -
--

CREATE FUNCTION caldav.log_calendar_sync_changes_del() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    INSERT INTO caldav.calendar_sync_changes
        (collection_calendar_id, member_id, member_ical_uid, change_kind)
    SELECT calendar_id, id, ical_uid, 'deleted'
      FROM changed_rows;

    RETURN NULL;
END;
$$;


--
-- Name: log_calendar_sync_changes_ins(); Type: FUNCTION; Schema: caldav; Owner: -
--

CREATE FUNCTION caldav.log_calendar_sync_changes_ins() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    INSERT INTO caldav.calendar_sync_changes
        (collection_calendar_id, member_id, member_ical_uid, change_kind)
    SELECT calendar_id, id, ical_uid, 'created'
      FROM changed_rows;

    RETURN NULL;
END;
$$;


--
-- Name: log_calendar_sync_changes_upd(); Type: FUNCTION; Schema: caldav; Owner: -
--

CREATE FUNCTION caldav.log_calendar_sync_changes_upd() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    INSERT INTO caldav.calendar_sync_changes
        (collection_calendar_id, member_id, member_ical_uid, change_kind)
    SELECT n.calendar_id, n.id, n.ical_uid, 'updated'
      FROM old_rows o
      JOIN new_rows n USING (id)
     WHERE (o.summary, o.description, o.location, o.start_time, o.end_time,
            o.all_day, o.rrule, o.ical_uid, o.ical_data)
           IS DISTINCT FROM
           (n.summary, n.description, n.location, n.start_time, n.end_time,
            n.all_day, n.rrule, n.ical_uid, n.ical_data);

    RETURN NULL;
END;
$$;


--
-- Name: log_calendar_todo_sync_changes_upd(); Type: FUNCTION; Schema: caldav; Owner: -
--

CREATE FUNCTION caldav.log_calendar_todo_sync_changes_upd() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    INSERT INTO caldav.calendar_sync_changes
        (collection_calendar_id, member_id, member_ical_uid, change_kind)
    SELECT n.calendar_id, n.id, n.ical_uid, 'updated'
      FROM old_rows o
      JOIN new_rows n USING (id)
     WHERE (o.summary, o.description, o.location, o.status, o.percent_complete,
            o.priority, o.start_time, o.due_time, o.completed_at, o.all_day,
            o.rrule, o.ical_uid, o.ical_data, o.recurrence_id)
           IS DISTINCT FROM
           (n.summary, n.description, n.location, n.status, n.percent_complete,
            n.priority, n.start_time, n.due_time, n.completed_at, n.all_day,
            n.rrule, n.ical_uid, n.ical_data, n.recurrence_id);

    RETURN NULL;
END;
$$;


--
-- Name: log_contact_sync_changes_del(); Type: FUNCTION; Schema: carddav; Owner: -
--

CREATE FUNCTION carddav.log_contact_sync_changes_del() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    INSERT INTO carddav.contact_sync_changes
        (collection_address_book_id, member_id, member_uid, change_kind)
    SELECT address_book_id, id, uid, 'deleted'
      FROM changed_rows;

    RETURN NULL;
END;
$$;


--
-- Name: log_contact_sync_changes_ins(); Type: FUNCTION; Schema: carddav; Owner: -
--

CREATE FUNCTION carddav.log_contact_sync_changes_ins() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    INSERT INTO carddav.contact_sync_changes
        (collection_address_book_id, member_id, member_uid, change_kind)
    SELECT address_book_id, id, uid, 'created'
      FROM changed_rows;

    RETURN NULL;
END;
$$;


--
-- Name: log_contact_sync_changes_upd(); Type: FUNCTION; Schema: carddav; Owner: -
--

CREATE FUNCTION carddav.log_contact_sync_changes_upd() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    INSERT INTO carddav.contact_sync_changes
        (collection_address_book_id, member_id, member_uid, change_kind)
    SELECT n.address_book_id, n.id, n.uid, 'updated'
      FROM old_rows o
      JOIN new_rows n USING (id)
     WHERE (o.uid, o.full_name, o.first_name, o.last_name, o.nickname,
            o.organization, o.title, o.notes, o.photo_url, o.birthday,
            o.anniversary, o.email, o.phone, o.address, o.vcard, o.etag)
           IS DISTINCT FROM
           (n.uid, n.full_name, n.first_name, n.last_name, n.nickname,
            n.organization, n.title, n.notes, n.photo_url, n.birthday,
            n.anniversary, n.email, n.phone, n.address, n.vcard, n.etag);

    RETURN NULL;
END;
$$;


--
-- Name: add_blob_references(text[]); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.add_blob_references(p_hashes text[]) RETURNS text[]
    LANGUAGE plpgsql
    AS $$
DECLARE
    v_unmatched TEXT[];
BEGIN
    IF p_hashes IS NULL OR cardinality(p_hashes) = 0 THEN
        RETURN ARRAY[]::TEXT[];
    END IF;

    WITH hc AS (
        SELECT h AS blob_hash, COUNT(*)::int AS cnt
          FROM unnest(p_hashes) AS h
         WHERE h IS NOT NULL
         GROUP BY h
    ),
    bumped_manifests AS (
        UPDATE storage.chunk_manifests m
           SET ref_count = m.ref_count + hc.cnt
          FROM hc
         WHERE m.file_hash = hc.blob_hash
        RETURNING m.file_hash
    ),
    bumped_blobs AS (
        UPDATE storage.blobs b
           SET ref_count   = b.ref_count + hc.cnt,
               orphaned_at = NULL
          FROM hc
         WHERE b.hash = hc.blob_hash
           AND NOT EXISTS (
                   SELECT 1 FROM bumped_manifests WHERE file_hash = hc.blob_hash
               )
        RETURNING b.hash
    )
    SELECT COALESCE(array_agg(hc.blob_hash), ARRAY[]::TEXT[])
      INTO v_unmatched
      FROM hc
     WHERE NOT EXISTS (SELECT 1 FROM bumped_manifests WHERE file_hash = hc.blob_hash)
       AND NOT EXISTS (SELECT 1 FROM bumped_blobs     WHERE hash      = hc.blob_hash);

    RETURN v_unmatched;
END;
$$;


--
-- Name: FUNCTION add_blob_references(p_hashes text[]); Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON FUNCTION storage.add_blob_references(p_hashes text[]) IS 'Manifest-first blob reference increment for SQL callers. Returns hashes that matched no registry row. Rust twin: DedupService::add_reference — change both together.';


--
-- Name: bump_folder_content_from_files_stmt(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.bump_folder_content_from_files_stmt() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;
    UPDATE storage.folders f
       SET content_modified_at = NOW()
      FROM (SELECT DISTINCT folder_id
              FROM changed_rows
             WHERE folder_id IS NOT NULL) c
     WHERE f.id = c.folder_id
       AND f.content_modified_at IS DISTINCT FROM NOW();
    RETURN NULL;
END;
$$;


--
-- Name: bump_folder_content_from_files_stmt_upd(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.bump_folder_content_from_files_stmt_upd() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;
    WITH changed AS (
        SELECT o.folder_id AS old_fid, n.folder_id AS new_fid
          FROM old_rows o
          JOIN new_rows n USING (id)
         WHERE (o.name, o.folder_id, o.is_trashed)
               IS DISTINCT FROM
               (n.name, n.folder_id, n.is_trashed)
    ),
    targets AS (
        SELECT old_fid AS fid FROM changed WHERE old_fid IS NOT NULL
        UNION
        SELECT new_fid        FROM changed WHERE new_fid IS NOT NULL
    )
    UPDATE storage.folders f
       SET content_modified_at = NOW()
      FROM targets t
     WHERE f.id = t.fid
       AND f.content_modified_at IS DISTINCT FROM NOW();
    RETURN NULL;
END;
$$;


--
-- Name: bump_folder_content_from_folders_stmt(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.bump_folder_content_from_folders_stmt() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;
    UPDATE storage.folders f
       SET content_modified_at = NOW()
      FROM (SELECT DISTINCT parent_id
              FROM changed_rows
             WHERE parent_id IS NOT NULL) c
     WHERE f.id = c.parent_id
       AND f.content_modified_at IS DISTINCT FROM NOW();
    RETURN NULL;
END;
$$;


--
-- Name: bump_folder_content_from_folders_stmt_upd(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.bump_folder_content_from_folders_stmt_upd() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;
    WITH changed AS (
        SELECT o.parent_id AS old_pid, n.parent_id AS new_pid
          FROM old_rows o
          JOIN new_rows n USING (id)
         WHERE (o.name, o.parent_id, o.is_trashed)
               IS DISTINCT FROM
               (n.name, n.parent_id, n.is_trashed)
    ),
    targets AS (
        SELECT old_pid AS pid FROM changed WHERE old_pid IS NOT NULL
        UNION
        SELECT new_pid        FROM changed WHERE new_pid IS NOT NULL
    )
    UPDATE storage.folders f
       SET content_modified_at = NOW()
      FROM targets t
     WHERE f.id = t.pid
       AND f.content_modified_at IS DISTINCT FROM NOW();
    RETURN NULL;
END;
$$;


--
-- Name: bump_tree_from_files_stmt(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.bump_tree_from_files_stmt() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    INSERT INTO storage.tree_etag_dirty (lpath, folder_id, drive_id)
    SELECT DISTINCT fo.lpath, fo.id, fo.drive_id
      FROM (SELECT DISTINCT folder_id
              FROM changed_rows
             WHERE folder_id IS NOT NULL) c
      JOIN storage.folders fo ON fo.id = c.folder_id;

    RETURN NULL;
END;
$$;


--
-- Name: bump_tree_from_files_stmt_upd(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.bump_tree_from_files_stmt_upd() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    WITH changed AS (
        SELECT o.folder_id AS old_folder_id, n.folder_id AS new_folder_id
          FROM old_rows o
          JOIN new_rows n USING (id)
         WHERE (o.name, o.folder_id, o.blob_hash, o.size,
                o.mime_type, o.is_trashed, o.updated_at)
               IS DISTINCT FROM
               (n.name, n.folder_id, n.blob_hash, n.size,
                n.mime_type, n.is_trashed, n.updated_at)
    )
    INSERT INTO storage.tree_etag_dirty (lpath, folder_id, drive_id)
    SELECT DISTINCT fo.lpath, fo.id, fo.drive_id
      FROM (SELECT old_folder_id AS folder_id
              FROM changed WHERE old_folder_id IS NOT NULL
            UNION
            SELECT new_folder_id
              FROM changed WHERE new_folder_id IS NOT NULL) c
      JOIN storage.folders fo ON fo.id = c.folder_id;

    RETURN NULL;
END;
$$;


--
-- Name: bump_tree_from_folders_stmt(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.bump_tree_from_folders_stmt() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    v_lpath     ltree[];
    v_folder_id uuid[];
    v_drive_id  uuid[];
    v_immediate boolean[];
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    SELECT array_agg(t.lpath), array_agg(t.parent_id),
           array_agg(t.drive_id), array_agg(t.immediate)
      INTO v_lpath, v_folder_id, v_drive_id, v_immediate
      FROM (SELECT DISTINCT
                   subpath(r.lpath, 0, nlevel(r.lpath) - 1) AS lpath,
                   r.parent_id,
                   r.drive_id,
                   NOT EXISTS (SELECT 1 FROM changed_rows p
                                WHERE p.id = r.parent_id) AS immediate
              FROM changed_rows r
             WHERE r.lpath IS NOT NULL
               AND nlevel(r.lpath) > 1) t;

    PERFORM storage.tree_etag_bump_or_enqueue(
        v_lpath, v_folder_id, v_drive_id, v_immediate);

    RETURN NULL;
END;
$$;


--
-- Name: bump_tree_from_folders_stmt_upd(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.bump_tree_from_folders_stmt_upd() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    v_lpath     ltree[];
    v_folder_id uuid[];
    v_drive_id  uuid[];
    v_immediate boolean[];
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    WITH changed AS (
        SELECT n.id,
               o.lpath     AS old_lpath,
               o.parent_id AS old_parent_id,
               o.drive_id  AS old_drive_id,
               n.lpath     AS new_lpath,
               n.parent_id AS new_parent_id,
               n.drive_id  AS new_drive_id
          FROM old_rows o
          JOIN new_rows n USING (id)
         WHERE (o.name, o.parent_id, o.is_trashed, o.updated_at)
               IS DISTINCT FROM
               (n.name, n.parent_id, n.is_trashed, n.updated_at)
    ),
    sides AS (
        SELECT old_lpath AS lpath, old_parent_id AS parent_id,
               old_drive_id AS drive_id
          FROM changed WHERE old_lpath IS NOT NULL
        UNION
        SELECT new_lpath, new_parent_id, new_drive_id
          FROM changed WHERE new_lpath IS NOT NULL
    )
    SELECT array_agg(t.lpath), array_agg(t.parent_id),
           array_agg(t.drive_id), array_agg(t.immediate)
      INTO v_lpath, v_folder_id, v_drive_id, v_immediate
      FROM (SELECT DISTINCT
                   subpath(s.lpath, 0, nlevel(s.lpath) - 1) AS lpath,
                   s.parent_id,
                   s.drive_id,
                   NOT EXISTS (SELECT 1 FROM changed c
                                WHERE c.id = s.parent_id) AS immediate
              FROM sides s
             WHERE nlevel(s.lpath) > 1) t;

    PERFORM storage.tree_etag_bump_or_enqueue(
        v_lpath, v_folder_id, v_drive_id, v_immediate);

    RETURN NULL;
END;
$$;


--
-- Name: caller_accessible_drives(uuid, text); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.caller_accessible_drives(p_caller_id uuid, p_policy_flag text DEFAULT NULL::text) RETURNS TABLE(drive_id uuid)
    LANGUAGE sql STABLE
    AS $$
    SELECT d.id
      FROM storage.drives_effective d
     WHERE EXISTS (
             SELECT 1 FROM storage.role_grants g
              WHERE g.resource_type = 'drive'
                AND g.resource_id   = d.id
                AND ( (g.subject_type = 'user'  AND g.subject_id = p_caller_id)
                   OR (g.subject_type = 'group' AND g.subject_id IN
                           (SELECT storage.caller_group_ids(p_caller_id))) )
                AND (g.expires_at IS NULL OR g.expires_at > NOW())
           )
       AND (
            p_policy_flag IS NULL
         OR (d.effective_policies->>p_policy_flag)::boolean = true
       );
$$;


--
-- Name: caller_group_ids(uuid); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.caller_group_ids(caller uuid) RETURNS SETOF uuid
    LANGUAGE sql STABLE
    AS $$
    WITH RECURSIVE user_groups AS (
        -- Direct memberships: groups the caller is listed in as a user.
        SELECT group_id
          FROM auth.subject_group_members
         WHERE member_user_id = caller

        UNION

        -- Transitive memberships: groups that contain a group the caller
        -- already belongs to. Repeats until no new rows are produced.
        SELECT m.group_id
          FROM auth.subject_group_members m
          JOIN user_groups ug ON m.member_group_id = ug.group_id
    )
    SELECT group_id FROM user_groups;
$$;


--
-- Name: cascade_folder_path(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.cascade_folder_path() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NEW;
    END IF;

    IF OLD.path IS DISTINCT FROM NEW.path OR OLD.lpath IS DISTINCT FROM NEW.lpath THEN
        -- Single batch update: rewrite path/lpath for every descendant
        -- folder at once via the GiST lpath index.
        UPDATE storage.folders
           SET path  = NEW.path || substr(path, length(OLD.path) + 1),
               lpath = NEW.lpath || subpath(lpath, nlevel(OLD.lpath))
         WHERE lpath <@ OLD.lpath
           AND id != NEW.id;
    END IF;

    -- D6: cascade `drive_id` to every descendant folder + file when the
    -- moved row's drive_id has changed (cross-drive move). The GiST
    -- index covers the folder predicate; `storage.files.drive_id` is
    -- updated through the folder→file FK relation since files only
    -- carry `folder_id` directly (drive_id is a denormalised dual-write).
    --
    -- Triggered on the column-list `AFTER UPDATE OF path, lpath, drive_id`
    -- registration below — so this branch only runs when the explicit
    -- move statement on the moved row sets `drive_id` to a new value.
    -- The descendant batch UPDATE that fires from the path/lpath branch
    -- above doesn't touch drive_id, so the trigger doesn't recurse on
    -- the per-descendant rewrite.
    IF OLD.drive_id IS DISTINCT FROM NEW.drive_id THEN
        UPDATE storage.folders
           SET drive_id = NEW.drive_id
         WHERE lpath <@ NEW.lpath
           AND drive_id = OLD.drive_id;

        UPDATE storage.files f
           SET drive_id = NEW.drive_id
          FROM storage.folders fo
         WHERE f.folder_id = fo.id
           AND fo.lpath <@ NEW.lpath
           AND f.drive_id = OLD.drive_id;
    END IF;

    RETURN NEW;
END;
$$;


--
-- Name: check_no_orphan_root_folder(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.check_no_orphan_root_folder() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    -- Non-root rows are guaranteed correct by their parent_id FK.
    IF NEW.parent_id IS NOT NULL THEN
        RETURN NULL;
    END IF;

    -- Trashed root folders are soft-deleted in place — the resolver
    -- never lands on them, and they were valid roots before they got
    -- trashed. Skip enforcement; the row's history is preserved.
    IF NEW.is_trashed THEN
        RETURN NULL;
    END IF;

    -- Cascade-delete guard (NEW in this migration).
    --
    -- The trigger is DEFERRABLE INITIALLY DEFERRED — it fires at COMMIT
    -- with `NEW` captured at trigger-queue time. If the row was
    -- subsequently deleted in the same transaction (e.g. the cascade
    -- path from `DELETE FROM auth.users` → SET NULL on created_by /
    -- updated_by → cascade DELETE storage.drives → cascade DELETE
    -- storage.folders), the invariant no longer applies: there's no
    -- orphan because the row itself is gone.
    IF NOT EXISTS (SELECT 1 FROM storage.folders WHERE id = NEW.id) THEN
        RETURN NULL;
    END IF;

    -- The core check: some drive must point at this row as its
    -- root_folder_id, AND that drive must be the same one carrying
    -- our drive_id (the 1:1 bidirectional invariant from §3).
    IF NOT EXISTS (
        SELECT 1 FROM storage.drives d
         WHERE d.id = NEW.drive_id
           AND d.root_folder_id = NEW.id
    ) THEN
        RAISE EXCEPTION
            'Orphan root folder rejected: storage.folders id=% has '
            'parent_id IS NULL and drive_id=%, but no drive has '
            'root_folder_id pointing at it. Root folders must be '
            'created via the atomic four-write transaction (see '
            'docs/plan/drive.md §3 and DrivePgRepository::'
            'create_personal_drive_atomic); direct SQL is not '
            'supported.',
            NEW.id, NEW.drive_id;
    END IF;

    RETURN NULL;
END;
$$;


--
-- Name: FUNCTION check_no_orphan_root_folder(); Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON FUNCTION storage.check_no_orphan_root_folder() IS 'DB-level guard for the "every root folder belongs to a drive" invariant. Wired as a DEFERRABLE INITIALLY DEFERRED constraint trigger so the atomic create transaction (folder INSERTed before drive UPDATEd) commits cleanly. Skips the check on rows that were deleted in the same tx (cascade path from user delete). See docs/plan/drive.md §3.';


--
-- Name: chunk_manifests_stamp_referenced_at(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.chunk_manifests_stamp_referenced_at() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    NEW.referenced_at := now();
    RETURN NEW;
END;
$$;


--
-- Name: cleanup_role_grants_on_resource_delete(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.cleanup_role_grants_on_resource_delete() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    DELETE FROM storage.role_grants
     WHERE resource_type = TG_ARGV[0]
       AND resource_id   = OLD.id;
    RETURN OLD;
END;
$$;


--
-- Name: cleanup_role_grants_on_subject_delete(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.cleanup_role_grants_on_subject_delete() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    DELETE FROM storage.role_grants
     WHERE subject_type = TG_ARGV[0]
       AND subject_id   = OLD.id;
    RETURN OLD;
END;
$$;


--
-- Name: cleanup_share_on_last_role_grant_delete(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.cleanup_share_on_last_role_grant_delete() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF OLD.subject_type = 'token' THEN
        DELETE FROM storage.shares s
         WHERE s.id = OLD.subject_id
           AND NOT EXISTS (
               SELECT 1 FROM storage.role_grants rg
                WHERE rg.subject_type = 'token'
                  AND rg.subject_id   = OLD.subject_id
           );
    END IF;
    RETURN OLD;
END;
$$;


--
-- Name: FUNCTION cleanup_share_on_last_role_grant_delete(); Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON FUNCTION storage.cleanup_share_on_last_role_grant_delete() IS 'Reverse cascade: deletes storage.shares row when its last token role grant is removed. Pairs with trg_cleanup_role_grants_token (forward direction).';


--
-- Name: compute_folder_path(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.compute_folder_path() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    parent_path TEXT;
    parent_lpath ltree;
    my_label TEXT;
BEGIN
    -- Convert UUID to a valid ltree label (replace '-' with '_')
    my_label := replace(NEW.id::text, '-', '_');

    IF NEW.parent_id IS NULL THEN
        NEW.path  := NEW.name;
        NEW.lpath := my_label::ltree;
    ELSE
        SELECT path, lpath INTO parent_path, parent_lpath
          FROM storage.folders WHERE id = NEW.parent_id;

        NEW.path  := parent_path || '/' || NEW.name;
        NEW.lpath := parent_lpath || my_label::ltree;
    END IF;
    RETURN NEW;
END;
$$;


--
-- Name: copy_file_satellites(uuid[], uuid[]); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.copy_file_satellites(p_old_ids uuid[], p_new_ids uuid[]) RETURNS void
    LANGUAGE plpgsql
    AS $$
DECLARE
    v_unmatched TEXT[];
BEGIN
    IF p_old_ids IS NULL OR cardinality(p_old_ids) = 0 THEN
        RETURN;
    END IF;

    IF p_new_ids IS NULL OR cardinality(p_old_ids) <> cardinality(p_new_ids) THEN
        RAISE EXCEPTION
            'copy_file_satellites: id arrays must correspond positionally (% old vs % new)',
            cardinality(p_old_ids), COALESCE(cardinality(p_new_ids), 0);
    END IF;

    -- 1. WebDAV dead properties. RFC 4918 §8.8 requires COPY to duplicate
    --    them: properties describe the resource, and the copy is a resource.
    INSERT INTO storage.webdav_dead_properties
        (file_id, namespace, local_name, value)
    SELECT m.new_id, dp.namespace, dp.local_name, dp.value
      FROM unnest(p_old_ids, p_new_ids) AS m(old_id, new_id)
      JOIN storage.webdav_dead_properties dp ON dp.file_id = m.old_id;

    -- 2. A reference on the copied content, so deleting the original cannot
    --    reap bytes the copy still needs. Read from the NEW rows rather than
    --    the old ones: that is what makes an unreferenceable copy impossible
    --    to create, since a row that failed to insert contributes nothing.
    SELECT storage.add_blob_references(array_agg(f.blob_hash))
      INTO v_unmatched
      FROM unnest(p_new_ids) AS n(id)
      JOIN storage.files f ON f.id = n.id
     WHERE NOT f.is_trashed;

    IF v_unmatched IS NOT NULL AND cardinality(v_unmatched) > 0 THEN
        RAISE WARNING
            'copy_file_satellites: % copied file(s) reference a blob with no registry row (first: %); source was already broken',
            cardinality(v_unmatched), v_unmatched[1];
    END IF;

    -- 3. File-keyed attachments — client previews, subtitles, cover art.
    --    DUPLICATED rather than shared, because the key is `file_id` and the
    --    copy is a different file. `uploaded_by` carries over: the person
    --    who supplied the bytes did not change because someone copied the
    --    file, and rewriting it to the copier would forge provenance.
    WITH copied AS (
        INSERT INTO storage.file_attached_blobs
            (file_id, kind, variant, blob_hash, content_type, uploaded_by)
        SELECT m.new_id, a.kind, a.variant, a.blob_hash, a.content_type, a.uploaded_by
          FROM unnest(p_old_ids, p_new_ids) AS m(old_id, new_id)
          JOIN storage.file_attached_blobs a ON a.file_id = m.old_id
        RETURNING blob_hash
    )
    SELECT storage.add_blob_references(array_agg(blob_hash))
      INTO v_unmatched
      FROM copied;

    IF v_unmatched IS NOT NULL AND cardinality(v_unmatched) > 0 THEN
        RAISE WARNING
            'copy_file_satellites: % attached blob(s) reference no registry row (first: %); source was already broken',
            cardinality(v_unmatched), v_unmatched[1];
    END IF;

    -- 4. The content clock and its principal, same argument as arm 3: these
    --    bytes were last authored by that person at that time, and copying
    --    them changed neither. Both INSERT paths leave the clock to its
    --    DEFAULT NOW() and the principal to NULL, so this is where a copy
    --    gets its real answer.
    UPDATE storage.files nf
       SET content_modified_at = src.content_modified_at,
           content_modified_by = src.content_modified_by
      FROM unnest(p_old_ids, p_new_ids) AS m(old_id, new_id)
      JOIN storage.files src ON src.id = m.old_id
     WHERE nf.id = m.new_id;

    -- 5. The lanes. One row per (file, person), so the copy inherits the
    --    source's editors and shows up where their work shows up. Keyed on
    --    the NEW file id, so this duplicates the mapping rather than sharing
    --    it — the same distinction arm 3 draws for attachments.
    INSERT INTO storage.file_content_touches (file_id, user_id, touched_at)
    SELECT m.new_id, t.user_id, t.touched_at
      FROM unnest(p_old_ids, p_new_ids) AS m(old_id, new_id)
      JOIN storage.file_content_touches t ON t.file_id = m.old_id
    ON CONFLICT (file_id, user_id) DO UPDATE
        SET touched_at = GREATEST(
                storage.file_content_touches.touched_at, EXCLUDED.touched_at);

    -- ── Deliberately absent ──────────────────────────────────────────────
    --
    -- storage.comments (future): NOT copied. A copy is a new artifact; the
    --   discussion belongs to the original.
    --
    -- content_derived_blobs, blob_extracted_text, faces.faces: content-keyed.
    --   The copy shares the source's hash, so it already sees them — copying
    --   would duplicate rows that are keyed on the very thing being shared.
    --
    -- storage.favorites, recent_items, shares: properties of the ORIGINAL's
    --   relationship to users, not of its content.
END;
$$;


--
-- Name: FUNCTION copy_file_satellites(p_old_ids uuid[], p_new_ids uuid[]); Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON FUNCTION storage.copy_file_satellites(p_old_ids uuid[], p_new_ids uuid[]) IS 'Everything that follows a file on COPY, in one place for both copy paths: dead properties, a blob reference, file-keyed attachments, the content clock + principal, and the content-touch lanes. Provenance is PRESERVED throughout — copying bytes does not make the copier their author. Arrays correspond positionally; a length mismatch raises.';


--
-- Name: copy_folder_tree(uuid, uuid, text); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.copy_folder_tree(p_source_id uuid, p_target_parent_id uuid, p_dest_name text DEFAULT NULL::text) RETURNS TABLE(new_root_id text, folders_copied bigint, files_copied bigint)
    LANGUAGE plpgsql
    AS $$
DECLARE
    v_root_lpath    ltree;
    v_root_depth    INT;
    v_max_depth     INT;
    v_level         INT;
    v_folders       BIGINT := 0;
    v_files         BIGINT := 0;
    v_inserted      BIGINT;
    v_new_root      UUID;
    v_dest_drive_id UUID;
BEGIN
    -- Validate source exists.
    SELECT fo.lpath, nlevel(fo.lpath)
      INTO v_root_lpath, v_root_depth
      FROM storage.folders fo
     WHERE fo.id = p_source_id AND NOT fo.is_trashed;

    IF v_root_lpath IS NULL THEN
        RAISE EXCEPTION 'Source folder not found: %', p_source_id
            USING ERRCODE = 'P0002';  -- no_data_found
    END IF;

    -- Resolve destination drive_id once up front (cross-drive copy path).
    IF p_target_parent_id IS NULL THEN
        SELECT fo.drive_id INTO v_dest_drive_id
          FROM storage.folders fo
         WHERE fo.id = p_source_id;
    ELSE
        SELECT fo.drive_id INTO v_dest_drive_id
          FROM storage.folders fo
         WHERE fo.id = p_target_parent_id AND NOT fo.is_trashed;
        IF v_dest_drive_id IS NULL THEN
            RAISE EXCEPTION 'Target parent folder not found: %', p_target_parent_id
                USING ERRCODE = 'P0002';
        END IF;
    END IF;

    -- Temp mapping: every folder in the subtree → new UUID.
    CREATE TEMP TABLE IF NOT EXISTS _copy_map(
        old_id UUID PRIMARY KEY,
        new_id UUID NOT NULL DEFAULT gen_random_uuid()
    ) ON COMMIT DROP;
    TRUNCATE _copy_map;

    INSERT INTO _copy_map(old_id)
    SELECT fo.id
      FROM storage.folders fo
     WHERE NOT fo.is_trashed
       AND fo.lpath <@ v_root_lpath;

    SELECT cm.new_id INTO v_new_root
      FROM _copy_map cm WHERE cm.old_id = p_source_id;

    SELECT MAX(nlevel(fo.lpath))
      INTO v_max_depth
      FROM storage.folders fo
      JOIN _copy_map cm ON fo.id = cm.old_id;

    -- ── Insert folders level by level ──
    -- Post-D7: `user_id` intentionally omitted from the column list so
    -- copied rows leave the (now-nullable) column NULL. Provenance is
    -- carried by `created_by` / `updated_by` (§14 columns) — preserved
    -- from source so authorship survives the copy.
    FOR v_level IN v_root_depth .. v_max_depth LOOP
        INSERT INTO storage.folders(
            id, name, parent_id,
            drive_id, created_by, updated_by
        )
        SELECT cm.new_id,
               CASE WHEN fo.id = p_source_id AND p_dest_name IS NOT NULL
                    THEN p_dest_name ELSE fo.name END,
               CASE WHEN fo.id = p_source_id THEN p_target_parent_id
                    ELSE pm.new_id END,
               v_dest_drive_id,
               fo.created_by,
               fo.updated_by
          FROM storage.folders fo
          JOIN _copy_map cm ON fo.id = cm.old_id
          LEFT JOIN _copy_map pm ON fo.parent_id = pm.old_id
         WHERE NOT fo.is_trashed
           AND nlevel(fo.lpath) = v_level;

        GET DIAGNOSTICS v_inserted = ROW_COUNT;
        v_folders := v_folders + v_inserted;
    END LOOP;

    -- Temp mapping for files src→dst (dst ids pre-allocated so we can hand
    -- both sides to copy_file_satellites below).
    CREATE TEMP TABLE IF NOT EXISTS _copy_file_map(
        old_id UUID PRIMARY KEY,
        new_id UUID NOT NULL DEFAULT gen_random_uuid()
    ) ON COMMIT DROP;
    TRUNCATE _copy_file_map;

    INSERT INTO _copy_file_map(old_id)
    SELECT f.id
      FROM storage.files f
      JOIN _copy_map cm ON f.folder_id = cm.old_id
     WHERE NOT f.is_trashed;

    -- ── Batch copy all files (zero-copy: same blob_hash) ──
    -- Post-D7: `user_id` omitted. Provenance via `created_by`/`updated_by`.
    -- `category_order` is copied, not recomputed — see the header.
    INSERT INTO storage.files(
        id, name, folder_id, blob_hash, size, mime_type,
        media_sort_date, category_order, drive_id, created_by, updated_by
    )
    SELECT fm.new_id, f.name, cm.new_id, f.blob_hash, f.size,
           f.mime_type, f.media_sort_date, f.category_order, v_dest_drive_id,
           f.created_by, f.updated_by
      FROM storage.files f
      JOIN _copy_map      cm ON f.folder_id = cm.old_id
      JOIN _copy_file_map fm ON fm.old_id   = f.id
     WHERE NOT f.is_trashed;

    GET DIAGNOSTICS v_files = ROW_COUNT;

    -- Everything that follows a file on copy — blob references and dead
    -- properties — in one call, shared with the single-file copy path.
    --
    -- Both aggregates order by `old_id`, which is what makes the two arrays
    -- correspond positionally; `array_agg` without a matching ORDER BY would
    -- be free to pair a file with another file's satellites.
    IF v_files > 0 THEN
        PERFORM storage.copy_file_satellites(
            (SELECT array_agg(old_id ORDER BY old_id) FROM _copy_file_map),
            (SELECT array_agg(new_id ORDER BY old_id) FROM _copy_file_map)
        );
    END IF;

    -- Folder dead properties. Files are handled inside copy_file_satellites;
    -- folders have no other satellites, so this stays here.
    INSERT INTO storage.webdav_dead_properties
        (folder_id, namespace, local_name, value)
    SELECT cm.new_id, dp.namespace, dp.local_name, dp.value
      FROM storage.webdav_dead_properties dp
      JOIN _copy_map cm ON dp.folder_id = cm.old_id;

    RETURN QUERY SELECT v_new_root::text, v_folders, v_files;
END;
$$;


--
-- Name: FUNCTION copy_folder_tree(p_source_id uuid, p_target_parent_id uuid, p_dest_name text); Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON FUNCTION storage.copy_folder_tree(p_source_id uuid, p_target_parent_id uuid, p_dest_name text) IS 'Atomic recursive folder copy using ltree — O(depth) + 1 batch file copy + 1 batch ref_count update';


--
-- Name: decrement_blob_ref(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.decrement_blob_ref() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    -- Manifest-first, mirroring the increment side. We touch ONE
    -- counter and return — the manifest reap + chunk walk + hook
    -- firing lives in `dedup_gc` where Rust callbacks can run.
    IF EXISTS (
        SELECT 1 FROM storage.chunk_manifests
         WHERE file_hash = OLD.blob_hash
    ) THEN
        UPDATE storage.chunk_manifests
           SET ref_count = GREATEST(ref_count - 1, 0)
         WHERE file_hash = OLD.blob_hash;
    ELSE
        -- Legacy whole-file blob path: no manifest, blob is referenced
        -- directly by this file row. Preserves the original behaviour
        -- verbatim for the pre-CDC path.
        UPDATE storage.blobs
           SET ref_count   = GREATEST(ref_count - 1, 0),
               orphaned_at = CASE
                                WHEN GREATEST(ref_count - 1, 0) = 0
                                THEN now()
                                ELSE orphaned_at
                             END
         WHERE hash = OLD.blob_hash;
    END IF;

    RETURN OLD;
END;
$$;


--
-- Name: FUNCTION decrement_blob_ref(); Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON FUNCTION storage.decrement_blob_ref() IS 'Decrement the correct ref_count when a file is deleted. Manifest-aware (2026-10-17): dispatches to chunk_manifests.ref_count when the file''s blob_hash names a manifest, else to storage.blobs.ref_count for legacy whole-file blobs. Decrement-only: physical cleanup + Rust lifecycle hooks fire from dedup_gc, which can invoke callbacks a SQL trigger cannot.';


--
-- Name: drives_touch_updated_at(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.drives_touch_updated_at() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    NEW.updated_at := now();
    RETURN NEW;
END;
$$;


--
-- Name: enqueue_search_from_files_stmt(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.enqueue_search_from_files_stmt() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        INSERT INTO storage.search_index_dirty (file_id, op)
        SELECT id, 'upsert' FROM changed_rows WHERE NOT is_trashed;
    ELSE
        INSERT INTO storage.search_index_dirty (file_id, op)
        SELECT id, 'delete' FROM changed_rows;
    END IF;

    RETURN NULL;
END;
$$;


--
-- Name: enqueue_search_from_files_stmt_upd(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.enqueue_search_from_files_stmt_upd() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    INSERT INTO storage.search_index_dirty (file_id, op)
    SELECT n.id,
           CASE WHEN n.is_trashed THEN 'delete' ELSE 'upsert' END
      FROM old_rows o
      JOIN new_rows n USING (id)
     WHERE (o.name, o.blob_hash, o.is_trashed)
           IS DISTINCT FROM
           (n.name, n.blob_hash, n.is_trashed);

    RETURN NULL;
END;
$$;


--
-- Name: log_file_sync_changes_del(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.log_file_sync_changes_del() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    INSERT INTO storage.folder_sync_changes
        (collection_folder_id, member_type, member_id, member_href_name, change_kind)
    SELECT folder_id, 'file', id, name, 'deleted'
      FROM changed_rows
     WHERE folder_id IS NOT NULL;

    RETURN NULL;
END;
$$;


--
-- Name: log_file_sync_changes_ins(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.log_file_sync_changes_ins() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    INSERT INTO storage.folder_sync_changes
        (collection_folder_id, member_type, member_id, member_href_name, change_kind)
    SELECT folder_id, 'file', id, name, 'created'
      FROM changed_rows
     WHERE folder_id IS NOT NULL;

    RETURN NULL;
END;
$$;


--
-- Name: log_file_sync_changes_upd(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.log_file_sync_changes_upd() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    WITH changed AS (
        SELECT o.id,
               o.folder_id AS old_folder_id, n.folder_id AS new_folder_id,
               o.name AS old_name, n.name AS new_name,
               o.is_trashed AS old_trashed, n.is_trashed AS new_trashed
          FROM old_rows o
          JOIN new_rows n USING (id)
         WHERE (o.name, o.folder_id, o.blob_hash, o.size,
                o.mime_type, o.is_trashed, o.updated_at)
               IS DISTINCT FROM
               (n.name, n.folder_id, n.blob_hash, n.size,
                n.mime_type, n.is_trashed, n.updated_at)
    )
    INSERT INTO storage.folder_sync_changes
        (collection_folder_id, member_type, member_id, member_href_name, change_kind)
    SELECT old_folder_id, 'file', id, old_name, 'deleted'
      FROM changed
     WHERE old_folder_id IS NOT NULL
       AND (old_folder_id IS DISTINCT FROM new_folder_id OR old_name IS DISTINCT FROM new_name)
    UNION ALL
    SELECT new_folder_id, 'file', id, new_name, 'created'
      FROM changed
     WHERE new_folder_id IS NOT NULL
       AND (old_folder_id IS DISTINCT FROM new_folder_id OR old_name IS DISTINCT FROM new_name)
    UNION ALL
    SELECT new_folder_id, 'file', id, new_name, 'deleted'
      FROM changed
     WHERE new_folder_id IS NOT NULL
       AND old_folder_id IS NOT DISTINCT FROM new_folder_id
       AND old_name IS NOT DISTINCT FROM new_name
       AND old_trashed = FALSE AND new_trashed = TRUE
    UNION ALL
    SELECT new_folder_id, 'file', id, new_name, 'created'
      FROM changed
     WHERE new_folder_id IS NOT NULL
       AND old_folder_id IS NOT DISTINCT FROM new_folder_id
       AND old_name IS NOT DISTINCT FROM new_name
       AND old_trashed = TRUE AND new_trashed = FALSE
    UNION ALL
    SELECT new_folder_id, 'file', id, new_name, 'updated'
      FROM changed
     WHERE new_folder_id IS NOT NULL
       AND old_folder_id IS NOT DISTINCT FROM new_folder_id
       AND old_name IS NOT DISTINCT FROM new_name
       AND old_trashed = new_trashed;

    RETURN NULL;
END;
$$;


--
-- Name: log_folder_sync_changes_del(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.log_folder_sync_changes_del() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    INSERT INTO storage.folder_sync_changes
        (collection_folder_id, member_type, member_id, member_href_name, change_kind)
    SELECT parent_id, 'folder', id, name, 'deleted'
      FROM changed_rows
     WHERE parent_id IS NOT NULL;

    RETURN NULL;
END;
$$;


--
-- Name: log_folder_sync_changes_ins(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.log_folder_sync_changes_ins() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    INSERT INTO storage.folder_sync_changes
        (collection_folder_id, member_type, member_id, member_href_name, change_kind)
    SELECT parent_id, 'folder', id, name, 'created'
      FROM changed_rows
     WHERE parent_id IS NOT NULL;

    RETURN NULL;
END;
$$;


--
-- Name: log_folder_sync_changes_upd(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.log_folder_sync_changes_upd() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;

    WITH changed AS (
        SELECT o.id,
               o.parent_id AS old_parent_id, n.parent_id AS new_parent_id,
               o.name AS old_name, n.name AS new_name,
               o.is_trashed AS old_trashed, n.is_trashed AS new_trashed
          FROM old_rows o
          JOIN new_rows n USING (id)
         WHERE (o.name, o.parent_id, o.is_trashed, o.updated_at)
               IS DISTINCT FROM
               (n.name, n.parent_id, n.is_trashed, n.updated_at)
    )
    INSERT INTO storage.folder_sync_changes
        (collection_folder_id, member_type, member_id, member_href_name, change_kind)
    SELECT old_parent_id, 'folder', id, old_name, 'deleted'
      FROM changed
     WHERE old_parent_id IS NOT NULL
       AND (old_parent_id IS DISTINCT FROM new_parent_id OR old_name IS DISTINCT FROM new_name)
    UNION ALL
    SELECT new_parent_id, 'folder', id, new_name, 'created'
      FROM changed
     WHERE new_parent_id IS NOT NULL
       AND (old_parent_id IS DISTINCT FROM new_parent_id OR old_name IS DISTINCT FROM new_name)
    UNION ALL
    SELECT new_parent_id, 'folder', id, new_name, 'deleted'
      FROM changed
     WHERE new_parent_id IS NOT NULL
       AND old_parent_id IS NOT DISTINCT FROM new_parent_id
       AND old_name IS NOT DISTINCT FROM new_name
       AND old_trashed = FALSE AND new_trashed = TRUE
    UNION ALL
    SELECT new_parent_id, 'folder', id, new_name, 'created'
      FROM changed
     WHERE new_parent_id IS NOT NULL
       AND old_parent_id IS NOT DISTINCT FROM new_parent_id
       AND old_name IS NOT DISTINCT FROM new_name
       AND old_trashed = TRUE AND new_trashed = FALSE
    UNION ALL
    SELECT new_parent_id, 'folder', id, new_name, 'updated'
      FROM changed
     WHERE new_parent_id IS NOT NULL
       AND old_parent_id IS NOT DISTINCT FROM new_parent_id
       AND old_name IS NOT DISTINCT FROM new_name
       AND old_trashed = new_trashed;

    RETURN NULL;
END;
$$;


--
-- Name: sync_media_sort_date(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.sync_media_sort_date() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    UPDATE storage.files
       SET media_sort_date = COALESCE(NEW.created_at, content_modified_at)
     WHERE blob_hash = NEW.source_hash
       AND (mime_type LIKE 'image/%' OR mime_type LIKE 'video/%');
    RETURN NEW;
END;
$$;


--
-- Name: FUNCTION sync_media_sort_date(); Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON FUNCTION storage.sync_media_sort_date() IS 'Syncs storage.files.media_sort_date when content metadata is written. Fans out over every image/video file sharing that content. Falls back to content_modified_at (NOT upload time) so content with no claimed date sorts by when its bytes last changed. See docs/architecture/dates.md.';


--
-- Name: sync_media_sort_date_from_content(); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.sync_media_sort_date_from_content() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    NEW.media_sort_date := COALESCE(
        (SELECT m.created_at
           FROM storage.content_metadata m
          WHERE m.source_hash = NEW.blob_hash),
        NEW.content_modified_at
    );
    RETURN NEW;
END;
$$;


--
-- Name: FUNCTION sync_media_sort_date_from_content(); Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON FUNCTION storage.sync_media_sort_date_from_content() IS 'Recomputes media_sort_date when a file content mutation moves content_modified_at. BEFORE-trigger assignment to NEW, so it adds no statement and cannot re-enter the tree-etag/search statement triggers.';


--
-- Name: tree_etag_bump_or_enqueue(public.ltree[], uuid[], uuid[], boolean[]); Type: FUNCTION; Schema: storage; Owner: -
--

CREATE FUNCTION storage.tree_etag_bump_or_enqueue(p_lpath public.ltree[], p_folder_id uuid[], p_drive_id uuid[], p_immediate boolean[]) RETURNS void
    LANGUAGE plpgsql
    AS $$
DECLARE
    v_wanted bigint := 0;
    v_bumped bigint := 0;
BEGIN
    IF coalesce(cardinality(p_lpath), 0) = 0 THEN
        RETURN;
    END IF;

    IF true = ANY (p_immediate) THEN
        WITH targets AS (
            SELECT t.lpath, t.drive_id
              FROM unnest(p_lpath, p_drive_id, p_immediate)
                   AS t(lpath, drive_id, immediate)
             WHERE t.immediate
        ),
        wanted AS (
            -- Same victim walk as the flusher (tree_etag_flush_service.rs).
            SELECT f.id
              FROM storage.folders f
             WHERE EXISTS (
                 SELECT 1 FROM targets t
                  WHERE f.lpath @> t.lpath
                    AND (t.drive_id IS NULL OR f.drive_id = t.drive_id)
             )
        ),
        locked AS (
            SELECT f.id
              FROM storage.folders f
             WHERE f.id IN (SELECT id FROM wanted)
             ORDER BY f.id
               FOR NO KEY UPDATE OF f SKIP LOCKED
        ),
        bumped AS (
            UPDATE storage.folders f
               SET tree_modified_at =
                       GREATEST(NOW(), f.tree_modified_at + interval '1 second')
              FROM locked l
             WHERE f.id = l.id
            RETURNING f.id
        )
        SELECT (SELECT count(*) FROM wanted), (SELECT count(*) FROM bumped)
          INTO v_wanted, v_bumped;
    END IF;

    INSERT INTO storage.tree_etag_dirty (lpath, folder_id, drive_id)
    SELECT t.lpath, t.folder_id, t.drive_id
      FROM unnest(p_lpath, p_folder_id, p_drive_id, p_immediate)
           AS t(lpath, folder_id, drive_id, immediate)
     WHERE NOT t.immediate
        OR v_bumped < v_wanted;
END;
$$;


SET default_tablespace = '';

SET default_table_access_method = heap;

--
-- Name: content_metadata; Type: TABLE; Schema: audio; Owner: -
--

CREATE TABLE audio.content_metadata (
    source_hash character varying(64) NOT NULL,
    title text,
    artist text,
    album text,
    album_artist text,
    genre text,
    track_number integer,
    disc_number integer,
    year integer,
    duration_secs integer DEFAULT 0 NOT NULL,
    bitrate integer,
    sample_rate integer,
    channels smallint,
    format text,
    extracted_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
-- Name: TABLE content_metadata; Type: COMMENT; Schema: audio; Owner: -
--

COMMENT ON TABLE audio.content_metadata IS 'Audio tags (ID3, Vorbis) keyed by the BLAKE3 of the source content. Content-keyed on purpose: identical bytes share one extraction, so N copies of a song cost one parse and a copy costs nothing. Dependent reference — holds no ref_count and keeps no blob alive; reaped with its source.';


--
-- Name: COLUMN content_metadata.source_hash; Type: COMMENT; Schema: audio; Owner: -
--

COMMENT ON COLUMN audio.content_metadata.source_hash IS 'The Blob these tags were parsed from. No FK: a file hash may resolve to chunk_manifests.file_hash (CDC) or blobs.hash (legacy), so there is no single referent. Deleted when the source Blob is reaped.';


--
-- Name: COLUMN content_metadata.extracted_at; Type: COMMENT; Schema: audio; Owner: -
--

COMMENT ON COLUMN audio.content_metadata.extracted_at IS 'When WE first parsed these tags — row bookkeeping, not a property of the content. Deliberately not named created_at: docs/plan/normalize-file-dates.md reserves that name on content-keyed metadata for the content''s own claimed creation date.';


--
-- Name: playlist_items; Type: TABLE; Schema: audio; Owner: -
--

CREATE TABLE audio.playlist_items (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    playlist_id uuid NOT NULL,
    file_id uuid NOT NULL,
    "position" integer NOT NULL,
    added_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
-- Name: TABLE playlist_items; Type: COMMENT; Schema: audio; Owner: -
--

COMMENT ON TABLE audio.playlist_items IS 'Tracks belonging to playlists';


--
-- Name: playlists; Type: TABLE; Schema: audio; Owner: -
--

CREATE TABLE audio.playlists (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    name text NOT NULL,
    description text,
    owner_id uuid NOT NULL,
    cover_file_id uuid,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
-- Name: TABLE playlists; Type: COMMENT; Schema: audio; Owner: -
--

COMMENT ON TABLE audio.playlists IS 'User playlists for organizing music tracks';


--
-- Name: admin_settings; Type: TABLE; Schema: auth; Owner: -
--

CREATE TABLE auth.admin_settings (
    key character varying(255) NOT NULL,
    value text NOT NULL,
    category character varying(50) DEFAULT 'general'::character varying NOT NULL,
    is_secret boolean DEFAULT false NOT NULL,
    updated_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_by uuid
);


--
-- Name: TABLE admin_settings; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON TABLE auth.admin_settings IS 'Platform configuration settings managed via admin panel';


--
-- Name: app_passwords; Type: TABLE; Schema: auth; Owner: -
--

CREATE TABLE auth.app_passwords (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    label character varying(255) NOT NULL,
    password_hash text NOT NULL,
    prefix character varying(50) NOT NULL,
    scopes character varying(512) DEFAULT 'enoiko:files:rw,enoiko:calendar:rw,enoiko:contacts:rw,enoiko:sharing:ro'::character varying NOT NULL,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    last_used_at timestamp with time zone,
    expires_at timestamp with time zone,
    active boolean DEFAULT true NOT NULL,
    origin text DEFAULT 'unknown'::text NOT NULL,
    last_used_ip text,
    last_used_ua character varying(256),
    CONSTRAINT app_passwords_origin_known CHECK ((origin = ANY (ARRAY['user'::text, 'nextcloud'::text, 'unknown'::text])))
);


--
-- Name: TABLE app_passwords; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON TABLE auth.app_passwords IS 'Application-specific passwords for DAV clients using HTTP Basic Auth';


--
-- Name: COLUMN app_passwords.origin; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.app_passwords.origin IS 'How this credential was minted: user (REST, the owner asked for it) | nextcloud (Login Flow v2, a client paired) | unknown (a path that did not declare itself).';


--
-- Name: COLUMN app_passwords.last_used_ip; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.app_passwords.last_used_ip IS 'Source address at the last UNCACHED verification, via trusted_proxy::client_ip. A sample taken at most once per auth-cache TTL, not an access log.';


--
-- Name: COLUMN app_passwords.last_used_ua; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.app_passwords.last_used_ua IS 'User agent at the last UNCACHED verification, truncated to 256 chars. Client-controlled; untrusted text. This is what distinguishes five identically labelled NextCloud rows.';


--
-- Name: cleanup_queue; Type: TABLE; Schema: auth; Owner: -
--

CREATE TABLE auth.cleanup_queue (
    user_id uuid NOT NULL,
    enqueued_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: TABLE cleanup_queue; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON TABLE auth.cleanup_queue IS 'Per-user queue for favorites/recent-item cleanup after grant loss. Fed by a trigger on storage.role_grants DELETE, drained by the FavoritesRecentCleanupJob. PK on user_id gives natural dedup.';


--
-- Name: device_codes; Type: TABLE; Schema: auth; Owner: -
--

CREATE TABLE auth.device_codes (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    device_code character varying(128) NOT NULL,
    user_code character varying(16) NOT NULL,
    client_name character varying(255) DEFAULT 'Unknown Client'::character varying NOT NULL,
    scopes character varying(512) DEFAULT 'enoiko:files:rw,enoiko:calendar:rw,enoiko:contacts:rw,enoiko:sharing:ro'::character varying NOT NULL,
    status auth.device_code_status DEFAULT 'pending'::auth.device_code_status NOT NULL,
    user_id uuid,
    access_token text,
    refresh_token text,
    verification_uri text NOT NULL,
    verification_uri_complete text,
    expires_at timestamp with time zone NOT NULL,
    poll_interval_secs integer DEFAULT 5 NOT NULL,
    last_poll_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    authorized_at timestamp with time zone
);


--
-- Name: TABLE device_codes; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON TABLE auth.device_codes IS 'OAuth 2.0 Device Authorization Grant (RFC 8628) codes for DAV client authentication';


--
-- Name: magic_link_tokens; Type: TABLE; Schema: auth; Owner: -
--

CREATE TABLE auth.magic_link_tokens (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    token text NOT NULL,
    user_id uuid NOT NULL,
    status auth.magic_link_status DEFAULT 'pending'::auth.magic_link_status NOT NULL,
    issued_at timestamp with time zone DEFAULT now() NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    used_at timestamp with time zone,
    resource_type text,
    resource_id uuid,
    request_challenge text,
    pending_flow text,
    CONSTRAINT magic_link_tokens_one_destination CHECK (((pending_flow IS NULL) OR (resource_type IS NULL))),
    CONSTRAINT magic_link_tokens_resource_pair CHECK (((resource_type IS NULL) = (resource_id IS NULL))),
    CONSTRAINT magic_link_tokens_resource_type_check CHECK (((resource_type IS NULL) OR (resource_type = ANY (ARRAY['file'::text, 'folder'::text]))))
);


--
-- Name: TABLE magic_link_tokens; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON TABLE auth.magic_link_tokens IS 'One-shot opaque tokens for magic-link authentication (invitation + login-via-email flows). See migration file for the lifecycle and security model.';


--
-- Name: COLUMN magic_link_tokens.token; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.magic_link_tokens.token IS 'URL-safe base64 of 32 random bytes (≈43 chars). Stored plaintext — the URL it sits in is the credential; column-level hashing would not change the threat model.';


--
-- Name: COLUMN magic_link_tokens.request_challenge; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.magic_link_tokens.request_challenge IS 'Random per-request value mirrored into the oxicloud_magic_request
     cookie on the originating browser. NULL for invitation tokens
     (cross-device by design); non-NULL for login-via-email tokens
     (browser-bound). Compared on redemption to bind the magic-link to
     the device that requested it.';


--
-- Name: COLUMN magic_link_tokens.pending_flow; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.magic_link_tokens.pending_flow IS 'Pending-flow token to resume after redemption (NextCloud pairing today). NULL for an ordinary sign-in link. Set at send time, never from a request parameter, so a crafted redemption cannot aim at someone else''s flow.';


--
-- Name: sessions; Type: TABLE; Schema: auth; Owner: -
--

CREATE TABLE auth.sessions (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    refresh_token text NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    created_ip text,
    user_agent text,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    revoked boolean DEFAULT false NOT NULL,
    family_id uuid NOT NULL,
    oidc_id_token text,
    oidc_sid text,
    dpop_jkt character varying(64),
    origin text DEFAULT 'unknown'::text NOT NULL,
    last_seen_at timestamp with time zone DEFAULT now() NOT NULL,
    revoked_at timestamp with time zone,
    last_seen_ip text,
    CONSTRAINT sessions_origin_known CHECK ((origin = ANY (ARRAY['password'::text, 'opaque'::text, 'magic_link'::text, 'oidc'::text, 'device'::text, 'unknown'::text])))
);


--
-- Name: TABLE sessions; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON TABLE auth.sessions IS 'Stores user session information for refresh tokens';


--
-- Name: COLUMN sessions.created_ip; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.sessions.created_ip IS 'IP the session was CREATED from — the login IP, or for origin=device the approver''s browser IP (the device never reaches that endpoint). Stamped once, never updated.';


--
-- Name: COLUMN sessions.oidc_id_token; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.sessions.oidc_id_token IS 'ID token from the OIDC login exchange, used as id_token_hint for RP-initiated logout. NULL for non-OIDC sessions.';


--
-- Name: COLUMN sessions.oidc_sid; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.sessions.oidc_sid IS 'OIDC session identifier (sid claim) from the id_token. Used by the backchannel-logout endpoint to revoke a single device.';


--
-- Name: COLUMN sessions.dpop_jkt; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.sessions.dpop_jkt IS 'DPoP JWK thumbprint (RFC 7638) binding this session to a browser-held keypair. NULL for app-password / legacy / unbound sessions.';


--
-- Name: COLUMN sessions.origin; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.sessions.origin IS 'How this session was minted: password | opaque | magic_link | oidc | device | unknown. Set at INSERT time by the login handler; carried over on refresh.';


--
-- Name: COLUMN sessions.revoked_at; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.sessions.revoked_at IS 'When this session was revoked; NULL if it never was (or predates the column). Read as a bounded set of session ids on the cached UserFlags row, so a revoked access token is refused per request without a query.';


--
-- Name: COLUMN sessions.last_seen_ip; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.sessions.last_seen_ip IS 'IP the session was last USED from, written by LastSeenTracker on its batched flush. Accurate to within the flush interval, not instantaneous. NULL until the session makes a request. A mismatch against created_ip is a credential-theft signal.';


--
-- Name: subject_group_members; Type: TABLE; Schema: auth; Owner: -
--

CREATE TABLE auth.subject_group_members (
    group_id uuid NOT NULL,
    member_user_id uuid,
    member_group_id uuid,
    added_at timestamp with time zone DEFAULT now() NOT NULL,
    added_by uuid,
    CONSTRAINT subject_group_members_no_self CHECK (((member_group_id IS NULL) OR (member_group_id <> group_id))),
    CONSTRAINT subject_group_members_xor CHECK (((((member_user_id IS NOT NULL))::integer + ((member_group_id IS NOT NULL))::integer) = 1))
);


--
-- Name: COLUMN subject_group_members.added_by; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.subject_group_members.added_by IS 'User who added the membership; NULL when that user has been deleted.';


--
-- Name: subject_groups; Type: TABLE; Schema: auth; Owner: -
--

CREATE TABLE auth.subject_groups (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    name public.citext NOT NULL,
    description text,
    is_virtual boolean DEFAULT false NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT subject_groups_name_rfc5321 CHECK ((name OPERATOR(public.~) '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$'::public.citext))
);


--
-- Name: user_favorites; Type: TABLE; Schema: auth; Owner: -
--

CREATE TABLE auth.user_favorites (
    id integer NOT NULL,
    user_id uuid NOT NULL,
    item_id text NOT NULL,
    item_type text NOT NULL,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
-- Name: TABLE user_favorites; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON TABLE auth.user_favorites IS 'Stores user favorite files and folders for cross-device synchronization';


--
-- Name: user_favorites_id_seq; Type: SEQUENCE; Schema: auth; Owner: -
--

CREATE SEQUENCE auth.user_favorites_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
-- Name: user_favorites_id_seq; Type: SEQUENCE OWNED BY; Schema: auth; Owner: -
--

ALTER SEQUENCE auth.user_favorites_id_seq OWNED BY auth.user_favorites.id;


--
-- Name: user_files; Type: TABLE; Schema: auth; Owner: -
--

CREATE TABLE auth.user_files (
    id integer NOT NULL,
    user_id uuid NOT NULL,
    file_path text NOT NULL,
    file_id text NOT NULL,
    size_bytes bigint DEFAULT 0 NOT NULL,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
-- Name: TABLE user_files; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON TABLE auth.user_files IS 'Tracks file ownership and storage utilization by users';


--
-- Name: user_files_id_seq; Type: SEQUENCE; Schema: auth; Owner: -
--

CREATE SEQUENCE auth.user_files_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
-- Name: user_files_id_seq; Type: SEQUENCE OWNED BY; Schema: auth; Owner: -
--

ALTER SEQUENCE auth.user_files_id_seq OWNED BY auth.user_files.id;


--
-- Name: user_recent_files; Type: TABLE; Schema: auth; Owner: -
--

CREATE TABLE auth.user_recent_files (
    id integer NOT NULL,
    user_id uuid NOT NULL,
    item_id text NOT NULL,
    item_type text NOT NULL,
    accessed_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
-- Name: TABLE user_recent_files; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON TABLE auth.user_recent_files IS 'Stores recently accessed files and folders for cross-device synchronization';


--
-- Name: user_recent_files_id_seq; Type: SEQUENCE; Schema: auth; Owner: -
--

CREATE SEQUENCE auth.user_recent_files_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
-- Name: user_recent_files_id_seq; Type: SEQUENCE OWNED BY; Schema: auth; Owner: -
--

ALTER SEQUENCE auth.user_recent_files_id_seq OWNED BY auth.user_recent_files.id;


--
-- Name: users; Type: TABLE; Schema: auth; Owner: -
--

CREATE TABLE auth.users (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    username text,
    email text NOT NULL,
    password_hash text,
    role auth.userrole NOT NULL,
    storage_quota_bytes bigint DEFAULT '10737418240'::bigint NOT NULL,
    storage_used_bytes bigint DEFAULT 0 NOT NULL,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    last_login_at timestamp with time zone,
    active boolean DEFAULT true NOT NULL,
    federation_issuer character varying(255),
    federation_subject character varying(255),
    image text,
    is_external boolean DEFAULT false NOT NULL,
    given_name text,
    family_name text,
    email_verified_at timestamp with time zone,
    preferred_locale text,
    notify_on_share boolean DEFAULT true NOT NULL,
    ui_preferences jsonb DEFAULT '{}'::jsonb NOT NULL,
    opaque_envelope bytea,
    opaque_ciphersuite_version smallint,
    opaque_registered_at timestamp with time zone,
    opaque_migrated_at timestamp with time zone,
    force_password_change_at_next_login boolean DEFAULT false NOT NULL,
    opaque_ksf_memory_kib integer,
    opaque_ksf_iterations integer,
    opaque_ksf_parallelism integer,
    federation_kind text,
    identity_lookup_email text GENERATED ALWAYS AS (lower(((split_part(split_part(email, '@'::text, 1), '+'::text, 1) || '@'::text) || split_part(email, '@'::text, 2)))) STORED,
    sessions_valid_from timestamp with time zone,
    image_source text DEFAULT 'user'::text NOT NULL,
    last_seen_at timestamp with time zone,
    last_seen_ip text,
    sso_pending boolean DEFAULT false NOT NULL,
    CONSTRAINT users_external_no_storage CHECK (((NOT is_external) OR (storage_used_bytes = 0))),
    CONSTRAINT users_external_not_privileged CHECK ((NOT (is_external AND (role <> 'user'::auth.userrole)))),
    CONSTRAINT users_federation_kind_check CHECK ((federation_kind = ANY (ARRAY['magic_link'::text, 'ocm'::text, 'oidc'::text]))),
    CONSTRAINT users_image_source_check CHECK ((image_source = ANY (ARRAY['user'::text, 'idp'::text]))),
    CONSTRAINT users_preferred_locale_check CHECK (((preferred_locale IS NULL) OR (preferred_locale ~ '^[a-zA-Z]{2,3}(-[a-zA-Z0-9]{2,8})*$'::text))),
    CONSTRAINT users_ui_preferences_is_object CHECK ((jsonb_typeof(ui_preferences) = 'object'::text)),
    CONSTRAINT users_ui_preferences_size_cap CHECK ((pg_column_size(ui_preferences) <= 16384)),
    CONSTRAINT users_username_shape_v2 CHECK (((username IS NULL) OR ((username !~ '@'::text) AND ((char_length(username) >= 2) AND (char_length(username) <= 64)))))
);


--
-- Name: TABLE users; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON TABLE auth.users IS 'Stores user account information';


--
-- Name: COLUMN users.username; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.username IS 'Optional handle (2-64 chars, no `@`). NULL for external users and for users who haven''t claimed one yet. UNIQUE allows multiple NULLs by default.';


--
-- Name: COLUMN users.password_hash; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.password_hash IS 'Argon2 password hash. NULL when the user has no password (externals, OIDC-only users, or post-PR-18 email-only signups awaiting their welcome magic-link).';


--
-- Name: COLUMN users.federation_issuer; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.federation_issuer IS 'Authority that mints the subject id. OIDC: iss URL. OCM: peer domain. Magic-link: NULL. NOTE: legacy rows may still hold the OXICLOUD_OIDC_PROVIDER_NAME display label; Phase B of the federation-identity rename backfills these to real issuer URLs.';


--
-- Name: COLUMN users.federation_subject; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.federation_subject IS 'Stable identifier for this user within the federation_issuer. OIDC: sub claim (stable per RFC 7519 §4.1.2). OCM: federated address (protocol has no separate stable id in 1.1). Magic-link: NULL.';


--
-- Name: COLUMN users.is_external; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.is_external IS 'TRUE for grant-only external recipients (magic-link, OIDC-only, OCM federated). FALSE for storage-owning internal users. Set at creation; can be flipped to FALSE by admin to convert external → internal (next login provisions the home folder via HomeFolderLifecycleHook).';


--
-- Name: COLUMN users.given_name; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.given_name IS 'Optional first/given name. Populated from OIDC standard claim `given_name` at JIT provisioning; settable via profile-edit endpoint. NULL until explicitly set.';


--
-- Name: COLUMN users.family_name; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.family_name IS 'Optional last/family name. Populated from OIDC standard claim `family_name` at JIT provisioning; settable via profile-edit endpoint. NULL until explicitly set.';


--
-- Name: COLUMN users.email_verified_at; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.email_verified_at IS 'When the user demonstrated control of their email address.
     NULL = unverified. Set on successful magic-link redemption OR
     OIDC JIT with email_verified=true claim. Idempotent — the first
     verification timestamp is preserved. PR 23 ships the signal;
     future policy PRs gate features on it.';


--
-- Name: COLUMN users.preferred_locale; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.preferred_locale IS 'User-preferred locale for server-rendered surfaces (emails, future
     auth pages). IETF BCP-47 shape: primary tag + optional subtags.
     NULL = no preference; resolves to OXICLOUD_DEFAULT_LOCALE.
     Set by: UI language switcher (PATCH /api/auth/me/profile),
     OIDC JIT provisioning (one-shot, never re-applied on subsequent
     logins — UI choice is canonical), inheritance from inviter at
     external-user creation. Application enforces registry membership;
     schema only constrains the textual shape.';


--
-- Name: COLUMN users.notify_on_share; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.notify_on_share IS 'Per-user opt-out for share-notification emails. TRUE (default) =
     receive an email when someone grants access to a resource;
     FALSE = grant still created, but no mail is sent
     (RecipientNotificationService returns NotApplicable). The
     operator-level kill switch OXICLOUD_NOTIFY_INTERNAL_USERS_ON_SHARE
     is a separate, broader knob; this column is the per-user fine
     grain. Magic-link first-invitations to externals bypass the
     check — see the column comment for the rationale.';


--
-- Name: COLUMN users.opaque_envelope; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.opaque_envelope IS 'OPAQUE (RFC 9807) RegistrationUpload blob. Server-opaque; the passphrase
     is required client-side to complete the login handshake. NULL = user has
     no OPAQUE registration (Phase 0 default, or account pre-dates the
     silent-migration rollout in Phase 2). E2EE identity pubkeys live in a
     separate table added in the E2EE phase — this blob is auth-scoped only.';


--
-- Name: COLUMN users.opaque_ciphersuite_version; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.opaque_ciphersuite_version IS 'Version of the OPAQUE ciphersuite this envelope was minted under. Bound
     at registration time; changing the server-side ciphersuite invalidates
     every envelope minted before the flip. Current bind is v1 =
     Ristretto255-SHA512-3DH with Argon2id KSF.';


--
-- Name: COLUMN users.opaque_registered_at; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.opaque_registered_at IS 'When this account first minted an OPAQUE envelope. Presence means "the
     endpoints are usable for this user." Distinct from opaque_migrated_at:
     you can be registered but still fall back to legacy password auth during
     the dual-mode window (Phase 2).';


--
-- Name: COLUMN users.opaque_migrated_at; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.opaque_migrated_at IS 'When this account first completed a successful OPAQUE login. Presence
     means the legacy POST /api/auth/login endpoint is refused for this user
     (Phase 3+). Once set, the admin-reset flow that goes back through legacy
     also nulls this column to re-open the fallback path.';


--
-- Name: COLUMN users.force_password_change_at_next_login; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.force_password_change_at_next_login IS 'When TRUE, the next successful login (legacy or OPAQUE) redirects the
     user to the change-password flow before any other action. Set by the
     admin-reset endpoint so admin-picked passwords are always temporary;
     cleared by change_password on success.';


--
-- Name: COLUMN users.opaque_ksf_memory_kib; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.opaque_ksf_memory_kib IS 'Argon2id memory cost (KiB) the CLIENT used at OPAQUE register time.
     Baked in per-envelope so future changes to OXICLOUD_AUTH_OPAQUE_KSF_*
     do not invalidate existing envelopes — the /login/lookup endpoint
     returns this value alongside hasOpaque=true, and the client uses it
     on the login handshake. NULL for envelopes minted before per-envelope
     storage landed; those envelopes still work as long as the server''s
     current /params matches what they were registered under.';


--
-- Name: COLUMN users.opaque_ksf_iterations; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.opaque_ksf_iterations IS 'Argon2id iteration count the CLIENT used at OPAQUE register time.
     See opaque_ksf_memory_kib for the per-envelope-storage rationale.';


--
-- Name: COLUMN users.opaque_ksf_parallelism; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.opaque_ksf_parallelism IS 'Argon2id parallelism (lanes) the CLIENT used at OPAQUE register time.
     See opaque_ksf_memory_kib for the per-envelope-storage rationale.';


--
-- Name: COLUMN users.federation_kind; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.federation_kind IS 'Trust chain that owns this identity: oidc | ocm | magic_link. NULL for pure local users. See docs/plan/ocm.md and docs/plan/federated-login.md.';


--
-- Name: COLUMN users.sessions_valid_from; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.sessions_valid_from IS 'Tokens issued before this instant are rejected. NULL = nothing revoked. Set by revoke-all, password change and deactivation; compared against the JWT iat using the cached UserFlags row, so it adds no per-request query.';


--
-- Name: COLUMN users.last_seen_at; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.last_seen_at IS 'Last observed request from this user, from any session. Written by LastSeenTracker''s batched flush (app clock, ~30 s granularity), NOT by the login path — compare with last_login_at only knowing that one is a DB clock and this is not.';


--
-- Name: COLUMN users.last_seen_ip; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON COLUMN auth.users.last_seen_ip IS 'Address of that last observed request. TEXT to match auth.sessions.last_seen_ip.';


--
-- Name: CONSTRAINT users_external_not_privileged ON users; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON CONSTRAINT users_external_not_privileged ON auth.users IS 'Federated identities may hold only the unprivileged role. Written as "not user" rather than "not admin" so it covers roles added later without being revisited; see UserRole::is_privileged().';


--
-- Name: calendar_events; Type: TABLE; Schema: caldav; Owner: -
--

CREATE TABLE caldav.calendar_events (
    id uuid NOT NULL,
    calendar_id uuid NOT NULL,
    summary text NOT NULL,
    description text,
    location text,
    start_time timestamp with time zone NOT NULL,
    end_time timestamp with time zone NOT NULL,
    all_day boolean DEFAULT false NOT NULL,
    rrule text,
    ical_uid character varying(255) NOT NULL,
    ical_data text,
    etag character varying(64),
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    recurrence_id timestamp with time zone
);


--
-- Name: TABLE calendar_events; Type: COMMENT; Schema: caldav; Owner: -
--

COMMENT ON TABLE caldav.calendar_events IS 'Calendar events (VEVENT) stored with iCal data';


--
-- Name: COLUMN calendar_events.recurrence_id; Type: COMMENT; Schema: caldav; Owner: -
--

COMMENT ON COLUMN caldav.calendar_events.recurrence_id IS 'RFC 5545 §3.8.4.4 RECURRENCE-ID. NULL on the master, non-NULL on per-instance exception overrides. Keyed with (calendar_id, ical_uid) via the two partial unique indexes below.';


--
-- Name: calendar_properties; Type: TABLE; Schema: caldav; Owner: -
--

CREATE TABLE caldav.calendar_properties (
    id integer NOT NULL,
    calendar_id uuid NOT NULL,
    property_name text NOT NULL,
    property_value text NOT NULL
);


--
-- Name: TABLE calendar_properties; Type: COMMENT; Schema: caldav; Owner: -
--

COMMENT ON TABLE caldav.calendar_properties IS 'Custom WebDAV properties on calendars';


--
-- Name: calendar_properties_id_seq; Type: SEQUENCE; Schema: caldav; Owner: -
--

CREATE SEQUENCE caldav.calendar_properties_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
-- Name: calendar_properties_id_seq; Type: SEQUENCE OWNED BY; Schema: caldav; Owner: -
--

ALTER SEQUENCE caldav.calendar_properties_id_seq OWNED BY caldav.calendar_properties.id;


--
-- Name: calendar_sync_changes; Type: TABLE; Schema: caldav; Owner: -
--

CREATE TABLE caldav.calendar_sync_changes (
    seq bigint NOT NULL,
    collection_calendar_id uuid NOT NULL,
    member_id uuid NOT NULL,
    member_ical_uid text NOT NULL,
    change_kind text NOT NULL,
    changed_at timestamp with time zone DEFAULT now() NOT NULL,
    xid bigint DEFAULT ((pg_current_xact_id())::text)::bigint NOT NULL,
    CONSTRAINT calendar_sync_changes_change_kind_check CHECK ((change_kind = ANY (ARRAY['created'::text, 'updated'::text, 'deleted'::text])))
);


--
-- Name: calendar_sync_changes_seq_seq; Type: SEQUENCE; Schema: caldav; Owner: -
--

ALTER TABLE caldav.calendar_sync_changes ALTER COLUMN seq ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME caldav.calendar_sync_changes_seq_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: calendar_sync_watermark; Type: TABLE; Schema: caldav; Owner: -
--

CREATE TABLE caldav.calendar_sync_watermark (
    collection_calendar_id uuid NOT NULL,
    low_water_seq bigint DEFAULT 0 NOT NULL,
    low_water_xid bigint,
    purged_by_xid bigint
);


--
-- Name: calendar_todos; Type: TABLE; Schema: caldav; Owner: -
--

CREATE TABLE caldav.calendar_todos (
    id uuid NOT NULL,
    calendar_id uuid NOT NULL,
    summary text,
    description text,
    location text,
    status character varying(32),
    percent_complete smallint,
    priority smallint,
    start_time timestamp with time zone,
    due_time timestamp with time zone,
    completed_at timestamp with time zone,
    all_day boolean DEFAULT false NOT NULL,
    rrule text,
    ical_uid character varying(255) NOT NULL,
    ical_data text,
    recurrence_id timestamp with time zone,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    CONSTRAINT calendar_todos_percent_complete_range CHECK (((percent_complete IS NULL) OR ((percent_complete >= 0) AND (percent_complete <= 100)))),
    CONSTRAINT calendar_todos_priority_range CHECK (((priority IS NULL) OR ((priority >= 0) AND (priority <= 9))))
);


--
-- Name: TABLE calendar_todos; Type: COMMENT; Schema: caldav; Owner: -
--

COMMENT ON TABLE caldav.calendar_todos IS 'CalDAV VTODO (task) components (#754). ical_data is authoritative and served verbatim; columns are the server-side filter index only.';


--
-- Name: calendars; Type: TABLE; Schema: caldav; Owner: -
--

CREATE TABLE caldav.calendars (
    id uuid NOT NULL,
    name text NOT NULL,
    owner_id uuid NOT NULL,
    description text,
    color character varying(9),
    ctag character varying(64) DEFAULT '0'::character varying NOT NULL,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
-- Name: TABLE calendars; Type: COMMENT; Schema: caldav; Owner: -
--

COMMENT ON TABLE caldav.calendars IS 'CalDAV calendars for each user';


--
-- Name: address_books; Type: TABLE; Schema: carddav; Owner: -
--

CREATE TABLE carddav.address_books (
    id uuid NOT NULL,
    name text NOT NULL,
    owner_id uuid NOT NULL,
    description text,
    color character varying(9),
    ctag character varying(64) DEFAULT '0'::character varying NOT NULL,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
-- Name: TABLE address_books; Type: COMMENT; Schema: carddav; Owner: -
--

COMMENT ON TABLE carddav.address_books IS 'CardDAV address books for each user';


--
-- Name: contact_groups; Type: TABLE; Schema: carddav; Owner: -
--

CREATE TABLE carddav.contact_groups (
    id uuid NOT NULL,
    address_book_id uuid NOT NULL,
    name text NOT NULL,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
-- Name: TABLE contact_groups; Type: COMMENT; Schema: carddav; Owner: -
--

COMMENT ON TABLE carddav.contact_groups IS 'Contact groups within address books';


--
-- Name: contact_sync_changes; Type: TABLE; Schema: carddav; Owner: -
--

CREATE TABLE carddav.contact_sync_changes (
    seq bigint NOT NULL,
    collection_address_book_id uuid NOT NULL,
    member_id uuid NOT NULL,
    member_uid text NOT NULL,
    change_kind text NOT NULL,
    changed_at timestamp with time zone DEFAULT now() NOT NULL,
    xid bigint DEFAULT ((pg_current_xact_id())::text)::bigint NOT NULL,
    CONSTRAINT contact_sync_changes_change_kind_check CHECK ((change_kind = ANY (ARRAY['created'::text, 'updated'::text, 'deleted'::text])))
);


--
-- Name: contact_sync_changes_seq_seq; Type: SEQUENCE; Schema: carddav; Owner: -
--

ALTER TABLE carddav.contact_sync_changes ALTER COLUMN seq ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME carddav.contact_sync_changes_seq_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: contact_sync_watermark; Type: TABLE; Schema: carddav; Owner: -
--

CREATE TABLE carddav.contact_sync_watermark (
    collection_address_book_id uuid NOT NULL,
    low_water_seq bigint DEFAULT 0 NOT NULL,
    low_water_xid bigint,
    purged_by_xid bigint
);


--
-- Name: contacts; Type: TABLE; Schema: carddav; Owner: -
--

CREATE TABLE carddav.contacts (
    id uuid NOT NULL,
    address_book_id uuid NOT NULL,
    uid character varying(255) NOT NULL,
    full_name text,
    first_name text,
    last_name text,
    nickname text,
    organization text,
    title text,
    notes text,
    photo_url text,
    birthday date,
    anniversary date,
    email jsonb DEFAULT '[]'::jsonb NOT NULL,
    phone jsonb DEFAULT '[]'::jsonb NOT NULL,
    address jsonb DEFAULT '[]'::jsonb NOT NULL,
    vcard text,
    etag character varying(64) NOT NULL,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
-- Name: TABLE contacts; Type: COMMENT; Schema: carddav; Owner: -
--

COMMENT ON TABLE carddav.contacts IS 'Contacts stored with vCard data for round-trip fidelity';


--
-- Name: group_memberships; Type: TABLE; Schema: carddav; Owner: -
--

CREATE TABLE carddav.group_memberships (
    id integer NOT NULL,
    group_id uuid NOT NULL,
    contact_id uuid NOT NULL,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
-- Name: TABLE group_memberships; Type: COMMENT; Schema: carddav; Owner: -
--

COMMENT ON TABLE carddav.group_memberships IS 'Many-to-many relationship between contacts and groups';


--
-- Name: group_memberships_id_seq; Type: SEQUENCE; Schema: carddav; Owner: -
--

CREATE SEQUENCE carddav.group_memberships_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
-- Name: group_memberships_id_seq; Type: SEQUENCE OWNED BY; Schema: carddav; Owner: -
--

ALTER SEQUENCE carddav.group_memberships_id_seq OWNED BY carddav.group_memberships.id;


--
-- Name: doc_sessions; Type: TABLE; Schema: collab; Owner: -
--

CREATE TABLE collab.doc_sessions (
    file_id uuid NOT NULL,
    state bytea NOT NULL,
    state_vector bytea NOT NULL,
    updates_since_snapshot integer DEFAULT 0 NOT NULL,
    last_flushed_content_hash text,
    last_flushed_at timestamp with time zone,
    last_activity_at timestamp with time zone DEFAULT now() NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: TABLE doc_sessions; Type: COMMENT; Schema: collab; Owner: -
--

COMMENT ON TABLE collab.doc_sessions IS 'CRDT state for collaborative markdown / text editing sessions. See docs/plan/markdown-collab.md § Data model.';


--
-- Name: COLUMN doc_sessions.state; Type: COMMENT; Schema: collab; Owner: -
--

COMMENT ON COLUMN collab.doc_sessions.state IS 'Serialised yrs::Doc snapshot; opaque bytes on the DB side. Regenerated on compaction.';


--
-- Name: COLUMN doc_sessions.state_vector; Type: COMMENT; Schema: collab; Owner: -
--

COMMENT ON COLUMN collab.doc_sessions.state_vector IS 'Yjs state vector for cheap sync-step-1 replies. Cached alongside state so reconnect probes skip re-parsing the doc.';


--
-- Name: COLUMN doc_sessions.updates_since_snapshot; Type: COMMENT; Schema: collab; Owner: -
--

COMMENT ON COLUMN collab.doc_sessions.updates_since_snapshot IS 'Non-compacted updates layered on top of state. Service compacts (re-serialises as one snapshot) when this passes CollabLimits::snapshot_after_updates.';


--
-- Name: COLUMN doc_sessions.last_flushed_content_hash; Type: COMMENT; Schema: collab; Owner: -
--

COMMENT ON COLUMN collab.doc_sessions.last_flushed_content_hash IS 'Content hash of the last successful flush-to-blob write. NULL until the first flush. Used to short-circuit no-op flushes.';


--
-- Name: faces; Type: TABLE; Schema: faces; Owner: -
--

CREATE TABLE faces.faces (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    file_id uuid NOT NULL,
    user_id uuid NOT NULL,
    person_id uuid,
    bbox real[] NOT NULL,
    det_score real NOT NULL,
    quality real,
    embedding bytea NOT NULL,
    blob_hash character varying(64),
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: persons; Type: TABLE; Schema: faces; Owner: -
--

CREATE TABLE faces.persons (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    display_name text,
    cover_face_id uuid,
    is_hidden boolean DEFAULT false NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: recoverable_runs; Type: TABLE; Schema: jobs; Owner: -
--

CREATE TABLE jobs.recoverable_runs (
    id uuid NOT NULL,
    job_name text NOT NULL,
    status text NOT NULL,
    started_at timestamp with time zone NOT NULL,
    last_progress_at timestamp with time zone NOT NULL,
    completed_at timestamp with time zone,
    cursor bytea,
    stats jsonb DEFAULT '{}'::jsonb NOT NULL,
    params jsonb DEFAULT '{}'::jsonb NOT NULL,
    error_message text,
    error_reason text
);


--
-- Name: COLUMN recoverable_runs.error_message; Type: COMMENT; Schema: jobs; Owner: -
--

COMMENT ON COLUMN jobs.recoverable_runs.error_message IS 'Human-readable detail for why the run stopped: context plus the full error chain. Prose, free to be reworded; match on error_reason instead.';


--
-- Name: COLUMN recoverable_runs.error_reason; Type: COMMENT; Schema: jobs; Owner: -
--

COMMENT ON COLUMN jobs.recoverable_runs.error_reason IS 'Stable machine-readable key for why the run stopped (backend_unavailable, backend_timeout, job_failed, server_restart). NULL on an operator pause and on any run that completed normally. Fixed vocabulary — log filters, mailbox rules and alert de-duplication match on it, so values are never reworded.';


--
-- Name: run_findings; Type: TABLE; Schema: jobs; Owner: -
--

CREATE TABLE jobs.run_findings (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    run_id uuid NOT NULL,
    kind text NOT NULL,
    severity text NOT NULL,
    resource_id uuid,
    detail jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: TABLE run_findings; Type: COMMENT; Schema: jobs; Owner: -
--

COMMENT ON TABLE jobs.run_findings IS 'Structured per-finding records emitted by recoverable jobs. Replaces the transitional `tracing::warn!(event=consistency_finding)` calls in the consistency tenants — see docs/plan/job-registry.md Part 2.';


--
-- Name: notifications; Type: TABLE; Schema: notif; Owner: -
--

CREATE TABLE notif.notifications (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    kind text NOT NULL,
    payload jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    read_at timestamp with time zone
);


--
-- Name: _sqlx_migrations; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public._sqlx_migrations (
    version bigint NOT NULL,
    description text NOT NULL,
    installed_on timestamp with time zone DEFAULT now() NOT NULL,
    success boolean NOT NULL,
    checksum bytea NOT NULL,
    execution_time bigint NOT NULL
);


--
-- Name: blob_extracted_text; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.blob_extracted_text (
    blob_hash character varying(64) NOT NULL,
    text text,
    status text NOT NULL,
    extractor text NOT NULL,
    extracted_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT blob_extracted_text_status_check CHECK ((status = ANY (ARRAY['ok'::text, 'empty'::text, 'failed'::text, 'too_large'::text])))
);


--
-- Name: blobs; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.blobs (
    hash character varying(64) NOT NULL,
    size bigint NOT NULL,
    ref_count integer DEFAULT 1 NOT NULL,
    content_type text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    orphaned_at timestamp with time zone,
    stored_bytes bigint,
    CONSTRAINT blobs_ref_count_check CHECK ((ref_count >= 0))
);


--
-- Name: TABLE blobs; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON TABLE storage.blobs IS 'Content-addressable blob dedup index — one row per unique SHA-256 hash';


--
-- Name: COLUMN blobs.orphaned_at; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.blobs.orphaned_at IS 'When ref_count last reached 0; GC waits a grace period past this before deleting (NULL = referenced or pre-migration)';


--
-- Name: COLUMN blobs.stored_bytes; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.blobs.stored_bytes IS 'On-backend byte count (header + nonce + ciphertext + tag; compression ratio once it ships). NULL = not measured, never zero — treat SUM() as a lower bound. `size` stays logical/plaintext.';


--
-- Name: chunk_manifests; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.chunk_manifests (
    file_hash character varying(64) NOT NULL,
    chunk_hashes text[] NOT NULL,
    chunk_sizes bigint[] NOT NULL,
    total_size bigint NOT NULL,
    chunk_count integer NOT NULL,
    content_type text,
    ref_count integer DEFAULT 1 NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    referenced_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT chunk_manifests_ref_count_check CHECK ((ref_count >= 0))
);


--
-- Name: content_derived_blobs; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.content_derived_blobs (
    source_hash character varying(64) NOT NULL,
    kind text NOT NULL,
    variant text NOT NULL,
    blob_hash character varying(64),
    content_type text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT content_derived_blobs_kind_check CHECK ((kind = ANY (ARRAY['thumbnail'::text, 'transcode'::text]))),
    CONSTRAINT content_derived_blobs_positive_or_negative CHECK ((((blob_hash IS NOT NULL) AND (content_type IS NOT NULL)) OR ((blob_hash IS NULL) AND (content_type IS NULL))))
);


--
-- Name: TABLE content_derived_blobs; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON TABLE storage.content_derived_blobs IS 'Server-derived artifacts (thumbnails, transcodes) keyed by the BLAKE3 of their SOURCE content. Content-keyed on purpose: identical content shares one derivation. ROUTING RULE — bytes that are a pure deterministic function of the file''s content belong here; bytes that are user-supplied or user-chosen belong in storage.file_attached_blobs, which is file-keyed and never shared. See docs/plan/derived-blobs.md.';


--
-- Name: COLUMN content_derived_blobs.source_hash; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.content_derived_blobs.source_hash IS 'The Blob this was derived from. Dependent reference — holds no ref_count; rows are deleted when the source Blob is reaped.';


--
-- Name: COLUMN content_derived_blobs.variant; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.content_derived_blobs.variant IS 'Opaque discriminator carrying every axis but the source and the kind: size AND output format, as {size}.{ext} (preview.webp | icon.jpg | 720p.webp). New axes go inside this string, never into new columns. A format term is required — without one, two codecs of the same source collide on the primary key, and the read path cannot tell which codec a row holds.';


--
-- Name: COLUMN content_derived_blobs.blob_hash; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.content_derived_blobs.blob_hash IS 'The derived Blob, or NULL for a NEGATIVE row: the derivation was attempted and is known not to be worth storing (transcode came out larger, source undecodable, source over the decode ceiling). Reference HOLDER when present — bumps chunk_manifests.ref_count via DedupService::add_reference. Only content-deterministic failures may be recorded as negatives; transient ones (timeout, semaphore, I/O) must not, or a momentary failure becomes permanent.';


--
-- Name: COLUMN content_derived_blobs.content_type; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.content_derived_blobs.content_type IS 'MIME type of the derived Blob. NULL exactly when blob_hash is NULL — the CHECK keeps the pair together, since a type without bytes describes nothing and bytes without a type cannot be served.';


--
-- Name: content_metadata; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.content_metadata (
    source_hash character varying(64) NOT NULL,
    created_at timestamp with time zone,
    latitude double precision,
    longitude double precision,
    camera_make text,
    camera_model text,
    orientation smallint,
    width integer,
    height integer,
    extracted_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
-- Name: TABLE content_metadata; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON TABLE storage.content_metadata IS 'Facts parsed out of file content — capture date, GPS, camera, dimensions — keyed by the BLAKE3 of the content. Content-keyed on purpose: identical bytes share one extraction, so N copies of a photo cost one parse and a copy costs nothing. Dependent reference: holds no ref_count and keeps no blob alive; reaped with its source. Not EXIF-specific by design — document creation dates land here too.';


--
-- Name: COLUMN content_metadata.created_at; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.content_metadata.created_at IS 'The content''s OWN claimed creation date (EXIF DateTimeOriginal; a document creation date once the extractor widens), NOT when the row was written — that is extracted_at. Read by nc:creation_time. See docs/plan/normalize-file-dates.md.';


--
-- Name: COLUMN content_metadata.extracted_at; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.content_metadata.extracted_at IS 'When WE parsed these facts — row bookkeeping, not a property of the content.';


--
-- Name: drive_policy_defaults; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.drive_policy_defaults (
    kind text NOT NULL,
    policies jsonb DEFAULT '{}'::jsonb NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_by uuid,
    CONSTRAINT drive_policy_defaults_kind_check CHECK ((kind = ANY (ARRAY['personal'::text, 'shared'::text])))
);


--
-- Name: TABLE drive_policy_defaults; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON TABLE storage.drive_policy_defaults IS 'Per-drive-kind default policy bag. Effective policy = this || drives.policies.';


--
-- Name: COLUMN drive_policy_defaults.policies; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.drive_policy_defaults.policies IS 'JSONB capability-flag defaults; see docs/plan/drive-default-policies.md.';


--
-- Name: drives; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.drives (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    kind text NOT NULL,
    default_for_user uuid,
    root_folder_id uuid,
    quota_bytes bigint,
    used_bytes bigint DEFAULT 0 NOT NULL,
    policies jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT drives_kind_check CHECK ((kind = ANY (ARRAY['personal'::text, 'shared'::text]))),
    CONSTRAINT drives_personal_quota_null CHECK (((kind <> 'personal'::text) OR (quota_bytes IS NULL)))
);


--
-- Name: TABLE drives; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON TABLE storage.drives IS 'Drive entity — pure metadata. The display name and mount point live on the root folder (root_folder_id). Membership lives in storage.role_grants with resource_type=''drive''. Replaces the per-user My Folder wrapper at D0 (see docs/plan/drive.md §3).';


--
-- Name: COLUMN drives.kind; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.drives.kind IS 'personal = single-owner (no add_member); shared = multi-member with full role roster.';


--
-- Name: COLUMN drives.default_for_user; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.drives.default_for_user IS 'Set iff this is the user''s default personal drive. NULL on secondaries and shared drives.';


--
-- Name: COLUMN drives.root_folder_id; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.drives.root_folder_id IS 'Drive''s root folder. NULLable at the column level only so the atomic creation CTE can write it mid-statement; populated invariant enforced by application. Display name = SELECT name FROM storage.folders WHERE id = root_folder_id.';


--
-- Name: COLUMN drives.policies; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.drives.policies IS 'JSONB capability-flag bag; see docs/plan/drive.md §8 §15 for known keys.';


--
-- Name: drives_effective; Type: VIEW; Schema: storage; Owner: -
--

CREATE VIEW storage.drives_effective AS
 SELECT d.id,
    d.kind,
    d.default_for_user,
    d.root_folder_id,
    d.quota_bytes,
    d.used_bytes,
    d.policies,
    d.created_at,
    d.updated_at,
    (COALESCE(p.policies, '{}'::jsonb) || d.policies) AS effective_policies
   FROM (storage.drives d
     LEFT JOIN storage.drive_policy_defaults p ON ((p.kind = d.kind)));


--
-- Name: VIEW drives_effective; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON VIEW storage.drives_effective IS 'storage.drives with effective_policies = kind default || per-drive overrides.';


--
-- Name: external_mounts; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.external_mounts (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    mount_folder_id uuid NOT NULL,
    kind text DEFAULT 'local_fs'::text NOT NULL,
    config jsonb DEFAULT '{}'::jsonb NOT NULL,
    name text NOT NULL,
    owner_id uuid NOT NULL,
    read_only boolean DEFAULT false NOT NULL,
    visibility text DEFAULT 'drive'::text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: TABLE external_mounts; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON TABLE storage.external_mounts IS 'Admin-configured external backends (local_fs/sftp/…) surfaced as a mount-root folder; contents are virtual and read live from the provider.';


--
-- Name: COLUMN external_mounts.visibility; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.external_mounts.visibility IS 'Compatibility marker. External mount visibility is inherited from the mount-root folder drive and its role grants.';


--
-- Name: file_attached_blobs; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.file_attached_blobs (
    file_id uuid NOT NULL,
    kind text NOT NULL,
    variant text NOT NULL,
    blob_hash character varying(64) NOT NULL,
    content_type text NOT NULL,
    uploaded_by uuid NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT file_attached_blobs_kind_check CHECK ((kind = ANY (ARRAY['preview'::text, 'subtitle'::text, 'cover_art'::text])))
);


--
-- Name: TABLE file_attached_blobs; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON TABLE storage.file_attached_blobs IS 'User-supplied or user-chosen artifacts (client previews, subtitles, cover art) keyed by FILE. File-keyed on purpose: these bytes are not derivable from the file''s content, so sharing them across files with identical content would let one user''s upload be served for another user''s file. Server-derived bytes must NOT be stored here — see docs/plan/derived-blobs.md.';


--
-- Name: COLUMN file_attached_blobs.file_id; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.file_attached_blobs.file_id IS 'The file these bytes are attached to. ON DELETE CASCADE: the attachment has no meaning without it. Deleting the row does NOT release the blob reference — the owning service does that in its on_file_deleted hook.';


--
-- Name: COLUMN file_attached_blobs.variant; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.file_attached_blobs.variant IS 'Opaque discriminator within a kind (preview | en | fr | cover...). New axes go inside this string, never into new columns.';


--
-- Name: COLUMN file_attached_blobs.blob_hash; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.file_attached_blobs.blob_hash IS 'The attached Blob. Reference HOLDER — bumps chunk_manifests.ref_count via DedupService::add_reference. Dedup still applies to the bytes themselves; what is forbidden is sharing the MAPPING across files.';


--
-- Name: COLUMN file_attached_blobs.uploaded_by; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.file_attached_blobs.uploaded_by IS 'Who supplied these bytes. Retained after the user is deleted — deleting a user must not rewrite provenance. The only trace that an Editor on a shared file replaced the owner''s preview.';


--
-- Name: file_content_touches; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.file_content_touches (
    file_id uuid NOT NULL,
    user_id uuid NOT NULL,
    touched_at timestamp with time zone NOT NULL
);


--
-- Name: TABLE file_content_touches; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON TABLE storage.file_content_touches IS 'One row per (file, person): that person''s LATEST content change to that file. Upserted in the same transaction as every content mutation, which is what keeps it in step with storage.files.content_modified_by. Powers GET /api/files/recent-changes — "who worked on what lately" — which the last-writer-wins column cannot answer once a second person saves. Swept by the file_touches_cleanup job; a deleted row costs recency, never data.';


--
-- Name: COLUMN file_content_touches.touched_at; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.file_content_touches.touched_at IS 'Same value as the file''s content_modified_at at that moment, including a client-asserted X-OC-Mtime, so the feed and the file''s own mtime never disagree about when a change happened. NOT a monotonic sequence and not usable as a sync cursor — see docs/plan/recently-modified.md §8.';


--
-- Name: files; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.files (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    name text NOT NULL,
    folder_id uuid,
    blob_hash character varying(64) NOT NULL,
    size bigint DEFAULT 0 NOT NULL,
    mime_type text DEFAULT 'application/octet-stream'::text NOT NULL,
    is_trashed boolean DEFAULT false NOT NULL,
    trashed_at timestamp with time zone,
    original_folder_id uuid,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    media_sort_date timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    category_order smallint DEFAULT 9999 NOT NULL,
    drive_id uuid NOT NULL,
    created_by uuid,
    updated_by uuid,
    content_modified_at timestamp with time zone DEFAULT now() NOT NULL,
    content_modified_by uuid,
    CONSTRAINT files_content_modified_at_floor CHECK ((content_modified_at >= '2000-01-01 00:00:00+00'::timestamp with time zone))
);


--
-- Name: TABLE files; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON TABLE storage.files IS 'File metadata pointing to content-addressable blobs';


--
-- Name: COLUMN files.name; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.files.name IS 'User-visible file name. MUST be NFC (Unicode Normalization Form C). Invariant enforced at write time by src/infrastructure/repositories/pg/file_blob_write_repository.rs — the `save_file_with_blob_impl`, `copy_file`, `rename_file`, `register_file_deferred`, and `copy_folder_tree` methods each call `normalize_storage_name(_owned)` before binding. No DB-level CHECK constraint (historical NFD rows may still exist on pre-2026-09-04 databases until `oxicloud migrate nfc-filenames` is run). New write surfaces MUST land in one of those repo methods; direct INSERT bypasses the invariant.';


--
-- Name: COLUMN files.media_sort_date; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.files.media_sort_date IS 'Denormalised Photos-timeline sort key: COALESCE(captured_at, content_modified_at). Stored rather than derived so idx_files_media_timeline_by_drive can serve ORDER BY … LIMIT without a join. Maintained by trg_sync_media_sort_date (file_metadata) and trg_sync_media_sort_date_content (files). Plan §4 inserts a source_created_at arm between the two. See docs/architecture/dates.md.';


--
-- Name: COLUMN files.created_by; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.files.created_by IS 'Who originally uploaded the file. NULL when the original uploader''s auth.users row has since been deleted.';


--
-- Name: COLUMN files.updated_by; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.files.updated_by IS 'Who last touched the file (rename, move, overwrite, restore). Same write-path discipline as updated_at.';


--
-- Name: COLUMN files.content_modified_at; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.files.content_modified_at IS 'POSIX mtime: when the BYTES last changed. Bumped only by content-mutation paths (PUT, chunked complete, delta commit, upload overwrite), never by rename/move/trash/grant/favourite — those bump updated_at alone. Client-assertable via X-OC-Mtime within the trust bounds. NULL means not yet backfilled; read as COALESCE(content_modified_at, updated_at) until docs/plan/normalize-file-dates.md §5.';


--
-- Name: COLUMN files.content_modified_by; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.files.content_modified_by IS 'WHO last changed the bytes — the principal half of content_modified_at. Written by exactly the paths that write that clock (PUT, chunked complete, delta commit, upload overwrite, create, copy) and by no other; rename/move/trash/restore/grant/favourite leave it alone, as they leave the clock alone. NOT updated_by, which means "who last touched the row" and would credit a renamer for someone else''s edit. NULL means the account was deleted, or the row predates the backfill. Every path that writes this must also upsert storage.file_content_touches in the same transaction — see docs/plan/recently-modified.md §2.';


--
-- Name: folder_sync_changes; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.folder_sync_changes (
    seq bigint NOT NULL,
    collection_folder_id uuid NOT NULL,
    member_type text NOT NULL,
    member_id uuid NOT NULL,
    member_href_name text NOT NULL,
    change_kind text NOT NULL,
    changed_at timestamp with time zone DEFAULT now() NOT NULL,
    xid bigint DEFAULT ((pg_current_xact_id())::text)::bigint NOT NULL,
    CONSTRAINT folder_sync_changes_change_kind_check CHECK ((change_kind = ANY (ARRAY['created'::text, 'updated'::text, 'deleted'::text]))),
    CONSTRAINT folder_sync_changes_member_type_check CHECK ((member_type = ANY (ARRAY['file'::text, 'folder'::text])))
);


--
-- Name: folder_sync_changes_seq_seq; Type: SEQUENCE; Schema: storage; Owner: -
--

ALTER TABLE storage.folder_sync_changes ALTER COLUMN seq ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME storage.folder_sync_changes_seq_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: folder_sync_watermark; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.folder_sync_watermark (
    collection_folder_id uuid NOT NULL,
    low_water_seq bigint DEFAULT 0 NOT NULL,
    low_water_xid bigint,
    purged_by_xid bigint
);


--
-- Name: folders; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.folders (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    name text NOT NULL,
    parent_id uuid,
    path text DEFAULT ''::text NOT NULL,
    lpath public.ltree DEFAULT ''::public.ltree NOT NULL,
    is_trashed boolean DEFAULT false NOT NULL,
    trashed_at timestamp with time zone,
    original_parent_id uuid,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    tree_modified_at timestamp with time zone DEFAULT now() NOT NULL,
    drive_id uuid NOT NULL,
    created_by uuid,
    updated_by uuid,
    content_modified_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: TABLE folders; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON TABLE storage.folders IS 'Virtual folder hierarchy with ltree — no physical directories on disk';


--
-- Name: COLUMN folders.name; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.folders.name IS 'User-visible folder name. MUST be NFC (Unicode Normalization Form C). Invariant enforced at write time by src/infrastructure/repositories/pg/folder_db_repository.rs — the `create_folder` and `rename_folder` methods each call `normalize_storage_name_owned` before binding. See also storage.files.name — identical contract, different table. No DB-level CHECK (see that column comment). New write surfaces MUST land in one of those repo methods; direct INSERT bypasses the invariant.';


--
-- Name: COLUMN folders.created_by; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.folders.created_by IS 'Who originally created the folder. NULL when the original creator''s auth.users row has since been deleted.';


--
-- Name: COLUMN folders.updated_by; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.folders.updated_by IS 'Who last touched the folder (rename, move, metadata change). Same write-path discipline as updated_at.';


--
-- Name: COLUMN folders.content_modified_at; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.folders.content_modified_at IS 'POSIX directory mtime: when this folder''s ENTRY LIST last changed — a direct child added, removed, renamed, moved in or out, trashed or restored. NOT bumped by a child''s bytes changing, and NOT by anything deeper in the subtree. Symmetric with storage.files.content_modified_at: both answer "when did this resource''s own content last change". For "did anything beneath this change" use tree_modified_at, which is the recursive rollup behind the DAV collection ETag. See docs/architecture/dates.md.';


--
-- Name: nextcloud_object_ids; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.nextcloud_object_ids (
    id bigint NOT NULL,
    object_type text NOT NULL,
    object_id uuid NOT NULL,
    CONSTRAINT nextcloud_object_ids_object_type_check CHECK ((object_type = ANY (ARRAY['file'::text, 'folder'::text])))
);


--
-- Name: nextcloud_object_ids_id_seq; Type: SEQUENCE; Schema: storage; Owner: -
--

CREATE SEQUENCE storage.nextcloud_object_ids_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
-- Name: nextcloud_object_ids_id_seq; Type: SEQUENCE OWNED BY; Schema: storage; Owner: -
--

ALTER SEQUENCE storage.nextcloud_object_ids_id_seq OWNED BY storage.nextcloud_object_ids.id;


--
-- Name: pending_actions; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.pending_actions (
    hash text NOT NULL,
    action text DEFAULT 'deletion'::text NOT NULL,
    object text NOT NULL,
    entry_name text,
    size_bytes bigint DEFAULT 0 NOT NULL,
    requested_at timestamp with time zone DEFAULT now() NOT NULL,
    attempts integer DEFAULT 0 NOT NULL,
    last_attempt_at timestamp with time zone,
    last_error text,
    parked_at timestamp with time zone,
    CONSTRAINT pending_actions_action_check CHECK ((action = 'deletion'::text)),
    CONSTRAINT pending_actions_object_check CHECK ((object = ANY (ARRAY['blob'::text, 'derived'::text, 'attached'::text])))
);


--
-- Name: TABLE pending_actions; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON TABLE storage.pending_actions IS 'Durable intent to act on a backend object whose PG row is already gone. A row is a HINT, not a command: it means "this hash was last observed at refcount 0 — check, and if it still is, unlink". The authority on whether an object should exist is storage.blobs / storage.chunk_manifests, never this table, which is what makes the drain order-free and idempotent. Drained by the backend_reclaim job. See docs/plan/storage-consistency.md.';


--
-- Name: role_grants; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.role_grants (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    subject_type text NOT NULL,
    subject_id uuid NOT NULL,
    resource_type text NOT NULL,
    resource_id uuid NOT NULL,
    role storage.grant_role NOT NULL,
    granted_by uuid NOT NULL,
    granted_at timestamp with time zone DEFAULT now() NOT NULL,
    expires_at timestamp with time zone,
    CONSTRAINT role_grants_resource_type_check CHECK ((resource_type = ANY (ARRAY['folder'::text, 'file'::text, 'drive'::text, 'calendar'::text, 'address_book'::text, 'playlist'::text]))),
    CONSTRAINT role_grants_subject_type_check CHECK ((subject_type = ANY (ARRAY['user'::text, 'group'::text, 'token'::text])))
);


--
-- Name: TABLE role_grants; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON TABLE storage.role_grants IS 'Role-based ReBAC grants. One row = one role assignment. Permission bundle expansion is in-code; see role_bundle() in src/application/dtos/grant_dto.rs. Replaces storage.access_grants; both tables coexist during the D-Prep dual-write window.';


--
-- Name: COLUMN role_grants.role; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.role_grants.role IS 'One of owner / editor / contributor / commenter / viewer. Expanded to a Permission bundle by the in-code role_bundle() function at engine read time. Sort order matches declaration order in storage.grant_role.';


--
-- Name: search_index_dirty; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.search_index_dirty (
    id bigint NOT NULL,
    file_id uuid NOT NULL,
    op text NOT NULL,
    CONSTRAINT search_index_dirty_op_check CHECK ((op = ANY (ARRAY['upsert'::text, 'delete'::text])))
);


--
-- Name: search_index_dirty_id_seq; Type: SEQUENCE; Schema: storage; Owner: -
--

ALTER TABLE storage.search_index_dirty ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME storage.search_index_dirty_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: shares; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.shares (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    item_id text NOT NULL,
    item_name text,
    item_type text NOT NULL,
    token character varying(36) NOT NULL,
    password_hash text,
    created_at bigint NOT NULL,
    created_by uuid NOT NULL,
    access_count bigint DEFAULT 0 NOT NULL,
    max_downloads bigint,
    download_count bigint DEFAULT 0 NOT NULL,
    CONSTRAINT shares_item_type_check CHECK ((item_type = ANY (ARRAY['file'::text, 'folder'::text])))
);


--
-- Name: TABLE shares; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON TABLE storage.shares IS 'Shared links for files and folders with token-based access';


--
-- Name: COLUMN shares.max_downloads; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.shares.max_downloads IS 'NULL = unlimited. Otherwise the number of content downloads this link may serve.';


--
-- Name: COLUMN shares.download_count; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON COLUMN storage.shares.download_count IS 'Content downloads served through this link (full-file GET + folder ZIP). Range requests and 304s are not counted.';


--
-- Name: trash_items; Type: VIEW; Schema: storage; Owner: -
--

CREATE VIEW storage.trash_items AS
 SELECT f.id,
    f.name,
    'file'::text AS item_type,
    f.trashed_at,
    f.original_folder_id AS original_parent_id,
    f.created_at,
    f.drive_id
   FROM storage.files f
  WHERE ((f.is_trashed = true) AND ((f.folder_id IS NULL) OR (NOT (EXISTS ( SELECT 1
           FROM storage.folders p
          WHERE ((p.id = f.folder_id) AND (p.is_trashed = true)))))))
UNION ALL
 SELECT fo.id,
    fo.name,
    'folder'::text AS item_type,
    fo.trashed_at,
    fo.original_parent_id,
    fo.created_at,
    fo.drive_id
   FROM storage.folders fo
  WHERE ((fo.is_trashed = true) AND ((fo.parent_id IS NULL) OR (NOT (EXISTS ( SELECT 1
           FROM storage.folders p
          WHERE ((p.id = fo.parent_id) AND (p.is_trashed = true)))))));


--
-- Name: VIEW trash_items; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON VIEW storage.trash_items IS 'Unified view of all trashed files and folders. Post-D7: `user_id` projection removed — the source column is gone. Scope is `drive_id` via role_grants membership (see TrashDbRepository::get_trash_items).';


--
-- Name: tree_etag_dirty; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.tree_etag_dirty (
    id bigint NOT NULL,
    lpath public.ltree NOT NULL,
    folder_id uuid,
    drive_id uuid
);


--
-- Name: tree_etag_dirty_id_seq; Type: SEQUENCE; Schema: storage; Owner: -
--

ALTER TABLE storage.tree_etag_dirty ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME storage.tree_etag_dirty_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: webdav_dead_properties; Type: TABLE; Schema: storage; Owner: -
--

CREATE TABLE storage.webdav_dead_properties (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    namespace text DEFAULT ''::text NOT NULL,
    local_name text NOT NULL,
    value text,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    folder_id uuid,
    file_id uuid,
    CONSTRAINT webdav_dead_properties_one_resource_chk CHECK (((folder_id IS NULL) <> (file_id IS NULL)))
);


--
-- Name: user_favorites id; Type: DEFAULT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.user_favorites ALTER COLUMN id SET DEFAULT nextval('auth.user_favorites_id_seq'::regclass);


--
-- Name: user_files id; Type: DEFAULT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.user_files ALTER COLUMN id SET DEFAULT nextval('auth.user_files_id_seq'::regclass);


--
-- Name: user_recent_files id; Type: DEFAULT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.user_recent_files ALTER COLUMN id SET DEFAULT nextval('auth.user_recent_files_id_seq'::regclass);


--
-- Name: calendar_properties id; Type: DEFAULT; Schema: caldav; Owner: -
--

ALTER TABLE ONLY caldav.calendar_properties ALTER COLUMN id SET DEFAULT nextval('caldav.calendar_properties_id_seq'::regclass);


--
-- Name: group_memberships id; Type: DEFAULT; Schema: carddav; Owner: -
--

ALTER TABLE ONLY carddav.group_memberships ALTER COLUMN id SET DEFAULT nextval('carddav.group_memberships_id_seq'::regclass);


--
-- Name: nextcloud_object_ids id; Type: DEFAULT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.nextcloud_object_ids ALTER COLUMN id SET DEFAULT nextval('storage.nextcloud_object_ids_id_seq'::regclass);


--
-- Data for Name: content_metadata; Type: TABLE DATA; Schema: audio; Owner: -
--

COPY audio.content_metadata (source_hash, title, artist, album, album_artist, genre, track_number, disc_number, year, duration_secs, bitrate, sample_rate, channels, format, extracted_at, updated_at) FROM stdin;
\.


--
-- Data for Name: playlist_items; Type: TABLE DATA; Schema: audio; Owner: -
--

COPY audio.playlist_items (id, playlist_id, file_id, "position", added_at) FROM stdin;
\.


--
-- Data for Name: playlists; Type: TABLE DATA; Schema: audio; Owner: -
--

COPY audio.playlists (id, name, description, owner_id, cover_file_id, created_at, updated_at) FROM stdin;
2a8ad1c8-365e-4ecb-ba2e-57e19db96c31	up-playlist	\N	de13d030-b66b-46d0-aeee-75f532b2cef8	\N	2026-12-20 01:08:41.954679+00	2026-12-20 01:08:41.954679+00
\.


--
-- Data for Name: admin_settings; Type: TABLE DATA; Schema: auth; Owner: -
--

COPY auth.admin_settings (key, value, category, is_secret, updated_at, updated_by) FROM stdin;
system_initialized	true	system	f	2026-12-20 01:08:41.317831+00	de13d030-b66b-46d0-aeee-75f532b2cef8
\.


--
-- Data for Name: app_passwords; Type: TABLE DATA; Schema: auth; Owner: -
--

COPY auth.app_passwords (id, user_id, label, password_hash, prefix, scopes, created_at, last_used_at, expires_at, active, origin, last_used_ip, last_used_ua) FROM stdin;
3d6171ad-7284-4375-8348-41d3b2a430f6	de13d030-b66b-46d0-aeee-75f532b2cef8	upgrade-check (ephemeral)	$argon2id$v=19$m=65536,t=3,p=2$y6Mo0DysmteDNvpqbdA7IA$nMr4haoiDjOqw52agc+WKTd8E0gfmP6Ys/Jqp0vjE+A	oxicloud-b0qrywbQ	enoiko:files:rw,enoiko:calendar:rw,enoiko:contacts:rw,enoiko:sharing:ro	2026-12-20 01:08:45.407969+00	2026-12-20 01:08:45.611239+00	\N	t	user	127.0.0.1	\N
c1ddc2d0-4acc-480b-99c8-c35a831ddd8c	de13d030-b66b-46d0-aeee-75f532b2cef8	upgrade-check scope probe	$argon2id$v=19$m=65536,t=3,p=2$RI9EIsIf+tmBo6Al7McwJQ$xhl5ISCbjFYdyyY4UZ/6/YX18wy/f6JQiplaFAEzNvI	oxicloud-viH6RAha	enoiko:files:ro	2026-12-20 01:08:46.529741+00	2026-12-20 01:08:46.700971+00	\N	t	user	127.0.0.1	\N
\.


--
-- Data for Name: cleanup_queue; Type: TABLE DATA; Schema: auth; Owner: -
--

COPY auth.cleanup_queue (user_id, enqueued_at) FROM stdin;
\.


--
-- Data for Name: device_codes; Type: TABLE DATA; Schema: auth; Owner: -
--

COPY auth.device_codes (id, device_code, user_code, client_name, scopes, status, user_id, access_token, refresh_token, verification_uri, verification_uri_complete, expires_at, poll_interval_secs, last_poll_at, created_at, authorized_at) FROM stdin;
\.


--
-- Data for Name: magic_link_tokens; Type: TABLE DATA; Schema: auth; Owner: -
--

COPY auth.magic_link_tokens (id, token, user_id, status, issued_at, expires_at, used_at, resource_type, resource_id, request_challenge, pending_flow) FROM stdin;
a69e4952-8e13-44fe-8596-dc420e155c7b	4wcDrS1DFnqhdU9-1PItWWKqC55Kz7e9SdtJn8deKH4	2b9958a0-b3c4-401a-b18e-d8c431513842	pending	2026-12-20 01:08:41.82044+00	2026-12-21 01:08:41.82044+00	\N	folder	c98c1b97-369a-451b-90d0-20164a84c4f1	\N	\N
\.


--
-- Data for Name: sessions; Type: TABLE DATA; Schema: auth; Owner: -
--

COPY auth.sessions (id, user_id, refresh_token, expires_at, created_ip, user_agent, created_at, revoked, family_id, oidc_id_token, oidc_sid, dpop_jkt, origin, last_seen_at, revoked_at, last_seen_ip) FROM stdin;
2581df31-5ffa-4dc5-89e0-4f3b1a53de70	de13d030-b66b-46d0-aeee-75f532b2cef8	3940b7c7-64b9-4065-a8dd-a8d71d1cecb4	2026-12-27 01:08:41.354354+00	127.0.0.1	hurl/8.0.1	2026-12-20 01:08:41.354354+00	f	2c6b1151-e97b-46fa-b192-d254da8e3502	\N	\N	\N	password	2026-12-20 01:08:42.010812+00	\N	127.0.0.1
48bcc29c-6fd0-4fab-962e-e343142977b2	de13d030-b66b-46d0-aeee-75f532b2cef8	5b78ce09-672a-41c8-86d6-2d7095d73703	2026-12-27 01:08:42.134549+00	127.0.0.1	curl/8.7.1	2026-12-20 01:08:42.134549+00	f	50a94405-701d-4770-8997-801834203fb5	\N	\N	\N	password	2026-12-20 01:08:44.231401+00	\N	127.0.0.1
0e16aff1-ac71-43f1-a2a4-7e526739afaf	de13d030-b66b-46d0-aeee-75f532b2cef8	a58062e9-4d87-4874-a220-d2c0a0cf94e4	2026-12-27 01:08:45.302433+00	127.0.0.1	\N	2026-12-20 01:08:45.302433+00	f	da6ea34d-8a7b-4e3b-a6e5-6aef5f6396a9	\N	\N	\N	password	2026-12-20 01:08:47.024178+00	\N	127.0.0.1
5b19c137-fa94-4013-bf52-1a127d81f8b1	697ce231-c6c6-421c-84a8-bb9a5cd027cb	aba264bc-9255-4cd9-a60f-0f017933300f	2026-12-27 01:08:46.074685+00	127.0.0.1	\N	2026-12-20 01:08:46.074685+00	f	40903312-111a-4eb3-af11-6d779d0c8b4a	\N	\N	\N	password	2026-12-20 01:08:46.135551+00	\N	127.0.0.1
cb4f630c-ec4d-4822-9697-c5cb8dbd1487	2b9958a0-b3c4-401a-b18e-d8c431513842	62c3e29a-f0f2-472c-acf0-0604ce29100c	2026-12-27 01:08:46.374924+00	127.0.0.1	\N	2026-12-20 01:08:46.374924+00	f	5b99d649-6fea-4bbe-b034-0030034449f6	\N	\N	\N	password	2026-12-20 01:08:46.423314+00	\N	127.0.0.1
\.


--
-- Data for Name: subject_group_members; Type: TABLE DATA; Schema: auth; Owner: -
--

COPY auth.subject_group_members (group_id, member_user_id, member_group_id, added_at, added_by) FROM stdin;
7a204a92-297d-4b70-9845-05a7a7d04e65	697ce231-c6c6-421c-84a8-bb9a5cd027cb	\N	2026-12-20 01:08:42.06098+00	de13d030-b66b-46d0-aeee-75f532b2cef8
86f3d039-d92a-4f6f-b819-70e026348628	\N	7a204a92-297d-4b70-9845-05a7a7d04e65	2026-12-20 01:08:42.064253+00	de13d030-b66b-46d0-aeee-75f532b2cef8
\.


--
-- Data for Name: subject_groups; Type: TABLE DATA; Schema: auth; Owner: -
--

COPY auth.subject_groups (id, name, description, is_virtual, created_at, updated_at) FROM stdin;
00000000-0000-0000-0000-000000000001	Internal	All internal users (is_external = false). Membership is implicit; no rows in subject_group_members.	t	2026-12-20 01:08:39.855977+00	2026-12-20 01:08:39.855977+00
7a204a92-297d-4b70-9845-05a7a7d04e65	up-team-inner	\N	f	2026-12-20 01:08:41.985801+00	2026-12-20 01:08:41.985801+00
86f3d039-d92a-4f6f-b819-70e026348628	up-team-outer	\N	f	2026-12-20 01:08:41.988016+00	2026-12-20 01:08:41.988016+00
\.


--
-- Data for Name: user_favorites; Type: TABLE DATA; Schema: auth; Owner: -
--

COPY auth.user_favorites (id, user_id, item_id, item_type, created_at) FROM stdin;
1	de13d030-b66b-46d0-aeee-75f532b2cef8	d8ab3306-a2f0-4918-92b8-b45c9b624c56	file	2026-12-20 01:08:42.01529+00
\.


--
-- Data for Name: user_files; Type: TABLE DATA; Schema: auth; Owner: -
--

COPY auth.user_files (id, user_id, file_path, file_id, size_bytes, created_at, updated_at) FROM stdin;
\.


--
-- Data for Name: user_recent_files; Type: TABLE DATA; Schema: auth; Owner: -
--

COPY auth.user_recent_files (id, user_id, item_id, item_type, accessed_at) FROM stdin;
1	de13d030-b66b-46d0-aeee-75f532b2cef8	dd68f500-c5cb-4be2-9190-fd09a6e97805	file	2026-12-20 01:08:41.709247+00
2	de13d030-b66b-46d0-aeee-75f532b2cef8	1c696134-19e1-4f35-bb24-c91929746f32	file	2026-12-20 01:08:41.719233+00
3	de13d030-b66b-46d0-aeee-75f532b2cef8	351a5109-c8cf-4841-a455-c5924aec05a9	file	2026-12-20 01:08:41.735486+00
4	de13d030-b66b-46d0-aeee-75f532b2cef8	2cf9bacf-0b1f-4c05-9b20-e2edd15aa598	file	2026-12-20 01:08:41.827486+00
5	de13d030-b66b-46d0-aeee-75f532b2cef8	d8ab3306-a2f0-4918-92b8-b45c9b624c56	file	2026-12-20 01:08:41.842804+00
6	de13d030-b66b-46d0-aeee-75f532b2cef8	9257fa10-e6a5-4d9b-840a-584ac399b9b1	file	2026-12-20 01:08:41.875508+00
7	697ce231-c6c6-421c-84a8-bb9a5cd027cb	9257fa10-e6a5-4d9b-840a-584ac399b9b1	file	2026-12-20 01:08:46.163646+00
8	2b9958a0-b3c4-401a-b18e-d8c431513842	9257fa10-e6a5-4d9b-840a-584ac399b9b1	file	2026-12-20 01:08:46.457503+00
\.


--
-- Data for Name: users; Type: TABLE DATA; Schema: auth; Owner: -
--

COPY auth.users (id, username, email, password_hash, role, storage_quota_bytes, storage_used_bytes, created_at, updated_at, last_login_at, active, federation_issuer, federation_subject, image, is_external, given_name, family_name, email_verified_at, preferred_locale, notify_on_share, ui_preferences, opaque_envelope, opaque_ciphersuite_version, opaque_registered_at, opaque_migrated_at, force_password_change_at_next_login, opaque_ksf_memory_kib, opaque_ksf_iterations, opaque_ksf_parallelism, federation_kind, sessions_valid_from, image_source, last_seen_at, last_seen_ip, sso_pending) FROM stdin;
de13d030-b66b-46d0-aeee-75f532b2cef8	up-admin	up-admin@example.com	$argon2id$v=19$m=65536,t=3,p=2$FNhO1JTmfL1L7odfvKe1gQ$QptnVnwrUg9gNuYxeuQQbF91Mj2pDrXGKVVBlNP2Hug	owner	10737418240	2765947	2026-12-20 01:08:41.22008+00	2026-12-20 01:08:45.373012+00	2026-12-20 01:08:45.373012+00	t	\N	\N	\N	f	\N	\N	2026-12-20 01:08:41.220089+00	\N	t	{}	\N	\N	\N	\N	f	\N	\N	\N	\N	\N	user	2026-12-20 01:08:45.611239+00	127.0.0.1	f
697ce231-c6c6-421c-84a8-bb9a5cd027cb	up-bob	up-bob@example.com	$argon2id$v=19$m=65536,t=3,p=2$NrvlF2R6+Duw+/nRFqquig$CEPHaT0pvkZN3DDGAZEbMiVgfOkbmGn4/WnsQ5gjgM4	user	10737418240	0	2026-12-20 01:08:41.46488+00	2026-12-20 01:08:46.146183+00	2026-12-20 01:08:46.146183+00	t	\N	\N	\N	f	\N	\N	2026-12-20 01:08:41.464896+00	\N	t	{}	\N	\N	\N	\N	f	\N	\N	\N	\N	\N	user	2026-12-20 01:08:46.135551+00	127.0.0.1	f
2b9958a0-b3c4-401a-b18e-d8c431513842	up-carol	up-carol@example.com	$argon2id$v=19$m=65536,t=3,p=2$NVg0EwIrUtasypyIYsta0A$upz1oKSmYbKqYfCZqDx1bqcSjNFHhX8U4XINkEcY5V0	user	10737418240	0	2026-12-20 01:08:41.588864+00	2026-12-20 01:08:46.445446+00	2026-12-20 01:08:46.445446+00	t	\N	\N	\N	f	\N	\N	2026-12-20 01:08:41.588875+00	\N	t	{}	\N	\N	\N	\N	f	\N	\N	\N	\N	\N	user	2026-12-20 01:08:46.423314+00	127.0.0.1	f
\.


--
-- Data for Name: calendar_events; Type: TABLE DATA; Schema: caldav; Owner: -
--

COPY caldav.calendar_events (id, calendar_id, summary, description, location, start_time, end_time, all_day, rrule, ical_uid, ical_data, etag, created_at, updated_at, recurrence_id) FROM stdin;
\.


--
-- Data for Name: calendar_properties; Type: TABLE DATA; Schema: caldav; Owner: -
--

COPY caldav.calendar_properties (id, calendar_id, property_name, property_value) FROM stdin;
\.


--
-- Data for Name: calendar_sync_changes; Type: TABLE DATA; Schema: caldav; Owner: -
--

COPY caldav.calendar_sync_changes (seq, collection_calendar_id, member_id, member_ical_uid, change_kind, changed_at, xid) FROM stdin;
\.


--
-- Data for Name: calendar_sync_watermark; Type: TABLE DATA; Schema: caldav; Owner: -
--

COPY caldav.calendar_sync_watermark (collection_calendar_id, low_water_seq, low_water_xid, purged_by_xid) FROM stdin;
\.


--
-- Data for Name: calendar_todos; Type: TABLE DATA; Schema: caldav; Owner: -
--

COPY caldav.calendar_todos (id, calendar_id, summary, description, location, status, percent_complete, priority, start_time, due_time, completed_at, all_day, rrule, ical_uid, ical_data, recurrence_id, created_at, updated_at) FROM stdin;
\.


--
-- Data for Name: calendars; Type: TABLE DATA; Schema: caldav; Owner: -
--

COPY caldav.calendars (id, name, owner_id, description, color, ctag, created_at, updated_at) FROM stdin;
eef1bfe0-edef-4474-b3ca-9ad892ec7f72	Personal	de13d030-b66b-46d0-aeee-75f532b2cef8	\N	\N	0	2026-12-20 01:08:41.239858+00	2026-12-20 01:08:41.239858+00
f9218a61-6710-4bf2-a5ec-a8dfd95a175d	Personal	697ce231-c6c6-421c-84a8-bb9a5cd027cb	\N	\N	0	2026-12-20 01:08:41.485021+00	2026-12-20 01:08:41.485021+00
8e7346e6-80eb-4a41-8619-0ba77adff2fb	Personal	2b9958a0-b3c4-401a-b18e-d8c431513842	\N	\N	0	2026-12-20 01:08:41.597299+00	2026-12-20 01:08:41.597299+00
ab22af13-ad31-4725-b5b9-c856589e0532	up-calendar	de13d030-b66b-46d0-aeee-75f532b2cef8	\N	\N	0	2026-12-20 01:08:41.9476+00	2026-12-20 01:08:41.9476+00
\.


--
-- Data for Name: address_books; Type: TABLE DATA; Schema: carddav; Owner: -
--

COPY carddav.address_books (id, name, owner_id, description, color, ctag, created_at, updated_at) FROM stdin;
a7edae98-1315-4e7d-bced-1f06119170b9	Contacts	de13d030-b66b-46d0-aeee-75f532b2cef8	\N	\N	0	2026-12-20 01:08:41.244964+00	2026-12-20 01:08:41.244964+00
0bf32b4a-1993-4a0a-8f60-08506847632d	Contacts	697ce231-c6c6-421c-84a8-bb9a5cd027cb	\N	\N	0	2026-12-20 01:08:41.487599+00	2026-12-20 01:08:41.487599+00
3aa609e1-e7d9-49e1-84c8-685f71921c61	Contacts	2b9958a0-b3c4-401a-b18e-d8c431513842	\N	\N	0	2026-12-20 01:08:41.598933+00	2026-12-20 01:08:41.598933+00
ef220336-b6a1-4c68-be0f-3fbf30ca988f	up-contacts	de13d030-b66b-46d0-aeee-75f532b2cef8	\N	\N	0	2026-12-20 01:08:41.952841+00	2026-12-20 01:08:41.952841+00
\.


--
-- Data for Name: contact_groups; Type: TABLE DATA; Schema: carddav; Owner: -
--

COPY carddav.contact_groups (id, address_book_id, name, created_at, updated_at) FROM stdin;
\.


--
-- Data for Name: contact_sync_changes; Type: TABLE DATA; Schema: carddav; Owner: -
--

COPY carddav.contact_sync_changes (seq, collection_address_book_id, member_id, member_uid, change_kind, changed_at, xid) FROM stdin;
\.


--
-- Data for Name: contact_sync_watermark; Type: TABLE DATA; Schema: carddav; Owner: -
--

COPY carddav.contact_sync_watermark (collection_address_book_id, low_water_seq, low_water_xid, purged_by_xid) FROM stdin;
\.


--
-- Data for Name: contacts; Type: TABLE DATA; Schema: carddav; Owner: -
--

COPY carddav.contacts (id, address_book_id, uid, full_name, first_name, last_name, nickname, organization, title, notes, photo_url, birthday, anniversary, email, phone, address, vcard, etag, created_at, updated_at) FROM stdin;
\.


--
-- Data for Name: group_memberships; Type: TABLE DATA; Schema: carddav; Owner: -
--

COPY carddav.group_memberships (id, group_id, contact_id, created_at) FROM stdin;
\.


--
-- Data for Name: doc_sessions; Type: TABLE DATA; Schema: collab; Owner: -
--

COPY collab.doc_sessions (file_id, state, state_vector, updates_since_snapshot, last_flushed_content_hash, last_flushed_at, last_activity_at, created_at) FROM stdin;
\.


--
-- Data for Name: faces; Type: TABLE DATA; Schema: faces; Owner: -
--

COPY faces.faces (id, file_id, user_id, person_id, bbox, det_score, quality, embedding, blob_hash, created_at) FROM stdin;
\.


--
-- Data for Name: persons; Type: TABLE DATA; Schema: faces; Owner: -
--

COPY faces.persons (id, user_id, display_name, cover_face_id, is_hidden, created_at, updated_at) FROM stdin;
\.


--
-- Data for Name: recoverable_runs; Type: TABLE DATA; Schema: jobs; Owner: -
--

COPY jobs.recoverable_runs (id, job_name, status, started_at, last_progress_at, completed_at, cursor, stats, params, error_message, error_reason) FROM stdin;
c18a0c06-ab0f-4f51-8b5d-fcdcdc412aba	blobs_consistency	Completed	2026-12-20 01:08:47.342565+00	2026-12-20 01:08:47.418784+00	2026-12-20 01:08:47.418784+00	\\x66633565326234656639323238326638363261353531333234363964653335663365663732383964323331643230653433303931336462366132306466623365	{"gc_driver": "trash_cleanup", "scanned_count": 14, "stalled_count": 0, "repaired_count": 0, "pending_gc_count": 0, "repair_requested": false, "stall_grace_secs": 176400}	{"repair": "false", "total_rows": 14, "progress_kind": "count", "unattended_resume": "true"}	\N	\N
524d3fb2-b047-4085-a151-2cd50e9bf76f	thumb_derived_import	Completed	2026-12-20 01:08:40.571492+00	2026-12-20 01:08:40.649375+00	2026-12-20 01:08:40.649375+00	\N	{"failed": 0, "deleted": 0, "imported": 0, "unverified": 0, "dead_source": 0, "already_present": 0}	{"repair": "true", "total_rows": 0, "progress_kind": "count", "unattended_resume": "false"}	\N	\N
dd5c620f-816c-4f2f-9b60-9e0075207be8	backend_consistency	Completed	2026-12-20 01:08:47.045115+00	2026-12-20 01:08:47.376038+00	2026-12-20 01:08:47.376038+00	\\x	{"deep": true, "scoped": false, "backend": "encrypted", "verified": 14, "scanned_count": 14, "storage_entry": null, "already_queued": 0, "reclaim_parked": 0}	{"deep": "true", "repair": "false", "total_rows": 14, "progress_kind": "approximate", "unattended_resume": "false"}	\N	\N
31cbbaa6-026c-4346-82cb-30f6cc36ea40	thumb_attached_import	Completed	2026-12-20 01:08:40.585451+00	2026-12-20 01:08:40.658282+00	2026-12-20 01:08:40.658282+00	\N	{"failed": 0, "deleted": 0, "imported": 0, "orphaned": 0, "unverified": 0, "already_present": 0}	{"repair": "true", "total_rows": 0, "progress_kind": "count", "unattended_resume": "false"}	\N	\N
5ddf750a-f7e5-4335-9262-26cce4780531	encryption_consistency	Completed	2026-12-20 01:08:47.352667+00	2026-12-20 01:08:47.426837+00	2026-12-20 01:08:47.426837+00	\N	{"entry": "local_enc", "absent": 0, "no_key": 0, "covered": 14, "scanned": 14, "unreadable": 0, "unknown_legacy": 0, "missing_fingerprints": {}}	{"unattended_resume": "true"}	\N	\N
9af7c138-b386-4cea-a6f1-9abb104cf487	transcode_import	Completed	2026-12-20 01:08:40.592106+00	2026-12-20 01:08:40.664202+00	2026-12-20 01:08:40.664202+00	\N	{"failed": 0, "deleted": 0, "imported": 0, "file_gone": 0, "negatives": 0, "unverified": 0, "already_present": 0}	{"repair": "true", "total_rows": 0, "progress_kind": "count", "unattended_resume": "false"}	\N	\N
02442cc2-5127-48c2-9a91-91c3e0145463	files_consistency	Completed	2026-12-20 01:08:47.322453+00	2026-12-20 01:08:47.398175+00	2026-12-20 01:08:47.398175+00	\N	{}	{"total_rows": 6, "progress_kind": "count", "unattended_resume": "true"}	\N	\N
e3787980-2d47-4d33-9eff-a2dd0b0516af	backend_rechunk	Completed	2026-12-20 01:08:40.598095+00	2026-12-20 01:08:40.674524+00	2026-12-20 01:08:40.674524+00	\N	{"failed": 0, "migrated": 0, "freed_bytes": 0}	{"total_rows": 0, "progress_kind": "count", "unattended_resume": "true"}	\N	\N
c051ae2a-45e7-4a79-aa33-c2ed04ebef28	drive_policies_consistency	Completed	2026-12-20 01:08:47.025472+00	2026-12-20 01:08:47.111388+00	2026-12-20 01:08:47.111388+00	\\xe58b4e1bf7b048c08b344154cd5f8f6b	{"links_removed": 0, "scanned_count": 4, "grants_removed": 0, "grants_violating_policy": 0, "shares_violating_policy": 0}	{"repair": "false", "total_rows": 4, "progress_kind": "count", "unattended_resume": "true"}	\N	\N
ee54e144-4dc0-4b67-b087-957c44d6902e	drives_consistency	Completed	2026-12-20 01:08:47.360191+00	2026-12-20 01:08:47.433538+00	2026-12-20 01:08:47.433538+00	\N	{}	{"total_rows": 4, "progress_kind": "count", "unattended_resume": "true"}	\N	\N
2f3b019f-713d-4bad-b080-5b504fd98d6b	manifests_consistency	Completed	2026-12-20 01:08:47.332167+00	2026-12-20 01:08:47.408465+00	2026-12-20 01:08:47.408465+00	\\x66393532656532616336333063653031636436636631343362366237666661316264656130626332663561323934313233356664393861383963363364653134	{"scanned_count": 7, "repaired_count": 0, "repair_requested": false}	{"repair": "false", "total_rows": 7, "progress_kind": "count", "unattended_resume": "true"}	\N	\N
4ec056b9-d6b0-4a31-a57e-1a9819f1c8d6	folders_consistency	Completed	2026-12-20 01:08:47.382772+00	2026-12-20 01:08:47.456361+00	2026-12-20 01:08:47.456361+00	\N	{}	{"total_rows": 7, "progress_kind": "count", "unattended_resume": "true"}	\N	\N
9bb24e4e-3624-47d9-a69d-55a3976b786e	satellites_consistency	Completed	2026-12-20 01:08:47.367292+00	2026-12-20 01:08:47.449452+00	2026-12-20 01:08:47.449452+00	\\x66616374730a636170747572650af48fbfbf0a	{"scanned_count": 4}	{"repair": "false", "total_rows": 3, "progress_kind": "count", "unattended_resume": "true"}	\N	\N
\.


--
-- Data for Name: run_findings; Type: TABLE DATA; Schema: jobs; Owner: -
--

COPY jobs.run_findings (id, run_id, kind, severity, resource_id, detail, created_at) FROM stdin;
\.


--
-- Data for Name: notifications; Type: TABLE DATA; Schema: notif; Owner: -
--

COPY notif.notifications (id, user_id, kind, payload, created_at, read_at) FROM stdin;
404b406a-bd76-4113-9780-e168f3a26e27	2b9958a0-b3c4-401a-b18e-d8c431513842	share_granted	{"role": "viewer", "granter_id": "de13d030-b66b-46d0-aeee-75f532b2cef8", "resource_id": "c98c1b97-369a-451b-90d0-20164a84c4f1", "resource_name": "up-documents", "resource_path": "/up-team-drive/up-documents", "resource_type": "folder"}	2026-12-20 01:08:41.887171+00	\N
e17a5a65-865f-421d-9746-11bdb2592f89	2b9958a0-b3c4-401a-b18e-d8c431513842	share_granted	{"role": "commenter", "granter_id": "de13d030-b66b-46d0-aeee-75f532b2cef8", "resource_id": "ab22af13-ad31-4725-b5b9-c856589e0532", "resource_type": "calendar"}	2026-12-20 01:08:42.030015+00	\N
be42971b-7dd5-455d-9ac2-52c3c1405f6e	697ce231-c6c6-421c-84a8-bb9a5cd027cb	share_granted	{"role": "contributor", "granter_id": "de13d030-b66b-46d0-aeee-75f532b2cef8", "resource_id": "ef220336-b6a1-4c68-be0f-3fbf30ca988f", "resource_type": "address_book"}	2026-12-20 01:08:42.037547+00	\N
6faa968d-201c-4a54-90e9-2c69edffe9e3	2b9958a0-b3c4-401a-b18e-d8c431513842	share_granted	{"role": "viewer", "granter_id": "de13d030-b66b-46d0-aeee-75f532b2cef8", "resource_id": "2a8ad1c8-365e-4ecb-ba2e-57e19db96c31", "resource_type": "playlist"}	2026-12-20 01:08:42.044649+00	\N
a78f0357-c4de-4545-a6f7-49df87e9e72a	697ce231-c6c6-421c-84a8-bb9a5cd027cb	share_granted	{"role": "viewer", "granter_id": "de13d030-b66b-46d0-aeee-75f532b2cef8", "resource_id": "ccbb9c35-a67b-4b55-9b40-527156220c64", "resource_name": "up-group-folder", "resource_path": "/Personal/up-group-folder", "resource_type": "folder"}	2026-12-20 01:08:42.076457+00	\N
\.


--
-- Data for Name: _sqlx_migrations; Type: TABLE DATA; Schema: public; Owner: -
--

COPY public._sqlx_migrations (version, description, installed_on, success, checksum, execution_time) FROM stdin;
20260307000000	initial schema	2026-12-20 01:08:39.73176+00	t	\\x5380f75d447f341841138218921ab1c97e5a3010a8bc51ef8d15e83cd5fdfdc381d5773ad559a34c58a37ec95a8553ce	81992334
20260308000000	audio schema	2026-12-20 01:08:39.815644+00	t	\\x14cee75a1d42211783a4432b5d5ba0dbb07c7618f9d96ed2011644dc386901c46a9f95f049c0b57fb3f673b3bfeaa1ea	13542750
20260414000000	chunk manifests	2026-12-20 01:08:39.829762+00	t	\\xc220790dcddd142d8df2fd369c014ec0579e7f3434502c4840c4304f95ac1559a980b26858fe981824c1ee74a4e0b391	3960542
20260507000000	session family	2026-12-20 01:08:39.834069+00	t	\\x11e058a4742691a9ab489a0d3c368c010ddb3829c1df3495b91f03680a89dbf0b89d47b408c8965745cc1a4cafa99ab7	2336625
20260520000000	rebac access grants	2026-12-20 01:08:39.836759+00	t	\\xc9827fb33f5cd42e1e6b6e7a605c004bd8c5a17613bf3c71658fc443cdb4146d966c7bb7f94e7e80ab0cfe194f298025	5506042
20260526000000	add user image	2026-12-20 01:08:39.843291+00	t	\\x0eac4be1965e168531dbd4a06675e1792b58407216f33f741e44de878a9ea94f4df751438c0653feafb2fcce8efc283e	1875792
20260527000001	files category order	2026-12-20 01:08:39.845473+00	t	\\x640c70b792ffa2a1e81c33ffaa9655d7f9ed7c5604e20cf23ce3c691e61e8afbfd9d5445a009d85dd542ed5dc32623a5	3638459
20260601000000	rebac expiry and perms cleanup	2026-12-20 01:08:39.849502+00	t	\\x2ab3b2107cd9ec0ac11f91d952d40eddf122bf02aa513545091065efcc4ae298bfe211dfae26afc7d690620234bb2a4c	3777292
20260601000001	cleanup recent invalid item ids	2026-12-20 01:08:39.853579+00	t	\\x57bd6ddc9bf791b0a67a36bb4e38c3cd2c06c508f574a9054a0e14b5021b6e5d9601e22839ac66d99198addb8ad6d8d4	2071750
20260612000000	subject groups	2026-12-20 01:08:39.855977+00	t	\\xc7b5b604543119728ed76211b33f29f2469e156d6789673c1289ee04b54a2193470c65a9ba69d9c7511cdeec3d82fba2	14098250
20260612000001	share grant reverse cascade	2026-12-20 01:08:39.870769+00	t	\\x05f72dca3eba88a741027debdb092fe37c537148431af27e126f3bdfb67c467f63db6ef74309082a452e7c1e54c7ec8a	2779834
20260612000002	auth users is external	2026-12-20 01:08:39.87371+00	t	\\x903d0cb2d156cbe2887af7dd58c083675addf3f2af6df634edf05af6564db95fed7b299bd0c737eee7a4ab3a46510a91	3098917
20260612000003	users username email login	2026-12-20 01:08:39.877564+00	t	\\x7d21f1e502d812a2e6b5ab87bea3c0ecb0c1019386ce9e03bdc7043d26eba0f3587295fe6da58b5c4d674cfd8e5d6eaf	1509209
20260612000004	magic link tokens	2026-12-20 01:08:39.879373+00	t	\\x9b78b3f82fd52a075980ea67b03f17623efffca04c26b24a6354b72f6cf4206957f0a725ab223f90314abe08225a20f9	5998417
20260612000005	drop external subject type	2026-12-20 01:08:39.885747+00	t	\\x243f0f050677825b892b80c976241ada30a135d282799cbc38f737574c993269835605c662d4df53e7b874a659b6f231	2452250
20260620000000	username optional no email shape	2026-12-20 01:08:39.888418+00	t	\\x34c70c19aa12bc8939fc2bbc243fef190e5e271316de3d8064d5eac2bd6166ada590c9cb45f2d41c0943a5055e9bb0fc	2124333
20260621000000	magic link request challenge	2026-12-20 01:08:39.890848+00	t	\\x6442b4ff5e0c3ef0bd4c3134a85eb64334afc625c9aecf6ce83e1d11b55e72ad74e29b7d56ce56818a164295d0825238	1153458
20260622000000	auth users email verified at	2026-12-20 01:08:39.892232+00	t	\\xb6dc6157871d68f92fbd561d3f40ae78c4a7636080ab8c7dfaeabeb574686e6c631f8b758db789f0ff90cd1d92bc4464	1424041
20260623000000	users preferred locale	2026-12-20 01:08:39.894009+00	t	\\xf1546365522d3e236511e700f96b26b67e3037991007528cde6ea6cbc9833f7fea30579a789c55b80be4ab32a3f28bab	1644042
20260624000000	users notify on share	2026-12-20 01:08:39.896102+00	t	\\xc46739e1e055e5ba0f4204014538dc9fbd294929f25b8080ec9f5574546953c0d89a8345a7f493f288fc9e12b7413722	1791541
20260625000001	files user size index	2026-12-20 01:08:39.898244+00	t	\\xbd18f9c7e360dd61c956d8e5cb6670fcee541e1df926ca2958110b60ec310c34996813ac39e27285565f41477b86681a	1870917
20260625000002	folder tree modified at	2026-12-20 01:08:39.900472+00	t	\\x573a2a2a70776d7118d2abc50a406b3800ab2fc0e5b395eb0d2c58ec35ae8db2c204d95c5a54f30d98079d830223341a	7355208
20260626000000	tree etag statement triggers	2026-12-20 01:08:39.908137+00	t	\\x265df177e30f5d3cfcdcc5a4299a09cdad8b2c07c2a21ad9ef7c3cc4254ac5b8a9ffcb527f9007ad5843ce68186a8899	5103875
20260627000000	async tree etag queue	2026-12-20 01:08:39.913546+00	t	\\xc0d421301ca0590f64520cbbb484b5baed6f25d203f913f54d2a34ad545c7d85dfa110ec4d92a2bd703e76f519b16abe	3296084
20260628000000	delta upload gin index	2026-12-20 01:08:39.917218+00	t	\\x2c53d369472a8452b7f7fd46c3b470199bbb3b48738aa2101c0d399a66f9d8ed8e92072d4c67e17d7b87f33941387255	1595042
20260701000000	content search index	2026-12-20 01:08:39.919204+00	t	\\x8e454992e0c4163074b11c6d85fce95d57849161726c9f677231226e91133e401702831fc7783bd3d50cc84b257e38fd	4814666
20260702000000	drop dead file indexes	2026-12-20 01:08:39.924406+00	t	\\x36bb7a1278dbc056d39300eeaf9c6ec083171ae27c4eb5a0e9b764f39c917cbc7594f4a4cedce93a6a1782cfda474615	2034833
20260719000000	users search trgm	2026-12-20 01:08:39.927016+00	t	\\xd61548d6433956d4eeb5048ec4db78270abd151bd778a7a0341574225b70f16c1d4bcb8ab6b845d756e72ae8ae32a802	2319750
20260730000000	role grants	2026-12-20 01:08:39.929464+00	t	\\xa2ff5ddb10937b73a30af0bd6df2d7d91f2c0ae706440f045c0f768f5594c1460a58061a69d7645f2f04d6825fde3951	5866584
20260801000000	role grants enum	2026-12-20 01:08:39.93574+00	t	\\x466615cc0738832861d606356c3c62b6211bd868056980a12296887265ada481adb4fc068f0451ab3ec8f3f32b5b4412	4695291
20260801000001	role grants cascade triggers	2026-12-20 01:08:39.940715+00	t	\\xf30bc1dcd4acf749cfec91ab33acba2ba32876b09f5f07a3cc53cf89981ca881b2f145bbccffc0c9c679f30e9100cddd	2471417
20260801000002	drop access grants	2026-12-20 01:08:39.943585+00	t	\\xc05fd1bf5e4a857622cfcba0efaf294086b553bc4e8fb2a53ae6f058412f64b858174e93b86d3445655992d098a0316f	4151167
20260801000003	places geo index	2026-12-20 01:08:39.948095+00	t	\\xeecba9994a20ca6462be7e33d36ad114ccd3db38ad10c3ca734daadd31fa426d5cc9da346e60eb92adba3e862cf38dd4	1974500
20260801000004	faces	2026-12-20 01:08:39.950515+00	t	\\x7b226a51080cc0ccc210332039365099e19d913188234e64d2734cd30f08b74493fcb468e8eb265ea80027dbee531c17	6249750
20260802000000	blob gc grace	2026-12-20 01:08:39.957171+00	t	\\xac8db7e213fd6a8ef60926ba8b57c2bea9d8356485f446e6863f3c1993b95d03bd9ae92ffea9ce9787d30c5faf4361de	2284250
20260802100000	drives schema additive	2026-12-20 01:08:39.959882+00	t	\\x7e57611570b51d392c4b8be1928b3312d16391ae496cefe5f5aabbfb2f08ef2f045533c7c224046ebcc7674bbb7394a5	6905709
20260802100001	drives backfill	2026-12-20 01:08:39.967348+00	t	\\xb75828a5015872028a12ce29f12057be84b4b326d3fb0591282d9ec579787c3634a9f348dd1b03dcfc4ec34c37152f36	7463708
20260802100002	drives not null	2026-12-20 01:08:39.975234+00	t	\\xfd55a850055bf61a078ebd338cf470823023b9d2312aec5d9569a0399fcd4b3fa122615a082af2701c508ea8942a35ed	8220709
20260802100003	tree etag drive id	2026-12-20 01:08:39.983885+00	t	\\xe5f63428975a56fc3cb7301d915d2155db02a34377279410009694f83498eb2226d5287c6a5ee51e7d93948d9f17dc5f	1841041
20260802100004	copy folder tree drive id	2026-12-20 01:08:39.986229+00	t	\\x0a631116e50167f09ceaa7570bf11f943e087169f4e5ed70c10340815e85a0748905078f457aa819aa8bd4b2532c9e9f	2031750
20260803000000	no orphan root folder trigger	2026-12-20 01:08:39.988584+00	t	\\x4fc0309a24562a4e0a6a7223fbeaa1aff139b820963f1755c5dcdd7679600a72273182b8b197e536d3179ed7d68df2b1	2982875
20260804000000	trash items drive id	2026-12-20 01:08:39.991922+00	t	\\x227786443bb4b7daf40a0f3d11779e0c2b0b3864e1dc021191d0499c2d76fcaf7fc7538d0fb76720dfcb1b212014a88b	2292541
20260805000000	external mounts	2026-12-20 01:08:39.994577+00	t	\\x7dd936207bd5a436ce9e86de43b986eefc49727d67409c3eb2d42a35e1201c39e4ca8003d745ebf743d18b28e8791401	4145042
20260806000000	personal drive quota to user envelope	2026-12-20 01:08:39.9991+00	t	\\x6475ff5a67cee1f4e024bb659531f4ee6efa2ac5c866457b1c91073a00330cb4c032542ac8365ba5c69a96815d3b142f	1928292
20260807000000	cascade drive id on folder move	2026-12-20 01:08:40.00136+00	t	\\x413187fbd16488e8313cbd0fda854d60464ce6c345cc6c1959aaafda467755c4830d8719edb1eb00df9472983cb9760a	1688916
20260808000000	copy folder tree cross drive	2026-12-20 01:08:40.003504+00	t	\\x59fab853b030674074f402811cb9a925dfcdf69f677b1b2654fc32299ae3451de5ef91481a0f071d77d8dee739f300bd	1965958
20260825000000	webdav dead properties	2026-12-20 01:08:40.00584+00	t	\\xaafd12cfdfe26239325125a20d6db02637c444bbc9650416bc961b3ec669c0008eb4848d50b547f2aa92665fe1530e90	3683541
20260830000000	cascade path trigger column list fix	2026-12-20 01:08:40.009828+00	t	\\x88d2d6d5c41058beb5986aad2fc25f5bcd8e42bff7480a4ce74526eb6f561efca6f6e23a35d584e3c19f96b9c63d4353	2454958
20260830000001	webdav dead properties resource id rekey	2026-12-20 01:08:40.01264+00	t	\\xc59f610df38cca3890723acf4d14405f4b3c9db755a87095e64e03544489bade26d7486b8995904019638d15b2c0e6e2	4923959
20260830000002	copy dead properties on folder tree	2026-12-20 01:08:40.018219+00	t	\\x5d952c6accd25dc9ac6f0d25acf018fd5ec9d526136c218536641a3f75473b2450c21ebffa7f4d7983dff1d7a7980345	2085750
20260901000000	default personal photo music flags	2026-12-20 01:08:40.020689+00	t	\\xe0d1a903eb16c5f91262cfa259f97d85f2618a8f9d2b17d4fb627305436ace890f6dc6f51c181c02b5bdd5662fdc319d	1407541
20260901000001	files media timeline by drive index	2026-12-20 01:08:40.02248+00	t	\\x18a2d17e43659dc322b17f77ed0ef2b3b2d44c184d91cf3b8c8cf0c89b1cb710593d5ebc5e524561b46814c05176f2f2	1733292
20260901000002	caller group ids function	2026-12-20 01:08:40.0245+00	t	\\x80d3957b2de8b19b77b5ab70c436def25c7d99acc0461cc8f68ca78dbfe902db9398db3d6bf9b9a0af0ee6ff0b685bb1	1444292
20260902000000	files folders user id nullable	2026-12-20 01:08:40.026291+00	t	\\xa71c4fd85a3d605650fc234c901092ada78971407b21e858d892d2e790fedb632df2b1cd049fe104e842a19503093d88	8204292
20260902000001	copy folder tree drop user id	2026-12-20 01:08:40.034895+00	t	\\x236878e1c2b48c8f7820db9c38b9e30a83c93bb3178a310c3a85ee4b3e465c32635ff72a61c908344bc804d21e154a39	1964667
20260903000000	orphan root folder cascade delete guard	2026-12-20 01:08:40.037201+00	t	\\xff932ad1c7b50295da075e980e7e13ae2d71a2e7a7346a5ea514313301753ef3b65fd096877e584a5018cf5efa02d4e1	1435917
20260904000000	drop files folders user id	2026-12-20 01:08:40.039012+00	t	\\xe86286b0dc5143062e2ea914f9c69571079afda61378bcafd217e4381fdfcc70c4410ff5697c32b9d6007de10e9a806d	9568250
20260906000000	role grants calendar address book	2026-12-20 01:08:40.048961+00	t	\\x540a25d62d535b183919da681e0fff65c6958463b3c31be5aaefdae2cee6b0466f34ac32ec535be9a6dd54bf66aa8dd1	2420375
20260906000001	backfill calendar address book role grants	2026-12-20 01:08:40.051895+00	t	\\xc21b8ff053e11b126b82fa5fd45c08837848e8dd92c0f5e01e83776063aace709f62c4ab89a35366bcd05dceb4cbaa1c	3177209
20260906000002	drop legacy share tables	2026-12-20 01:08:40.055366+00	t	\\x1b7a5409501fbf9a8c69d41bbac31ee4ffe71ab3bdbf8f25aa6ba0d2f4289301baf8d0a3e665462f24c0b767647389f9	5718292
20260910000000	role grants playlist	2026-12-20 01:08:40.061498+00	t	\\x919e0d2d961645381160663005df60e392de12bb7e67cbcd9c58595f33694045f3b8e1321fc3d286262c1c1169559b90	2017916
20260910000001	backfill playlist role grants	2026-12-20 01:08:40.063859+00	t	\\x1e95f614286154c8c84a008c62a9f248d0c48db4a4593a22ff933ac0e8e888ed936644712e627044a3511479e61d436a	2296833
20260913000000	users ui preferences	2026-12-20 01:08:40.06653+00	t	\\x667549fad27855316ef85dfcb1e9d9a38f286879f8da2f55e1e88b788a0618da59598d4699b8d65eb8a02db97defd3df	1998375
20260913000001	calendar events recurrence id	2026-12-20 01:08:40.070864+00	t	\\xc6c675fb94929e807d3c99a1abb2e55dbcb8717da693a8e4b0899ab1db149954c25ba23729c485e998babfbd5dca6f6a	2702167
20260916000000	null personal drive quota	2026-12-20 01:08:40.071995+00	t	\\xf64db9cb99aa67b2306c4e152f5c9ffb964fbd76fa6bdb251b19663121b52e1839e57b71324cf14825d25580f721b562	1782417
20260917000000	files folder name index	2026-12-20 01:08:40.074137+00	t	\\x56a60c456324e687da217d8d34791556d649c59a052a492689a3186859f6ae29cc59e720d84f26e76c89cf2aed38558e	1615958
20260918000000	listing lower name indexes	2026-12-20 01:08:40.076084+00	t	\\xe5c51c6130d995e38662fedd6060be949e9a43dfdbad396a9fd881bd8058e50c14e383a170caed24aae4072859f86484	2080958
20260920000000	trash drive partial indexes	2026-12-20 01:08:40.078531+00	t	\\x3509733913387cdd671343826f8cdda36407fe83b17f08007f4212b704b888fbddc58ebc1b810f4053dc1a51d7f0f882	1939208
20260921000000	users created at index	2026-12-20 01:08:40.081806+00	t	\\x577a57c34e679f57cc60be30bd8ef13d1083e439c2528ff0aee7ffcc6c302b07fa9081583d2bceddd55bf33eb834bab5	1333417
20260930000000	jobs recoverable runs	2026-12-20 01:08:40.082477+00	t	\\x7718e826ef1255e26a0b0385ae5ab979f50e709d6ca94849597829463f0f158142204de5e2a21da0d7ee90b22214ca7a	3450750
20260930000001	jobs run findings	2026-12-20 01:08:40.086376+00	t	\\xb0b0f33acd382da94e0863769d9e0bbfed4e18995d95d3797e0c8a37193bc115d3ee3fd55bd58dbfd28e2442c2e9467b	3885541
20261001000000	sessions oidc id token	2026-12-20 01:08:40.090607+00	t	\\x913b662fdd00023089726e2cbfa0ee2887b805016dd1af13f25d524a882a3537f4d0984437a30298f0e267fbdd62cc55	1376375
20261001000001	sessions oidc sid	2026-12-20 01:08:40.092278+00	t	\\x7e4ff5d705b533b3f7955a7c30b0ee20fcfac90ccc460b82bbd9586812a0173b272874f7c546548b262ddc6bd1d194c9	1704458
20261001000002	auth opaque	2026-12-20 01:08:40.094341+00	t	\\x45982b6e3f441904ff33940353a48278bc8213790801b2c3e5e8e6fe0c5b190131a32f3be78c99ca0b0a036c85b5b0cc	2382917
20261005000000	auth opaque per envelope ksf	2026-12-20 01:08:40.097088+00	t	\\x45f7920388b8c13dbebbb83f7045846d8b2accf4150ea3fc5b7d0b9f8f87b64e3e6e1157b8f4c37108c134e79d7dbd68	2066417
20261010000000	federation identity rename	2026-12-20 01:08:40.099488+00	t	\\xde726459cfcf0e333266d1d1d33a9216d1ceb77a5d5e60f2106b4df0df0552e2d8a0fb291acc10c68483d83dd52a6fd9	2700625
20261011000000	users normalized email index	2026-12-20 01:08:40.102513+00	t	\\x5daa53ffff4634e1fa9a9aff7d3ffecc1428915ccc821d6ef468d2385eae8c5a212460b7c265f00b3e88898c01425e19	5579542
20261012000000	sessions dpop jkt	2026-12-20 01:08:40.108528+00	t	\\xa97ae315f3938ce1aab39caa611e07d46e070e9e5017a29f23208f0b131b3cd8c47b3e4a870c8be38e15c0479a8e7482	1654417
20261013000000	sessions origin	2026-12-20 01:08:40.110568+00	t	\\x7beeee898e67b7361644f5e817a0c0521eae33563b998606eb0383eaf889023f0643e78472351ece60984dcabda3db83	1929416
20261014000000	sessions last seen at	2026-12-20 01:08:40.112972+00	t	\\x5e59939605d130bd7da2ab22f9975a78e041cb5cd54974ae1e27773baf429c2028d6d977679ef2c8425410cad39f6935	2084667
20261016000000	copy folder tree manifest refcount	2026-12-20 01:08:40.115352+00	t	\\x137c424bf6af254bef4ae090e1767af329abae388c937af872a94022deb243385863ccdcfcd95b1e1f3cef69bd863e44	2023417
20261017000000	file delete trigger manifest aware	2026-12-20 01:08:40.117735+00	t	\\xc0c6399d2073d240412de0784af4d969e19e293c3f3ca2e17ba33f54c4c8a71a89a6ec373d849c7a807c25df27c35621	1553583
20261017000002	repair existing refcount drift	2026-12-20 01:08:40.119553+00	t	\\xebc80d86f5bc73d83f06b635fae5f5995a4d86a08969c6400776588467a4dd0eecf3a4a278821a1eb3adb285344ae3b3	3547000
20261018000000	content derived blobs	2026-12-20 01:08:40.123505+00	t	\\x9acd10e3e53303368d213a45e64e49f8a8bf8f9f0e80156efee0e905aa453991171277c74afacbd9e47c7ba6422f8aec	3376375
20261019000000	copy file satellites	2026-12-20 01:08:40.127212+00	t	\\xa8d74f282cd0c82890635a85a3702f81922a4e45c2e2bd2b8d4f29ba597893aba1cd836550bcc14b65fa306650c5bc50	2285625
20261020000000	file attached blobs	2026-12-20 01:08:40.129883+00	t	\\x343b0ef5a577495bb2d208d73ffeb7334a33457d88a9f3ac72bcf2326dfc1b6818586354bdf454406820df6a8ca53b29	3840667
20261021000000	file attached blobs decrement trigger	2026-12-20 01:08:40.134114+00	t	\\xadba2201fde649972a521e4da11dc92021825812c720d86dd09ec37e3d8f5caac44fc868f51aa87c58b6e6cb83e23640	1507542
20261022000000	derived variant encodes format	2026-12-20 01:08:40.136005+00	t	\\xf5b0d45e166dbd3f80c24c4b230869c1c8e33620f4df349b0214832ddfe15968954894cabba2420c573b3088a9f35711	1784458
20261023000000	content derived blobs negative rows	2026-12-20 01:08:40.138161+00	t	\\xc80b6ec788c0619eccd58259a62f273743bdaa9460786467fb62839c105fc45b4660f285bc14116621a8a166fcc3e9bb	2000334
20261024000000	nfc name column comments	2026-12-20 01:08:40.140506+00	t	\\x7c9012d9770f04bc9672a43faf3c0f685a7617a5e91ae045c13173406cd08c885392d8936c17b41f3788aa90254d3ce9	1628375
20261025000000	external mount drive visibility	2026-12-20 01:08:40.142496+00	t	\\x05abd2cb65abfdc885358cc10c7ace94e6a6a5525f0215029effd85286be4283032816aac31e9057dc18f96fe2d1416c	1913500
20261026000000	notifications	2026-12-20 01:08:40.144779+00	t	\\x4d001a907ca3fe9d10c8e97e3ce0b7dea98f06713bb4a4b45ebb6b2391463cd80c98e577da727fad7c98e581dc4f87c2	3496667
20261027000000	external not privileged	2026-12-20 01:08:40.148765+00	t	\\x456be418408ae76a31d73a77f2d87f3c08b7063bfedc426e2d127cf98bc19e4d3a40f19bab7837263dad13291f76eb66	2167750
20261028000000	userrole add owner	2026-12-20 01:08:40.151349+00	t	\\xbed07bba43f1c0a38d48d54cbcb3a1bd8b7c38886951e853c2244dabddff52c1266c5fd832c4eb151f60aeb6b287d139	1509792
20261028000001	single owner index	2026-12-20 01:08:40.153146+00	t	\\xb0ee2fb292d2857dfadcf93ce9319d5fccf8fa9efd4bf91d71b015c0ce01033f33fb37679b1b972166f5ea274ae274c7	1912166
20261029000000	caldav vtodo	2026-12-20 01:08:40.159812+00	t	\\x523eaa0a3f4d2e5c64ad07097fe82b5283a0e03f5582fafa8fd9417ea4b1c2af3e65bcf93e292afdd0ba93897c1b03b4	5124917
20261029000001	collab doc sessions	2026-12-20 01:08:40.163505+00	t	\\x935494fa41941e461a1b26c7b48a78711a196455c3525b85c3651d2cdff1b4adb822863db37efa76002a6a3df2b59f43	3419709
20261030000000	drive policy defaults	2026-12-20 01:08:40.164706+00	t	\\x9fbf5339c24eff6fea6b2a197c94c15e316fa80997d8936d1da40b3471d0b3abcc6ba0891a236cac19c5ff2123e5f28b	4430917
20261031000000	pending actions	2026-12-20 01:08:40.169579+00	t	\\x4ec0e594e4c4b55e5bb4d249b3d8723cc3b8199f8bd50eee8afafebadbb502a45e5a1c8bc378354d974ba605168f3584	3356417
20261101000000	jobs run error reason	2026-12-20 01:08:40.173242+00	t	\\x4c7a7139d433f4667bcc0aaab4e3861bd068b4011966168f9c252773f1bacc06044571f0bde89a555646ffbd75d3a6d1	1385959
20261103000000	drop calendar is public	2026-12-20 01:08:40.17498+00	t	\\xadf5cbd68cf717a651fd67b3e156a89b1b7c8d07da2c875a70aa944f58922f9e5f9fe610ff433d418364e70fa34db254	1755125
20261103000001	drop playlist is public	2026-12-20 01:08:40.177107+00	t	\\x4aded3b5f0c291feadd0742d58991d07ee17e50cd015e58fe20bb43084ec729b54bb502d51b4d19e64283ce3c51d02fc	2239917
20261103000002	drop address book is public	2026-12-20 01:08:40.17967+00	t	\\xf2485c3313788485a517953352715c08a7ca1d55ffdbc1e69583f5bb7286c696da498583b740c41b45070f0c5403f3da	1685792
20261103000003	drop playlist shares	2026-12-20 01:08:40.181715+00	t	\\x13f8d0451d77387dc0c9f9c568a64278d439443c0cf7a0079fe9ce28dfa0c87c6de7d9d073f6d18e9fdeea8f51eb9f65	3914041
20261103000004	files media dedup by drive blob index	2026-12-20 01:08:40.185992+00	t	\\x0ddeb6dc80ae3cebeef47e3ccb940f55ebfa9234708cdf8946b250c483b336f58b4e780db7f7d1f215915dcb78d6ad9a	1803458
20261103000005	caller accessible drives function	2026-12-20 01:08:40.188136+00	t	\\xc7fa88e4be7eb6eacb6ece6c137706eb81cba39a28df8695ac9baea585bca380776a1e87b1b6340154f8f916982b222c	1560625
20261103000006	files content modified at	2026-12-20 01:08:40.190105+00	t	\\xa1d4e95f9f3385e8ec036c19145ace0571f9a21b7dc326d50a03f10241122b6429bc2e8c1acb1a6822ab587b6bbba30f	2496667
20261103000007	media sort date content clock	2026-12-20 01:08:40.192907+00	t	\\x2fc024b2d3478e006c6fb415f1986c49e0e8c975638e894b03a279efbe0ecf6325842cc02ca3965aeda4b020b52525bf	2273250
20261103000008	folders content modified at	2026-12-20 01:08:40.19561+00	t	\\x6a68947aabdf67dd0c45a1121e9bfb02484d0d7609d626f130f97da0286fc19286d64f64bd91c670d58e063b49f68b31	3479459
20261103000009	copy folder tree category order	2026-12-20 01:08:40.199426+00	t	\\xdceb39976b01c7b61ad9d847f6af0dfca5150570f68034a9f1276b720d009193bf35f9f054bdf54461c3238a3f96a770	2889333
20261104000000	audio metadata content keyed	2026-12-20 01:08:40.202691+00	t	\\x61e08ba1763db2e10a3674f760d15d77bdcbfcad76758ab59d1dbb6fba242df1ceee5f99c8c7c996f1f7d66b833fee46	5355500
20261105000000	exif metadata content keyed	2026-12-20 01:08:40.208297+00	t	\\xef4adb71f32392214caaf32aab2346f04936e99eb69919a1342a7de6034cdf8bcbb8426f117eacb70f18283dea27ff4c	4994834
20261106000000	share download limits	2026-12-20 01:08:40.213728+00	t	\\x4cc676f18f2b04723d754524515d27467ea5e0fa40ce61e8defa09953879682f9483347dcf954ec8b7c9c66491bcd7ef	1901334
20261107000000	subject group members added by set null	2026-12-20 01:08:40.216175+00	t	\\x4a30c6b994bde6aba6994561bfef2c234d42a644ab2c0cb1aed0b5d8dd0e1b3a8c2b57db11060d4803790963c6ed6106	3277250
20261107000001	tree etag immediate folder bumps	2026-12-20 01:08:40.219916+00	t	\\x86027a26189e15a91e5b88b05448f4847f72c7308bfbcae2c3601db504cf64973985383da4a1b7fb9e529eaf8736f6d3	1839750
20261110000000	file content provenance and touches	2026-12-20 01:08:40.222079+00	t	\\xa4b4fb9ab41fbe171802b80842f2db491b92b75e72eea9da3bd64e50ce469b5839ad24586d35440b083c529a33a43455	7911750
20261111000000	copy preserves content provenance	2026-12-20 01:08:40.230442+00	t	\\x8d80c7702b00caf7fbf90fbb4837cb7f0983c77f462bfe2592761fba50b95f6bea0ed6818f824af3430fdc6c53d68590	1928750
20261118000000	chunk manifests referenced at	2026-12-20 01:08:40.232779+00	t	\\x26ad21602ad84cf3ed3a6b59944470c3d22d1990e4e004bf585f14fcbd7f078d4d2112f129340a1975518ff097429c60	2142125
20261121000000	users sessions valid from	2026-12-20 01:08:40.235291+00	t	\\x9327429e24e908eaaf6a86f024481730db791c87ea7b63287559f482ea8eea250a636b8de28c4cb0ceacac5a750b55db	1531875
20261121000001	sessions revoked at	2026-12-20 01:08:40.237098+00	t	\\xade8a09c3f59237ac458798b86eee6d7601dd59e38a19e6e6fbada28378bc2eefe4e794a0ea64d453e8f8b6740260044	1515792
20261121000002	sessions ip columns	2026-12-20 01:08:40.239007+00	t	\\x11bc947d6598b04aa53d38be6b489cc7d10217496c13635cc25edf4c727dc0270c186627ec30419408e6afb4075e1dfe	2031459
20261126000000	folder sync changes	2026-12-20 01:08:40.241502+00	t	\\xf5a7a41673592627e125971e877f816d2338a1325abad6b2626ac43fc79160ae607a6896987aeb377997e8d1a9dfe016	5267958
20261126000001	calendar sync changes	2026-12-20 01:08:40.2472+00	t	\\x92bea7764bee590020d824199e2c1e2f41b4d0f39271a7ef0d380e278b15711e05f036d4745d13ed62b1cf3ab7fc8cd7	4341541
20261126000002	contact sync changes	2026-12-20 01:08:40.25189+00	t	\\xdc783583271dd8c51881a82b539a455f28a3028faf480ff648955655355e11e8b08fef5b6686cecfba2095d5ccb33df7	4191917
20261126000003	calendar todo sync changes	2026-12-20 01:08:40.256534+00	t	\\xfccc348697afef33b6c40f0f2668f99efd7f960addf62952f86415231109dd8a1e137788db0f23834c99b8645614bb85	1679583
20261126000004	sync changes commit order	2026-12-20 01:08:40.258565+00	t	\\xf14da9e86b4abc2563aa2f80f72eb4da19bdd9c11125baee695ee345d75ab7c348ade6f03a7f0be6fb61f330fb742a4d	4044417
20261126000005	sync changes rename	2026-12-20 01:08:40.262993+00	t	\\x5682c5987eddbe68c30898cea40f9db63eee364783d2cd3939c37e399132cd7e78f6e19a6ef7ee0537d52750f6064bc5	1773833
20261127080000	credential scopes to areas	2026-12-20 01:08:40.265179+00	t	\\x69a1d113ccdfb51fb95465fb2f4b2031f3efa84b883a882a578f80a396e1da4aaf91feb8829e10459e5b5551903b1c89	2889500
20261127090000	repair legacy all scope	2026-12-20 01:08:40.268391+00	t	\\x02e72dc543cdcee80d9f547604b0f041a6d814a2f13f6a53edbda1700865e12517af61a003eb808cddaf065e0c467b13	1511083
20261129120000	repair nc mint all scope	2026-12-20 01:08:40.270281+00	t	\\xa322342962a4311acbcacd6662ea32d56c3dec58a934b2e5427d1d52d064b38bb40a1f24b229ae055c1046676e03e5f8	1605416
20261129130000	app password lifecycle	2026-12-20 01:08:40.272175+00	t	\\xa98e3e645c65bd4861cc8caf202cd8461e94b316b0a020f628d7c1742e508323aee30835c0ec37774aabad01ac727871	2621708
20261130120000	magic link pending flow	2026-12-20 01:08:40.275199+00	t	\\x46921301e5e8f78eeb71d317c7d65acde638464e9393a816245421134553b9e08258b301e75a691822a763666c4fc66f	1695334
20261130140000	user image source	2026-12-20 01:08:40.277212+00	t	\\x1d397b6acc90a8b5c8dcddc5445f62e976a456fefdfa02f39694db8d4a3616e48ee2b1cc6a76bd91bb14f75bcc3b9ee8	2154958
20261205120000	users last seen	2026-12-20 01:08:40.279745+00	t	\\x2ee0c63e9eea846db437c14fc4513a9a602f587042f48a34caa361deb8f35733a547186bf0f47e070e487d13232b5378	1595375
20261212200000	scope namespace to enoiko	2026-12-20 01:08:40.281683+00	t	\\x086cfc5101feb171096d2c8f2d3b56a44a0d8c41ba9b527a47a026e9611be108a346967e11e81f254922a4dfe41cc5af	2151583
20261213120000	admin sso preprovision	2026-12-20 01:08:40.284229+00	t	\\x45e8754d59061bcbb4eeb232a4aa60add5ee5e12196264253562f0ea30a55d868cdb5e248c542c63918a827a6e68afce	1911708
20261214120000	favorites recent cleanup queue	2026-12-20 01:08:40.286513+00	t	\\xba016c52c13e1b8cdafcf31695d8155e8d560d054fed0bfe03c5fb5c2ca62ed62ec683d2d1a32537054b3e68365a00a1	2939791
20261215120000	blobs stored bytes	2026-12-20 01:08:40.289762+00	t	\\x41c7e09373df73b0b9f052578d841b6a76e5ecdd541013203482224ed3cedb3c621c23f2f64f6098d17381e276756c34	1514250
\.


--
-- Data for Name: blob_extracted_text; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.blob_extracted_text (blob_hash, text, status, extractor, extracted_at) FROM stdin;
f952ee2ac630ce01cd6cf143b6b7ffa1bdea0bc2f5a2941235fd98a89c63de14	Hello from Enoiko's Hurl tests.	ok	rust-native-1	2026-12-20 01:08:41.984421+00
b310b3a554d4b5b6c9ce71b875b705ca47432bb8efd9ff17663a3e4732ac4305	\N	empty	rust-native-1	2026-12-20 01:08:41.986497+00
81dfe93b01f8e5f1fb7fdbfb6cf83d8cc9902de1df111dc2d50933ef2e00a939	ContentIndexCanaryXyzzy2026Drive — this phrase is intentionally distinctive so that searches in the Tantivy content index can locate it unambiguously across test runs. Used by tests/api/search_basic.hurl to verify cross-drive content-search isolation (docs/plan/drive.md §11). Do not include this phrase in any other fixture.	ok	rust-native-1	2026-12-20 01:08:41.988438+00
\.


--
-- Data for Name: blobs; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.blobs (hash, size, ref_count, content_type, created_at, orphaned_at, stored_bytes) FROM stdin;
f952ee2ac630ce01cd6cf143b6b7ffa1bdea0bc2f5a2941235fd98a89c63de14	32	1	\N	2026-12-20 01:08:41.697318+00	\N	75
b310b3a554d4b5b6c9ce71b875b705ca47432bb8efd9ff17663a3e4732ac4305	449	1	\N	2026-12-20 01:08:41.72823+00	\N	492
b9104d26e0d78bc7ea3b6e4bd36c5a6a4b3aa09806e4a8a654d131e1cf3cbc1e	95441	1	\N	2026-12-20 01:08:41.82151+00	\N	95484
fc5e2b4ef92282f862a55132469de35f3ef7289d231d20e430913db6a20dfb3e	122538	1	\N	2026-12-20 01:08:41.82151+00	\N	122581
5f970e1a0b79849f60c3baade8853266fcc9adc2ec4e9ae55a445efc2e442197	212528	1	\N	2026-12-20 01:08:41.82151+00	\N	212571
4f0aa6f051e8b8cb09394a3f46eb53f881000280837b6290cc8b28a5bd446db2	205914	1	\N	2026-12-20 01:08:41.82151+00	\N	205957
62ddddfc523f86fba93fbde5a0cd695d97319144cd7969370178330d1b0b8db7	298903	1	\N	2026-12-20 01:08:41.82151+00	\N	298946
a94e694ea270b049ca1114d8020465e8c0c53f90bc1d97e672c34f270586d233	331425	1	\N	2026-12-20 01:08:41.82151+00	\N	331468
8b0914a6d364f5721d3866a032cb06bcc579f753267a1c1780090e56efcf79ec	705335	1	\N	2026-12-20 01:08:41.82151+00	\N	705378
ab4d66bbb58f235b7d81e654f5fbb5ee65aa42ba1589a9e13b64d6f83c0ac418	788569	1	\N	2026-12-20 01:08:41.82151+00	\N	788612
af17f03eecb3bd5c2d34e3afb7fd0f1005e92375c8b9e52b6ca4f691f6200db3	4781	1	\N	2026-12-20 01:08:41.838725+00	\N	4824
0db67ab2db983ff9f3e683e1feedaaf6408b4388e59226b293fbca8355a461e8	132	1	\N	2026-12-20 01:08:41.869182+00	\N	175
81dfe93b01f8e5f1fb7fdbfb6cf83d8cc9902de1df111dc2d50933ef2e00a939	329	1	\N	2026-12-20 01:08:41.87146+00	\N	372
d671627d82c5dbcea85a6aaf32fc466a2afbb60ec29e04978222715c70dccd05	372	1	\N	2026-12-20 01:08:41.881383+00	\N	415
\.


--
-- Data for Name: chunk_manifests; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.chunk_manifests (file_hash, chunk_hashes, chunk_sizes, total_size, chunk_count, content_type, ref_count, created_at, referenced_at) FROM stdin;
f952ee2ac630ce01cd6cf143b6b7ffa1bdea0bc2f5a2941235fd98a89c63de14	{f952ee2ac630ce01cd6cf143b6b7ffa1bdea0bc2f5a2941235fd98a89c63de14}	{32}	32	1	text/plain	2	2026-12-20 01:08:41.698257+00	2026-12-20 01:08:41.714209+00
b310b3a554d4b5b6c9ce71b875b705ca47432bb8efd9ff17663a3e4732ac4305	{b310b3a554d4b5b6c9ce71b875b705ca47432bb8efd9ff17663a3e4732ac4305}	{449}	449	1	application/pdf	1	2026-12-20 01:08:41.728716+00	2026-12-20 01:08:41.728716+00
95d42b25a2d39f24f1b2f38bf1b947d4ec74201271a98ea0e76a9cea421eff80	{4f0aa6f051e8b8cb09394a3f46eb53f881000280837b6290cc8b28a5bd446db2,5f970e1a0b79849f60c3baade8853266fcc9adc2ec4e9ae55a445efc2e442197,62ddddfc523f86fba93fbde5a0cd695d97319144cd7969370178330d1b0b8db7,ab4d66bbb58f235b7d81e654f5fbb5ee65aa42ba1589a9e13b64d6f83c0ac418,b9104d26e0d78bc7ea3b6e4bd36c5a6a4b3aa09806e4a8a654d131e1cf3cbc1e,8b0914a6d364f5721d3866a032cb06bcc579f753267a1c1780090e56efcf79ec,a94e694ea270b049ca1114d8020465e8c0c53f90bc1d97e672c34f270586d233,fc5e2b4ef92282f862a55132469de35f3ef7289d231d20e430913db6a20dfb3e}	{205914,212528,298903,788569,95441,705335,331425,122538}	2760653	8	video/mp4	1	2026-12-20 01:08:41.822505+00	2026-12-20 01:08:41.822505+00
af17f03eecb3bd5c2d34e3afb7fd0f1005e92375c8b9e52b6ca4f691f6200db3	{af17f03eecb3bd5c2d34e3afb7fd0f1005e92375c8b9e52b6ca4f691f6200db3}	{4781}	4781	1	image/png	1	2026-12-20 01:08:41.839295+00	2026-12-20 01:08:41.839295+00
0db67ab2db983ff9f3e683e1feedaaf6408b4388e59226b293fbca8355a461e8	{0db67ab2db983ff9f3e683e1feedaaf6408b4388e59226b293fbca8355a461e8}	{132}	132	1	image/webp	1	2026-12-20 01:08:41.870054+00	2026-12-20 01:08:41.870054+00
81dfe93b01f8e5f1fb7fdbfb6cf83d8cc9902de1df111dc2d50933ef2e00a939	{81dfe93b01f8e5f1fb7fdbfb6cf83d8cc9902de1df111dc2d50933ef2e00a939}	{329}	329	1	text/plain	1	2026-12-20 01:08:41.872112+00	2026-12-20 01:08:41.872112+00
d671627d82c5dbcea85a6aaf32fc466a2afbb60ec29e04978222715c70dccd05	{d671627d82c5dbcea85a6aaf32fc466a2afbb60ec29e04978222715c70dccd05}	{372}	372	1	image/webp	2	2026-12-20 01:08:41.882408+00	2026-12-20 01:08:41.885964+00
\.


--
-- Data for Name: content_derived_blobs; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.content_derived_blobs (source_hash, kind, variant, blob_hash, content_type, created_at) FROM stdin;
af17f03eecb3bd5c2d34e3afb7fd0f1005e92375c8b9e52b6ca4f691f6200db3	thumbnail	icon.webp	0db67ab2db983ff9f3e683e1feedaaf6408b4388e59226b293fbca8355a461e8	image/webp	2026-12-20 01:08:41.87107+00
af17f03eecb3bd5c2d34e3afb7fd0f1005e92375c8b9e52b6ca4f691f6200db3	thumbnail	preview.webp	d671627d82c5dbcea85a6aaf32fc466a2afbb60ec29e04978222715c70dccd05	image/webp	2026-12-20 01:08:41.883446+00
af17f03eecb3bd5c2d34e3afb7fd0f1005e92375c8b9e52b6ca4f691f6200db3	thumbnail	large.webp	d671627d82c5dbcea85a6aaf32fc466a2afbb60ec29e04978222715c70dccd05	image/webp	2026-12-20 01:08:41.888173+00
\.


--
-- Data for Name: content_metadata; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.content_metadata (source_hash, created_at, latitude, longitude, camera_make, camera_model, orientation, width, height, extracted_at, updated_at) FROM stdin;
b310b3a554d4b5b6c9ce71b875b705ca47432bb8efd9ff17663a3e4732ac4305	2019-03-04 10:22:00+00	\N	\N	\N	\N	\N	\N	\N	2026-12-20 01:08:41.738354+00	2026-12-20 01:08:41.738354+00
\.


--
-- Data for Name: drive_policy_defaults; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.drive_policy_defaults (kind, policies, updated_at, updated_by) FROM stdin;
personal	{"include_in_music_index": true, "include_in_photo_index": true}	2026-12-20 01:08:40.164706+00	\N
shared	{}	2026-12-20 01:08:40.164706+00	\N
\.


--
-- Data for Name: drives; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.drives (id, kind, default_for_user, root_folder_id, quota_bytes, used_bytes, policies, created_at, updated_at) FROM stdin;
d8b73e3c-e29c-403a-9112-ba50ec6ed81f	personal	697ce231-c6c6-421c-84a8-bb9a5cd027cb	c80147fc-295a-4dce-9089-70cbc03a5b15	\N	0	{}	2026-12-20 01:08:41.542971+00	2026-12-20 01:08:41.542971+00
e58b4e1b-f7b0-48c0-8b34-4154cd5f8f6b	personal	2b9958a0-b3c4-401a-b18e-d8c431513842	f20052a5-2087-4a2a-827f-5f8d3a8f4526	\N	0	{}	2026-12-20 01:08:41.661466+00	2026-12-20 01:08:41.661466+00
2ddb082c-8a6a-4250-94b9-0b32d636ef01	personal	de13d030-b66b-46d0-aeee-75f532b2cef8	399f546b-74d9-4afe-9927-d3052f27eb51	\N	2765947	{}	2026-12-20 01:08:41.300221+00	2026-12-20 01:08:41.842865+00
2bc81144-2f61-416f-83c2-a9e93ccaa419	shared	\N	7c683363-2a5d-4207-bb06-bac344d4f09d	10737418240	329	{}	2026-12-20 01:08:41.845831+00	2026-12-20 01:08:41.875692+00
\.


--
-- Data for Name: external_mounts; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.external_mounts (id, mount_folder_id, kind, config, name, owner_id, read_only, visibility, created_at, updated_at) FROM stdin;
\.


--
-- Data for Name: file_attached_blobs; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.file_attached_blobs (file_id, kind, variant, blob_hash, content_type, uploaded_by, created_at) FROM stdin;
\.


--
-- Data for Name: file_content_touches; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.file_content_touches (file_id, user_id, touched_at) FROM stdin;
dd68f500-c5cb-4be2-9190-fd09a6e97805	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.703018+00
1c696134-19e1-4f35-bb24-c91929746f32	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.717799+00
351a5109-c8cf-4841-a455-c5924aec05a9	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.731215+00
2cf9bacf-0b1f-4c05-9b20-e2edd15aa598	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.824655+00
d8ab3306-a2f0-4918-92b8-b45c9b624c56	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.840977+00
9257fa10-e6a5-4d9b-840a-584ac399b9b1	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.874032+00
\.


--
-- Data for Name: files; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.files (id, name, folder_id, blob_hash, size, mime_type, is_trashed, trashed_at, original_folder_id, created_at, updated_at, media_sort_date, category_order, drive_id, created_by, updated_by, content_modified_at, content_modified_by) FROM stdin;
dd68f500-c5cb-4be2-9190-fd09a6e97805	hello.txt	4b706237-fce5-40dd-a62a-8f9320235e0a	f952ee2ac630ce01cd6cf143b6b7ffa1bdea0bc2f5a2941235fd98a89c63de14	32	text/plain	f	\N	\N	2026-12-20 01:08:41.703018+00	2026-12-20 01:08:41.703018+00	2026-12-20 01:08:41.703018+00	1100	2ddb082c-8a6a-4250-94b9-0b32d636ef01	de13d030-b66b-46d0-aeee-75f532b2cef8	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.703018+00	de13d030-b66b-46d0-aeee-75f532b2cef8
1c696134-19e1-4f35-bb24-c91929746f32	hello-copy.txt	4b706237-fce5-40dd-a62a-8f9320235e0a	f952ee2ac630ce01cd6cf143b6b7ffa1bdea0bc2f5a2941235fd98a89c63de14	32	text/plain	f	\N	\N	2026-12-20 01:08:41.717799+00	2026-12-20 01:08:41.717799+00	2026-12-20 01:08:41.717799+00	1100	2ddb082c-8a6a-4250-94b9-0b32d636ef01	de13d030-b66b-46d0-aeee-75f532b2cef8	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.717799+00	de13d030-b66b-46d0-aeee-75f532b2cef8
351a5109-c8cf-4841-a455-c5924aec05a9	doc-date.pdf	4b706237-fce5-40dd-a62a-8f9320235e0a	b310b3a554d4b5b6c9ce71b875b705ca47432bb8efd9ff17663a3e4732ac4305	449	application/pdf	f	\N	\N	2026-12-20 01:08:41.731215+00	2026-12-20 01:08:41.731215+00	2026-12-20 01:08:41.731215+00	400	2ddb082c-8a6a-4250-94b9-0b32d636ef01	de13d030-b66b-46d0-aeee-75f532b2cef8	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.731215+00	de13d030-b66b-46d0-aeee-75f532b2cef8
2cf9bacf-0b1f-4c05-9b20-e2edd15aa598	free_video_over_1MB.mp4	4b706237-fce5-40dd-a62a-8f9320235e0a	95d42b25a2d39f24f1b2f38bf1b947d4ec74201271a98ea0e76a9cea421eff80	2760653	video/mp4	f	\N	\N	2026-12-20 01:08:41.824655+00	2026-12-20 01:08:41.824655+00	2026-12-20 01:08:41.824655+00	200	2ddb082c-8a6a-4250-94b9-0b32d636ef01	de13d030-b66b-46d0-aeee-75f532b2cef8	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.824655+00	de13d030-b66b-46d0-aeee-75f532b2cef8
d8ab3306-a2f0-4918-92b8-b45c9b624c56	blue-image.png	4b706237-fce5-40dd-a62a-8f9320235e0a	af17f03eecb3bd5c2d34e3afb7fd0f1005e92375c8b9e52b6ca4f691f6200db3	4781	image/png	f	\N	\N	2026-12-20 01:08:41.840977+00	2026-12-20 01:08:41.840977+00	2026-12-20 01:08:41.840977+00	100	2ddb082c-8a6a-4250-94b9-0b32d636ef01	de13d030-b66b-46d0-aeee-75f532b2cef8	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.840977+00	de13d030-b66b-46d0-aeee-75f532b2cef8
9257fa10-e6a5-4d9b-840a-584ac399b9b1	content-canary.txt	c98c1b97-369a-451b-90d0-20164a84c4f1	81dfe93b01f8e5f1fb7fdbfb6cf83d8cc9902de1df111dc2d50933ef2e00a939	329	text/plain	f	\N	\N	2026-12-20 01:08:41.874032+00	2026-12-20 01:08:41.874032+00	2026-12-20 01:08:41.874032+00	1100	2bc81144-2f61-416f-83c2-a9e93ccaa419	de13d030-b66b-46d0-aeee-75f532b2cef8	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.874032+00	de13d030-b66b-46d0-aeee-75f532b2cef8
\.


--
-- Data for Name: folder_sync_changes; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.folder_sync_changes (seq, collection_folder_id, member_type, member_id, member_href_name, change_kind, changed_at, xid) FROM stdin;
1	399f546b-74d9-4afe-9927-d3052f27eb51	folder	4b706237-fce5-40dd-a62a-8f9320235e0a	up-home-docs	created	2026-12-20 01:08:41.681433+00	1082
2	4b706237-fce5-40dd-a62a-8f9320235e0a	file	dd68f500-c5cb-4be2-9190-fd09a6e97805	hello.txt	created	2026-12-20 01:08:41.703018+00	1085
3	4b706237-fce5-40dd-a62a-8f9320235e0a	file	1c696134-19e1-4f35-bb24-c91929746f32	hello-copy.txt	created	2026-12-20 01:08:41.717799+00	1092
4	4b706237-fce5-40dd-a62a-8f9320235e0a	file	351a5109-c8cf-4841-a455-c5924aec05a9	doc-date.pdf	created	2026-12-20 01:08:41.731215+00	1098
5	4b706237-fce5-40dd-a62a-8f9320235e0a	file	2cf9bacf-0b1f-4c05-9b20-e2edd15aa598	free_video_over_1MB.mp4	created	2026-12-20 01:08:41.824655+00	1105
6	4b706237-fce5-40dd-a62a-8f9320235e0a	file	d8ab3306-a2f0-4918-92b8-b45c9b624c56	blue-image.png	created	2026-12-20 01:08:41.840977+00	1111
7	7c683363-2a5d-4207-bb06-bac344d4f09d	folder	c98c1b97-369a-451b-90d0-20164a84c4f1	up-documents	created	2026-12-20 01:08:41.857779+00	1116
8	c98c1b97-369a-451b-90d0-20164a84c4f1	file	9257fa10-e6a5-4d9b-840a-584ac399b9b1	content-canary.txt	created	2026-12-20 01:08:41.874032+00	1122
9	399f546b-74d9-4afe-9927-d3052f27eb51	folder	ccbb9c35-a67b-4b55-9b40-527156220c64	up-group-folder	created	2026-12-20 01:08:42.04909+00	1157
\.


--
-- Data for Name: folder_sync_watermark; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.folder_sync_watermark (collection_folder_id, low_water_seq, low_water_xid, purged_by_xid) FROM stdin;
\.


--
-- Data for Name: folders; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.folders (id, name, parent_id, path, lpath, is_trashed, trashed_at, original_parent_id, created_at, updated_at, tree_modified_at, drive_id, created_by, updated_by, content_modified_at) FROM stdin;
c80147fc-295a-4dce-9089-70cbc03a5b15	Personal	\N	Personal	c80147fc_295a_4dce_9089_70cbc03a5b15	f	\N	\N	2026-12-20 01:08:41.542971+00	2026-12-20 01:08:41.542971+00	2026-12-20 01:08:41.542971+00	d8b73e3c-e29c-403a-9112-ba50ec6ed81f	697ce231-c6c6-421c-84a8-bb9a5cd027cb	697ce231-c6c6-421c-84a8-bb9a5cd027cb	2026-12-20 01:08:41.542971+00
f20052a5-2087-4a2a-827f-5f8d3a8f4526	Personal	\N	Personal	f20052a5_2087_4a2a_827f_5f8d3a8f4526	f	\N	\N	2026-12-20 01:08:41.661466+00	2026-12-20 01:08:41.661466+00	2026-12-20 01:08:41.661466+00	e58b4e1b-f7b0-48c0-8b34-4154cd5f8f6b	2b9958a0-b3c4-401a-b18e-d8c431513842	2b9958a0-b3c4-401a-b18e-d8c431513842	2026-12-20 01:08:41.661466+00
4b706237-fce5-40dd-a62a-8f9320235e0a	up-home-docs	399f546b-74d9-4afe-9927-d3052f27eb51	Personal/up-home-docs	399f546b_74d9_4afe_9927_d3052f27eb51.4b706237_fce5_40dd_a62a_8f9320235e0a	f	\N	\N	2026-12-20 01:08:41.681433+00	2026-12-20 01:08:41.681433+00	2026-12-20 01:08:42.681433+00	2ddb082c-8a6a-4250-94b9-0b32d636ef01	de13d030-b66b-46d0-aeee-75f532b2cef8	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.840977+00
7c683363-2a5d-4207-bb06-bac344d4f09d	up-team-drive	\N	up-team-drive	7c683363_2a5d_4207_bb06_bac344d4f09d	f	\N	\N	2026-12-20 01:08:41.845831+00	2026-12-20 01:08:41.845831+00	2026-12-20 01:08:43.845831+00	2bc81144-2f61-416f-83c2-a9e93ccaa419	de13d030-b66b-46d0-aeee-75f532b2cef8	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.857779+00
c98c1b97-369a-451b-90d0-20164a84c4f1	up-documents	7c683363-2a5d-4207-bb06-bac344d4f09d	up-team-drive/up-documents	7c683363_2a5d_4207_bb06_bac344d4f09d.c98c1b97_369a_451b_90d0_20164a84c4f1	f	\N	\N	2026-12-20 01:08:41.857779+00	2026-12-20 01:08:41.857779+00	2026-12-20 01:08:42.857779+00	2bc81144-2f61-416f-83c2-a9e93ccaa419	de13d030-b66b-46d0-aeee-75f532b2cef8	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.874032+00
ccbb9c35-a67b-4b55-9b40-527156220c64	up-group-folder	399f546b-74d9-4afe-9927-d3052f27eb51	Personal/up-group-folder	399f546b_74d9_4afe_9927_d3052f27eb51.ccbb9c35_a67b_4b55_9b40_527156220c64	f	\N	\N	2026-12-20 01:08:42.04909+00	2026-12-20 01:08:42.04909+00	2026-12-20 01:08:42.04909+00	2ddb082c-8a6a-4250-94b9-0b32d636ef01	de13d030-b66b-46d0-aeee-75f532b2cef8	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:42.04909+00
399f546b-74d9-4afe-9927-d3052f27eb51	Personal	\N	Personal	399f546b_74d9_4afe_9927_d3052f27eb51	f	\N	\N	2026-12-20 01:08:41.300221+00	2026-12-20 01:08:41.300221+00	2026-12-20 01:08:44.300221+00	2ddb082c-8a6a-4250-94b9-0b32d636ef01	de13d030-b66b-46d0-aeee-75f532b2cef8	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:42.04909+00
\.


--
-- Data for Name: nextcloud_object_ids; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.nextcloud_object_ids (id, object_type, object_id) FROM stdin;
1	file	d8ab3306-a2f0-4918-92b8-b45c9b624c56
2	file	351a5109-c8cf-4841-a455-c5924aec05a9
3	file	2cf9bacf-0b1f-4c05-9b20-e2edd15aa598
4	file	1c696134-19e1-4f35-bb24-c91929746f32
5	file	dd68f500-c5cb-4be2-9190-fd09a6e97805
\.


--
-- Data for Name: pending_actions; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.pending_actions (hash, action, object, entry_name, size_bytes, requested_at, attempts, last_attempt_at, last_error, parked_at) FROM stdin;
\.


--
-- Data for Name: role_grants; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.role_grants (id, subject_type, subject_id, resource_type, resource_id, role, granted_by, granted_at, expires_at) FROM stdin;
72a0fef8-ea2a-4920-8ca0-51483248bb2b	user	de13d030-b66b-46d0-aeee-75f532b2cef8	calendar	eef1bfe0-edef-4474-b3ca-9ad892ec7f72	owner	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.311858+00	\N
6f048c43-9139-4ff2-b6dd-fc7f3c4199ad	user	de13d030-b66b-46d0-aeee-75f532b2cef8	address_book	a7edae98-1315-4e7d-bced-1f06119170b9	owner	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.316299+00	\N
f4411204-3d70-425f-b6cd-5be1bc78bc46	user	697ce231-c6c6-421c-84a8-bb9a5cd027cb	calendar	f9218a61-6710-4bf2-a5ec-a8dfd95a175d	owner	697ce231-c6c6-421c-84a8-bb9a5cd027cb	2026-12-20 01:08:41.555362+00	\N
ab0fcdac-edca-40b7-8deb-b6b17a48c61e	user	697ce231-c6c6-421c-84a8-bb9a5cd027cb	address_book	0bf32b4a-1993-4a0a-8f60-08506847632d	owner	697ce231-c6c6-421c-84a8-bb9a5cd027cb	2026-12-20 01:08:41.558497+00	\N
b083da03-f7bc-4395-971d-e1ddda0d61d5	user	2b9958a0-b3c4-401a-b18e-d8c431513842	calendar	8e7346e6-80eb-4a41-8619-0ba77adff2fb	owner	2b9958a0-b3c4-401a-b18e-d8c431513842	2026-12-20 01:08:41.667301+00	\N
1a827070-9947-4fe1-9e1d-785ac21091bc	user	2b9958a0-b3c4-401a-b18e-d8c431513842	address_book	3aa609e1-e7d9-49e1-84c8-685f71921c61	owner	2b9958a0-b3c4-401a-b18e-d8c431513842	2026-12-20 01:08:41.668969+00	\N
4a3d81a7-f28c-41e9-9b4b-c80e0cdc9bbe	user	de13d030-b66b-46d0-aeee-75f532b2cef8	drive	2bc81144-2f61-416f-83c2-a9e93ccaa419	owner	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.845831+00	\N
447d3b67-efc6-4c9c-a782-50c094ae9d46	user	697ce231-c6c6-421c-84a8-bb9a5cd027cb	drive	2bc81144-2f61-416f-83c2-a9e93ccaa419	editor	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.88025+00	\N
51b0cd4f-ac13-4153-ab2e-f5e123ea7d57	user	2b9958a0-b3c4-401a-b18e-d8c431513842	folder	c98c1b97-369a-451b-90d0-20164a84c4f1	viewer	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.884788+00	\N
b66a9614-f769-4648-ab83-57194d8915f9	token	458bb4e8-62ce-464f-bc67-a54e216d279c	file	d8ab3306-a2f0-4918-92b8-b45c9b624c56	viewer	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.897318+00	\N
8d660a9e-573b-420e-893d-4f4390aa9796	token	5dc88dd1-8cbc-4240-a056-a3047ab8477b	file	2cf9bacf-0b1f-4c05-9b20-e2edd15aa598	viewer	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:42.013374+00	\N
98f9df68-5b33-4ee1-a902-8ad0599f661e	user	de13d030-b66b-46d0-aeee-75f532b2cef8	calendar	ab22af13-ad31-4725-b5b9-c856589e0532	owner	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:42.017581+00	\N
d1edf866-6f1c-4f2a-8106-72773e91f662	user	de13d030-b66b-46d0-aeee-75f532b2cef8	address_book	ef220336-b6a1-4c68-be0f-3fbf30ca988f	owner	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:42.023117+00	\N
222731d4-7536-4f27-b96a-f5a3c54a3862	user	de13d030-b66b-46d0-aeee-75f532b2cef8	playlist	2a8ad1c8-365e-4ecb-ba2e-57e19db96c31	owner	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:42.025274+00	\N
dfb69b4d-c99c-44b9-b98c-2bd75e499000	user	2b9958a0-b3c4-401a-b18e-d8c431513842	calendar	ab22af13-ad31-4725-b5b9-c856589e0532	commenter	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:42.027099+00	\N
8d95594e-240d-4c83-b83e-a55f5571a2ab	user	697ce231-c6c6-421c-84a8-bb9a5cd027cb	address_book	ef220336-b6a1-4c68-be0f-3fbf30ca988f	contributor	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:42.034741+00	\N
2cde7321-b1ac-4e86-be55-da7693f25eca	user	2b9958a0-b3c4-401a-b18e-d8c431513842	playlist	2a8ad1c8-365e-4ecb-ba2e-57e19db96c31	viewer	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:42.041829+00	\N
db3e15c3-e1f6-4d62-b30e-0d19e6eab399	group	86f3d039-d92a-4f6f-b819-70e026348628	folder	ccbb9c35-a67b-4b55-9b40-527156220c64	viewer	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:42.073081+00	\N
7223936e-3d7b-4460-9627-0767b0a34346	user	de13d030-b66b-46d0-aeee-75f532b2cef8	drive	2ddb082c-8a6a-4250-94b9-0b32d636ef01	owner	de13d030-b66b-46d0-aeee-75f532b2cef8	2026-12-20 01:08:41.300221+00	\N
e821dfed-15b8-495d-876a-5f0748e21cfb	user	697ce231-c6c6-421c-84a8-bb9a5cd027cb	drive	d8b73e3c-e29c-403a-9112-ba50ec6ed81f	owner	697ce231-c6c6-421c-84a8-bb9a5cd027cb	2026-12-20 01:08:41.542971+00	\N
8452d482-7688-43a2-852e-e8649a7345c4	user	2b9958a0-b3c4-401a-b18e-d8c431513842	drive	e58b4e1b-f7b0-48c0-8b34-4154cd5f8f6b	owner	2b9958a0-b3c4-401a-b18e-d8c431513842	2026-12-20 01:08:41.661466+00	\N
\.


--
-- Data for Name: search_index_dirty; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.search_index_dirty (id, file_id, op) FROM stdin;
\.


--
-- Data for Name: shares; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.shares (id, item_id, item_name, item_type, token, password_hash, created_at, created_by, access_count, max_downloads, download_count) FROM stdin;
5dc88dd1-8cbc-4240-a056-a3047ab8477b	2cf9bacf-0b1f-4c05-9b20-e2edd15aa598	\N	file	08c6da07-7b8e-484e-ab17-bfda299e4a2d	$argon2id$v=19$m=65536,t=3,p=2$6as+sGObnp4xDAyCWJuoDg$66RHUOPW4tpkpry1DvLcuo/eqjYCGjMcfrmPRK4I+j8	1797728921	de13d030-b66b-46d0-aeee-75f532b2cef8	1	\N	0
458bb4e8-62ce-464f-bc67-a54e216d279c	d8ab3306-a2f0-4918-92b8-b45c9b624c56	\N	file	c2dcb1dc-ef04-49ed-9982-31ade2aeafce	\N	1797728921	de13d030-b66b-46d0-aeee-75f532b2cef8	1	\N	0
\.


--
-- Data for Name: tree_etag_dirty; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.tree_etag_dirty (id, lpath, folder_id, drive_id) FROM stdin;
\.


--
-- Data for Name: webdav_dead_properties; Type: TABLE DATA; Schema: storage; Owner: -
--

COPY storage.webdav_dead_properties (id, namespace, local_name, value, created_at, updated_at, folder_id, file_id) FROM stdin;
\.


--
-- Name: user_favorites_id_seq; Type: SEQUENCE SET; Schema: auth; Owner: -
--

SELECT pg_catalog.setval('auth.user_favorites_id_seq', 1, true);


--
-- Name: user_files_id_seq; Type: SEQUENCE SET; Schema: auth; Owner: -
--

SELECT pg_catalog.setval('auth.user_files_id_seq', 1, false);


--
-- Name: user_recent_files_id_seq; Type: SEQUENCE SET; Schema: auth; Owner: -
--

SELECT pg_catalog.setval('auth.user_recent_files_id_seq', 8, true);


--
-- Name: calendar_properties_id_seq; Type: SEQUENCE SET; Schema: caldav; Owner: -
--

SELECT pg_catalog.setval('caldav.calendar_properties_id_seq', 1, false);


--
-- Name: calendar_sync_changes_seq_seq; Type: SEQUENCE SET; Schema: caldav; Owner: -
--

SELECT pg_catalog.setval('caldav.calendar_sync_changes_seq_seq', 1, false);


--
-- Name: contact_sync_changes_seq_seq; Type: SEQUENCE SET; Schema: carddav; Owner: -
--

SELECT pg_catalog.setval('carddav.contact_sync_changes_seq_seq', 1, false);


--
-- Name: group_memberships_id_seq; Type: SEQUENCE SET; Schema: carddav; Owner: -
--

SELECT pg_catalog.setval('carddav.group_memberships_id_seq', 1, false);


--
-- Name: folder_sync_changes_seq_seq; Type: SEQUENCE SET; Schema: storage; Owner: -
--

SELECT pg_catalog.setval('storage.folder_sync_changes_seq_seq', 9, true);


--
-- Name: nextcloud_object_ids_id_seq; Type: SEQUENCE SET; Schema: storage; Owner: -
--

SELECT pg_catalog.setval('storage.nextcloud_object_ids_id_seq', 5, true);


--
-- Name: search_index_dirty_id_seq; Type: SEQUENCE SET; Schema: storage; Owner: -
--

SELECT pg_catalog.setval('storage.search_index_dirty_id_seq', 6, true);


--
-- Name: tree_etag_dirty_id_seq; Type: SEQUENCE SET; Schema: storage; Owner: -
--

SELECT pg_catalog.setval('storage.tree_etag_dirty_id_seq', 6, true);


--
-- Name: content_metadata content_metadata_pkey; Type: CONSTRAINT; Schema: audio; Owner: -
--

ALTER TABLE ONLY audio.content_metadata
    ADD CONSTRAINT content_metadata_pkey PRIMARY KEY (source_hash);


--
-- Name: playlist_items playlist_items_pkey; Type: CONSTRAINT; Schema: audio; Owner: -
--

ALTER TABLE ONLY audio.playlist_items
    ADD CONSTRAINT playlist_items_pkey PRIMARY KEY (id);


--
-- Name: playlist_items playlist_items_playlist_id_file_id_key; Type: CONSTRAINT; Schema: audio; Owner: -
--

ALTER TABLE ONLY audio.playlist_items
    ADD CONSTRAINT playlist_items_playlist_id_file_id_key UNIQUE (playlist_id, file_id);


--
-- Name: playlists playlists_pkey; Type: CONSTRAINT; Schema: audio; Owner: -
--

ALTER TABLE ONLY audio.playlists
    ADD CONSTRAINT playlists_pkey PRIMARY KEY (id);


--
-- Name: admin_settings admin_settings_pkey; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.admin_settings
    ADD CONSTRAINT admin_settings_pkey PRIMARY KEY (key);


--
-- Name: app_passwords app_passwords_pkey; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.app_passwords
    ADD CONSTRAINT app_passwords_pkey PRIMARY KEY (id);


--
-- Name: cleanup_queue cleanup_queue_pkey; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.cleanup_queue
    ADD CONSTRAINT cleanup_queue_pkey PRIMARY KEY (user_id);


--
-- Name: device_codes device_codes_device_code_key; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.device_codes
    ADD CONSTRAINT device_codes_device_code_key UNIQUE (device_code);


--
-- Name: device_codes device_codes_pkey; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.device_codes
    ADD CONSTRAINT device_codes_pkey PRIMARY KEY (id);


--
-- Name: device_codes device_codes_user_code_key; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.device_codes
    ADD CONSTRAINT device_codes_user_code_key UNIQUE (user_code);


--
-- Name: magic_link_tokens magic_link_tokens_pkey; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.magic_link_tokens
    ADD CONSTRAINT magic_link_tokens_pkey PRIMARY KEY (id);


--
-- Name: magic_link_tokens magic_link_tokens_token_key; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.magic_link_tokens
    ADD CONSTRAINT magic_link_tokens_token_key UNIQUE (token);


--
-- Name: sessions sessions_pkey; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.sessions
    ADD CONSTRAINT sessions_pkey PRIMARY KEY (id);


--
-- Name: sessions sessions_refresh_token_key; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.sessions
    ADD CONSTRAINT sessions_refresh_token_key UNIQUE (refresh_token);


--
-- Name: subject_groups subject_groups_name_uq; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.subject_groups
    ADD CONSTRAINT subject_groups_name_uq UNIQUE (name);


--
-- Name: subject_groups subject_groups_pkey; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.subject_groups
    ADD CONSTRAINT subject_groups_pkey PRIMARY KEY (id);


--
-- Name: user_favorites user_favorites_pkey; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.user_favorites
    ADD CONSTRAINT user_favorites_pkey PRIMARY KEY (id);


--
-- Name: user_favorites user_favorites_user_id_item_id_item_type_key; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.user_favorites
    ADD CONSTRAINT user_favorites_user_id_item_id_item_type_key UNIQUE (user_id, item_id, item_type);


--
-- Name: user_files user_files_pkey; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.user_files
    ADD CONSTRAINT user_files_pkey PRIMARY KEY (id);


--
-- Name: user_files user_files_user_id_file_path_key; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.user_files
    ADD CONSTRAINT user_files_user_id_file_path_key UNIQUE (user_id, file_path);


--
-- Name: user_recent_files user_recent_files_pkey; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.user_recent_files
    ADD CONSTRAINT user_recent_files_pkey PRIMARY KEY (id);


--
-- Name: user_recent_files user_recent_files_user_id_item_id_item_type_key; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.user_recent_files
    ADD CONSTRAINT user_recent_files_user_id_item_id_item_type_key UNIQUE (user_id, item_id, item_type);


--
-- Name: users users_email_key; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.users
    ADD CONSTRAINT users_email_key UNIQUE (email);


--
-- Name: users users_pkey; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.users
    ADD CONSTRAINT users_pkey PRIMARY KEY (id);


--
-- Name: users users_username_key; Type: CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.users
    ADD CONSTRAINT users_username_key UNIQUE (username);


--
-- Name: calendar_events calendar_events_pkey; Type: CONSTRAINT; Schema: caldav; Owner: -
--

ALTER TABLE ONLY caldav.calendar_events
    ADD CONSTRAINT calendar_events_pkey PRIMARY KEY (id);


--
-- Name: calendar_properties calendar_properties_calendar_id_property_name_key; Type: CONSTRAINT; Schema: caldav; Owner: -
--

ALTER TABLE ONLY caldav.calendar_properties
    ADD CONSTRAINT calendar_properties_calendar_id_property_name_key UNIQUE (calendar_id, property_name);


--
-- Name: calendar_properties calendar_properties_pkey; Type: CONSTRAINT; Schema: caldav; Owner: -
--

ALTER TABLE ONLY caldav.calendar_properties
    ADD CONSTRAINT calendar_properties_pkey PRIMARY KEY (id);


--
-- Name: calendar_sync_changes calendar_sync_changes_pkey; Type: CONSTRAINT; Schema: caldav; Owner: -
--

ALTER TABLE ONLY caldav.calendar_sync_changes
    ADD CONSTRAINT calendar_sync_changes_pkey PRIMARY KEY (seq);


--
-- Name: calendar_sync_watermark calendar_sync_watermark_pkey; Type: CONSTRAINT; Schema: caldav; Owner: -
--

ALTER TABLE ONLY caldav.calendar_sync_watermark
    ADD CONSTRAINT calendar_sync_watermark_pkey PRIMARY KEY (collection_calendar_id);


--
-- Name: calendar_todos calendar_todos_pkey; Type: CONSTRAINT; Schema: caldav; Owner: -
--

ALTER TABLE ONLY caldav.calendar_todos
    ADD CONSTRAINT calendar_todos_pkey PRIMARY KEY (id);


--
-- Name: calendars calendars_pkey; Type: CONSTRAINT; Schema: caldav; Owner: -
--

ALTER TABLE ONLY caldav.calendars
    ADD CONSTRAINT calendars_pkey PRIMARY KEY (id);


--
-- Name: address_books address_books_pkey; Type: CONSTRAINT; Schema: carddav; Owner: -
--

ALTER TABLE ONLY carddav.address_books
    ADD CONSTRAINT address_books_pkey PRIMARY KEY (id);


--
-- Name: contact_groups contact_groups_pkey; Type: CONSTRAINT; Schema: carddav; Owner: -
--

ALTER TABLE ONLY carddav.contact_groups
    ADD CONSTRAINT contact_groups_pkey PRIMARY KEY (id);


--
-- Name: contact_sync_changes contact_sync_changes_pkey; Type: CONSTRAINT; Schema: carddav; Owner: -
--

ALTER TABLE ONLY carddav.contact_sync_changes
    ADD CONSTRAINT contact_sync_changes_pkey PRIMARY KEY (seq);


--
-- Name: contact_sync_watermark contact_sync_watermark_pkey; Type: CONSTRAINT; Schema: carddav; Owner: -
--

ALTER TABLE ONLY carddav.contact_sync_watermark
    ADD CONSTRAINT contact_sync_watermark_pkey PRIMARY KEY (collection_address_book_id);


--
-- Name: contacts contacts_pkey; Type: CONSTRAINT; Schema: carddav; Owner: -
--

ALTER TABLE ONLY carddav.contacts
    ADD CONSTRAINT contacts_pkey PRIMARY KEY (id);


--
-- Name: group_memberships group_memberships_group_id_contact_id_key; Type: CONSTRAINT; Schema: carddav; Owner: -
--

ALTER TABLE ONLY carddav.group_memberships
    ADD CONSTRAINT group_memberships_group_id_contact_id_key UNIQUE (group_id, contact_id);


--
-- Name: group_memberships group_memberships_pkey; Type: CONSTRAINT; Schema: carddav; Owner: -
--

ALTER TABLE ONLY carddav.group_memberships
    ADD CONSTRAINT group_memberships_pkey PRIMARY KEY (id);


--
-- Name: doc_sessions doc_sessions_pkey; Type: CONSTRAINT; Schema: collab; Owner: -
--

ALTER TABLE ONLY collab.doc_sessions
    ADD CONSTRAINT doc_sessions_pkey PRIMARY KEY (file_id);


--
-- Name: faces faces_pkey; Type: CONSTRAINT; Schema: faces; Owner: -
--

ALTER TABLE ONLY faces.faces
    ADD CONSTRAINT faces_pkey PRIMARY KEY (id);


--
-- Name: persons persons_pkey; Type: CONSTRAINT; Schema: faces; Owner: -
--

ALTER TABLE ONLY faces.persons
    ADD CONSTRAINT persons_pkey PRIMARY KEY (id);


--
-- Name: recoverable_runs recoverable_runs_pkey; Type: CONSTRAINT; Schema: jobs; Owner: -
--

ALTER TABLE ONLY jobs.recoverable_runs
    ADD CONSTRAINT recoverable_runs_pkey PRIMARY KEY (id);


--
-- Name: run_findings run_findings_pkey; Type: CONSTRAINT; Schema: jobs; Owner: -
--

ALTER TABLE ONLY jobs.run_findings
    ADD CONSTRAINT run_findings_pkey PRIMARY KEY (id);


--
-- Name: notifications notifications_pkey; Type: CONSTRAINT; Schema: notif; Owner: -
--

ALTER TABLE ONLY notif.notifications
    ADD CONSTRAINT notifications_pkey PRIMARY KEY (id);


--
-- Name: _sqlx_migrations _sqlx_migrations_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public._sqlx_migrations
    ADD CONSTRAINT _sqlx_migrations_pkey PRIMARY KEY (version);


--
-- Name: blob_extracted_text blob_extracted_text_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.blob_extracted_text
    ADD CONSTRAINT blob_extracted_text_pkey PRIMARY KEY (blob_hash);


--
-- Name: blobs blobs_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.blobs
    ADD CONSTRAINT blobs_pkey PRIMARY KEY (hash);


--
-- Name: chunk_manifests chunk_manifests_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.chunk_manifests
    ADD CONSTRAINT chunk_manifests_pkey PRIMARY KEY (file_hash);


--
-- Name: content_derived_blobs content_derived_blobs_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.content_derived_blobs
    ADD CONSTRAINT content_derived_blobs_pkey PRIMARY KEY (source_hash, kind, variant);


--
-- Name: content_metadata content_metadata_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.content_metadata
    ADD CONSTRAINT content_metadata_pkey PRIMARY KEY (source_hash);


--
-- Name: drive_policy_defaults drive_policy_defaults_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.drive_policy_defaults
    ADD CONSTRAINT drive_policy_defaults_pkey PRIMARY KEY (kind);


--
-- Name: drives drives_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.drives
    ADD CONSTRAINT drives_pkey PRIMARY KEY (id);


--
-- Name: external_mounts external_mounts_mount_folder_id_key; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.external_mounts
    ADD CONSTRAINT external_mounts_mount_folder_id_key UNIQUE (mount_folder_id);


--
-- Name: external_mounts external_mounts_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.external_mounts
    ADD CONSTRAINT external_mounts_pkey PRIMARY KEY (id);


--
-- Name: file_attached_blobs file_attached_blobs_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.file_attached_blobs
    ADD CONSTRAINT file_attached_blobs_pkey PRIMARY KEY (file_id, kind, variant);


--
-- Name: file_content_touches file_content_touches_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.file_content_touches
    ADD CONSTRAINT file_content_touches_pkey PRIMARY KEY (file_id, user_id);


--
-- Name: files files_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.files
    ADD CONSTRAINT files_pkey PRIMARY KEY (id);


--
-- Name: folder_sync_changes folder_sync_changes_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.folder_sync_changes
    ADD CONSTRAINT folder_sync_changes_pkey PRIMARY KEY (seq);


--
-- Name: folder_sync_watermark folder_sync_watermark_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.folder_sync_watermark
    ADD CONSTRAINT folder_sync_watermark_pkey PRIMARY KEY (collection_folder_id);


--
-- Name: folders folders_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.folders
    ADD CONSTRAINT folders_pkey PRIMARY KEY (id);


--
-- Name: nextcloud_object_ids nextcloud_object_ids_object_type_object_id_key; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.nextcloud_object_ids
    ADD CONSTRAINT nextcloud_object_ids_object_type_object_id_key UNIQUE (object_type, object_id);


--
-- Name: nextcloud_object_ids nextcloud_object_ids_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.nextcloud_object_ids
    ADD CONSTRAINT nextcloud_object_ids_pkey PRIMARY KEY (id);


--
-- Name: pending_actions pending_actions_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.pending_actions
    ADD CONSTRAINT pending_actions_pkey PRIMARY KEY (hash, action);


--
-- Name: role_grants role_grants_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.role_grants
    ADD CONSTRAINT role_grants_pkey PRIMARY KEY (id);


--
-- Name: role_grants role_grants_subject_type_subject_id_resource_type_resource__key; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.role_grants
    ADD CONSTRAINT role_grants_subject_type_subject_id_resource_type_resource__key UNIQUE (subject_type, subject_id, resource_type, resource_id);


--
-- Name: search_index_dirty search_index_dirty_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.search_index_dirty
    ADD CONSTRAINT search_index_dirty_pkey PRIMARY KEY (id);


--
-- Name: shares shares_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.shares
    ADD CONSTRAINT shares_pkey PRIMARY KEY (id);


--
-- Name: shares shares_token_key; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.shares
    ADD CONSTRAINT shares_token_key UNIQUE (token);


--
-- Name: tree_etag_dirty tree_etag_dirty_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.tree_etag_dirty
    ADD CONSTRAINT tree_etag_dirty_pkey PRIMARY KEY (id);


--
-- Name: webdav_dead_properties webdav_dead_properties_pkey; Type: CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.webdav_dead_properties
    ADD CONSTRAINT webdav_dead_properties_pkey PRIMARY KEY (id);


--
-- Name: idx_playlist_items_file_id; Type: INDEX; Schema: audio; Owner: -
--

CREATE INDEX idx_playlist_items_file_id ON audio.playlist_items USING btree (file_id);


--
-- Name: idx_playlist_items_playlist_id; Type: INDEX; Schema: audio; Owner: -
--

CREATE INDEX idx_playlist_items_playlist_id ON audio.playlist_items USING btree (playlist_id);


--
-- Name: idx_playlist_items_position; Type: INDEX; Schema: audio; Owner: -
--

CREATE INDEX idx_playlist_items_position ON audio.playlist_items USING btree (playlist_id, "position");


--
-- Name: idx_playlists_owner_id; Type: INDEX; Schema: audio; Owner: -
--

CREATE INDEX idx_playlists_owner_id ON audio.playlists USING btree (owner_id);


--
-- Name: idx_admin_settings_category; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_admin_settings_category ON auth.admin_settings USING btree (category);


--
-- Name: idx_app_passwords_active; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_app_passwords_active ON auth.app_passwords USING btree (user_id, active) WHERE (active = true);


--
-- Name: idx_app_passwords_never_used; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_app_passwords_never_used ON auth.app_passwords USING btree (created_at) WHERE (last_used_at IS NULL);


--
-- Name: idx_app_passwords_user_id; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_app_passwords_user_id ON auth.app_passwords USING btree (user_id) WHERE (active = true);


--
-- Name: idx_device_codes_device_code; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_device_codes_device_code ON auth.device_codes USING btree (device_code);


--
-- Name: idx_device_codes_expires_at; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_device_codes_expires_at ON auth.device_codes USING btree (expires_at) WHERE (status = 'pending'::auth.device_code_status);


--
-- Name: idx_device_codes_user_code; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_device_codes_user_code ON auth.device_codes USING btree (user_code) WHERE (status = 'pending'::auth.device_code_status);


--
-- Name: idx_device_codes_user_id; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_device_codes_user_id ON auth.device_codes USING btree (user_id) WHERE (status = 'authorized'::auth.device_code_status);


--
-- Name: idx_magic_link_tokens_expires_at; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_magic_link_tokens_expires_at ON auth.magic_link_tokens USING btree (expires_at) WHERE (status = 'pending'::auth.magic_link_status);


--
-- Name: idx_magic_link_tokens_token; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_magic_link_tokens_token ON auth.magic_link_tokens USING btree (token);


--
-- Name: idx_magic_link_tokens_user_status; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_magic_link_tokens_user_status ON auth.magic_link_tokens USING btree (user_id, status);


--
-- Name: idx_sessions_active; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_sessions_active ON auth.sessions USING btree (user_id, revoked) WHERE ((NOT revoked) AND auth.is_session_active(expires_at));


--
-- Name: idx_sessions_expires_at; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_sessions_expires_at ON auth.sessions USING btree (expires_at);


--
-- Name: idx_sessions_family_id; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_sessions_family_id ON auth.sessions USING btree (family_id);


--
-- Name: idx_sessions_last_seen_at; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_sessions_last_seen_at ON auth.sessions USING btree (last_seen_at) WHERE (revoked = false);


--
-- Name: idx_sessions_oidc_sid; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_sessions_oidc_sid ON auth.sessions USING btree (oidc_sid) WHERE ((oidc_sid IS NOT NULL) AND (NOT revoked));


--
-- Name: idx_sessions_refresh_token; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_sessions_refresh_token ON auth.sessions USING btree (refresh_token);


--
-- Name: idx_sessions_user_id; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_sessions_user_id ON auth.sessions USING btree (user_id);


--
-- Name: idx_subject_group_members_by_child_group; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_subject_group_members_by_child_group ON auth.subject_group_members USING btree (member_group_id, group_id) WHERE (member_group_id IS NOT NULL);


--
-- Name: idx_subject_group_members_by_user; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_subject_group_members_by_user ON auth.subject_group_members USING btree (member_user_id) WHERE (member_user_id IS NOT NULL);


--
-- Name: idx_subject_group_members_group; Type: INDEX; Schema: auth; Owner: -
--

CREATE UNIQUE INDEX idx_subject_group_members_group ON auth.subject_group_members USING btree (group_id, member_group_id) WHERE (member_group_id IS NOT NULL);


--
-- Name: idx_subject_group_members_user; Type: INDEX; Schema: auth; Owner: -
--

CREATE UNIQUE INDEX idx_subject_group_members_user ON auth.subject_group_members USING btree (group_id, member_user_id) WHERE (member_user_id IS NOT NULL);


--
-- Name: idx_subject_groups_is_virtual; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_subject_groups_is_virtual ON auth.subject_groups USING btree (is_virtual) WHERE (is_virtual = true);


--
-- Name: idx_user_favorites_created; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_user_favorites_created ON auth.user_favorites USING btree (created_at);


--
-- Name: idx_user_favorites_item_id; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_user_favorites_item_id ON auth.user_favorites USING btree (item_id);


--
-- Name: idx_user_favorites_type; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_user_favorites_type ON auth.user_favorites USING btree (item_type);


--
-- Name: idx_user_favorites_user_id; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_user_favorites_user_id ON auth.user_favorites USING btree (user_id);


--
-- Name: idx_user_favorites_user_type; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_user_favorites_user_type ON auth.user_favorites USING btree (user_id, item_type);


--
-- Name: idx_user_files_file_id; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_user_files_file_id ON auth.user_files USING btree (file_id);


--
-- Name: idx_user_files_user_id; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_user_files_user_id ON auth.user_files USING btree (user_id);


--
-- Name: idx_user_recent_accessed; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_user_recent_accessed ON auth.user_recent_files USING btree (accessed_at);


--
-- Name: idx_user_recent_item_id; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_user_recent_item_id ON auth.user_recent_files USING btree (item_id);


--
-- Name: idx_user_recent_type; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_user_recent_type ON auth.user_recent_files USING btree (item_type);


--
-- Name: idx_user_recent_user_accessed; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_user_recent_user_accessed ON auth.user_recent_files USING btree (user_id, accessed_at DESC);


--
-- Name: idx_user_recent_user_id; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_user_recent_user_id ON auth.user_recent_files USING btree (user_id);


--
-- Name: idx_users_created_at_desc; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_users_created_at_desc ON auth.users USING btree (created_at DESC);


--
-- Name: idx_users_email; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_users_email ON auth.users USING btree (email);


--
-- Name: idx_users_email_trgm; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_users_email_trgm ON auth.users USING gin (email public.gin_trgm_ops);


--
-- Name: idx_users_federation; Type: INDEX; Schema: auth; Owner: -
--

CREATE UNIQUE INDEX idx_users_federation ON auth.users USING btree (federation_kind, federation_issuer, federation_subject) WHERE (federation_kind IS NOT NULL);


--
-- Name: idx_users_identity_lookup_email; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_users_identity_lookup_email ON auth.users USING btree (identity_lookup_email);


--
-- Name: idx_users_is_external_login; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_users_is_external_login ON auth.users USING btree (is_external, last_login_at) WHERE (is_external = true);


--
-- Name: idx_users_opaque_migrated; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_users_opaque_migrated ON auth.users USING btree (opaque_migrated_at) WHERE (opaque_migrated_at IS NOT NULL);


--
-- Name: idx_users_single_owner; Type: INDEX; Schema: auth; Owner: -
--

CREATE UNIQUE INDEX idx_users_single_owner ON auth.users USING btree (((role = 'owner'::auth.userrole))) WHERE (role = 'owner'::auth.userrole);


--
-- Name: INDEX idx_users_single_owner; Type: COMMENT; Schema: auth; Owner: -
--

COMMENT ON INDEX auth.idx_users_single_owner IS 'At most one auth.users row may hold role = owner. Policy, not structure: DROP this index to allow multiple owners — ownership lives on the user row either way.';


--
-- Name: idx_users_username; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_users_username ON auth.users USING btree (username);


--
-- Name: idx_users_username_trgm; Type: INDEX; Schema: auth; Owner: -
--

CREATE INDEX idx_users_username_trgm ON auth.users USING gin (username public.gin_trgm_ops);


--
-- Name: idx_calendar_events_calendar_id; Type: INDEX; Schema: caldav; Owner: -
--

CREATE INDEX idx_calendar_events_calendar_id ON caldav.calendar_events USING btree (calendar_id);


--
-- Name: idx_calendar_events_exception_unique; Type: INDEX; Schema: caldav; Owner: -
--

CREATE UNIQUE INDEX idx_calendar_events_exception_unique ON caldav.calendar_events USING btree (calendar_id, ical_uid, recurrence_id) WHERE (recurrence_id IS NOT NULL);


--
-- Name: idx_calendar_events_ical_uid; Type: INDEX; Schema: caldav; Owner: -
--

CREATE INDEX idx_calendar_events_ical_uid ON caldav.calendar_events USING btree (ical_uid);


--
-- Name: idx_calendar_events_master_unique; Type: INDEX; Schema: caldav; Owner: -
--

CREATE UNIQUE INDEX idx_calendar_events_master_unique ON caldav.calendar_events USING btree (calendar_id, ical_uid) WHERE (recurrence_id IS NULL);


--
-- Name: idx_calendar_events_summary_trgm; Type: INDEX; Schema: caldav; Owner: -
--

CREATE INDEX idx_calendar_events_summary_trgm ON caldav.calendar_events USING gin (summary public.gin_trgm_ops);


--
-- Name: idx_calendar_events_time_range; Type: INDEX; Schema: caldav; Owner: -
--

CREATE INDEX idx_calendar_events_time_range ON caldav.calendar_events USING btree (calendar_id, start_time, end_time);


--
-- Name: idx_calendar_events_uid_lookup; Type: INDEX; Schema: caldav; Owner: -
--

CREATE INDEX idx_calendar_events_uid_lookup ON caldav.calendar_events USING btree (calendar_id, ical_uid);


--
-- Name: idx_calendar_properties_calendar_id; Type: INDEX; Schema: caldav; Owner: -
--

CREATE INDEX idx_calendar_properties_calendar_id ON caldav.calendar_properties USING btree (calendar_id);


--
-- Name: idx_calendar_sync_changes_changed_at; Type: INDEX; Schema: caldav; Owner: -
--

CREATE INDEX idx_calendar_sync_changes_changed_at ON caldav.calendar_sync_changes USING btree (changed_at);


--
-- Name: idx_calendar_sync_changes_collection_seq; Type: INDEX; Schema: caldav; Owner: -
--

CREATE INDEX idx_calendar_sync_changes_collection_seq ON caldav.calendar_sync_changes USING btree (collection_calendar_id, seq);


--
-- Name: idx_calendar_sync_changes_collection_xid; Type: INDEX; Schema: caldav; Owner: -
--

CREATE INDEX idx_calendar_sync_changes_collection_xid ON caldav.calendar_sync_changes USING btree (collection_calendar_id, xid);


--
-- Name: idx_calendar_todos_calendar_id; Type: INDEX; Schema: caldav; Owner: -
--

CREATE INDEX idx_calendar_todos_calendar_id ON caldav.calendar_todos USING btree (calendar_id);


--
-- Name: idx_calendar_todos_due_time; Type: INDEX; Schema: caldav; Owner: -
--

CREATE INDEX idx_calendar_todos_due_time ON caldav.calendar_todos USING btree (calendar_id, due_time);


--
-- Name: idx_calendar_todos_exception_unique; Type: INDEX; Schema: caldav; Owner: -
--

CREATE UNIQUE INDEX idx_calendar_todos_exception_unique ON caldav.calendar_todos USING btree (calendar_id, ical_uid, recurrence_id) WHERE (recurrence_id IS NOT NULL);


--
-- Name: idx_calendar_todos_master_unique; Type: INDEX; Schema: caldav; Owner: -
--

CREATE UNIQUE INDEX idx_calendar_todos_master_unique ON caldav.calendar_todos USING btree (calendar_id, ical_uid) WHERE (recurrence_id IS NULL);


--
-- Name: idx_calendar_todos_status; Type: INDEX; Schema: caldav; Owner: -
--

CREATE INDEX idx_calendar_todos_status ON caldav.calendar_todos USING btree (calendar_id, status);


--
-- Name: idx_calendar_todos_summary_trgm; Type: INDEX; Schema: caldav; Owner: -
--

CREATE INDEX idx_calendar_todos_summary_trgm ON caldav.calendar_todos USING gin (summary public.gin_trgm_ops);


--
-- Name: idx_calendar_todos_uid_lookup; Type: INDEX; Schema: caldav; Owner: -
--

CREATE INDEX idx_calendar_todos_uid_lookup ON caldav.calendar_todos USING btree (calendar_id, ical_uid);


--
-- Name: idx_calendars_owner_id; Type: INDEX; Schema: caldav; Owner: -
--

CREATE INDEX idx_calendars_owner_id ON caldav.calendars USING btree (owner_id);


--
-- Name: idx_address_books_owner_id; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_address_books_owner_id ON carddav.address_books USING btree (owner_id);


--
-- Name: idx_contact_groups_address_book_id; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_contact_groups_address_book_id ON carddav.contact_groups USING btree (address_book_id);


--
-- Name: idx_contact_sync_changes_changed_at; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_contact_sync_changes_changed_at ON carddav.contact_sync_changes USING btree (changed_at);


--
-- Name: idx_contact_sync_changes_collection_seq; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_contact_sync_changes_collection_seq ON carddav.contact_sync_changes USING btree (collection_address_book_id, seq);


--
-- Name: idx_contact_sync_changes_collection_xid; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_contact_sync_changes_collection_xid ON carddav.contact_sync_changes USING btree (collection_address_book_id, xid);


--
-- Name: idx_contacts_address_book_id; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_contacts_address_book_id ON carddav.contacts USING btree (address_book_id);


--
-- Name: idx_contacts_email_text_trgm; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_contacts_email_text_trgm ON carddav.contacts USING gin (((email)::text) public.gin_trgm_ops);


--
-- Name: idx_contacts_first_name_trgm; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_contacts_first_name_trgm ON carddav.contacts USING gin (first_name public.gin_trgm_ops);


--
-- Name: idx_contacts_full_name; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_contacts_full_name ON carddav.contacts USING btree (full_name);


--
-- Name: idx_contacts_full_name_trgm; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_contacts_full_name_trgm ON carddav.contacts USING gin (full_name public.gin_trgm_ops);


--
-- Name: idx_contacts_last_name_trgm; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_contacts_last_name_trgm ON carddav.contacts USING gin (last_name public.gin_trgm_ops);


--
-- Name: idx_contacts_nickname_trgm; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_contacts_nickname_trgm ON carddav.contacts USING gin (nickname public.gin_trgm_ops);


--
-- Name: idx_contacts_organization_trgm; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_contacts_organization_trgm ON carddav.contacts USING gin (organization public.gin_trgm_ops);


--
-- Name: idx_contacts_phone_text_trgm; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_contacts_phone_text_trgm ON carddav.contacts USING gin (((phone)::text) public.gin_trgm_ops);


--
-- Name: idx_contacts_uid; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_contacts_uid ON carddav.contacts USING btree (uid);


--
-- Name: idx_group_memberships_contact_id; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_group_memberships_contact_id ON carddav.group_memberships USING btree (contact_id);


--
-- Name: idx_group_memberships_group_id; Type: INDEX; Schema: carddav; Owner: -
--

CREATE INDEX idx_group_memberships_group_id ON carddav.group_memberships USING btree (group_id);


--
-- Name: idx_collab_doc_sessions_stale; Type: INDEX; Schema: collab; Owner: -
--

CREATE INDEX idx_collab_doc_sessions_stale ON collab.doc_sessions USING btree (last_activity_at);


--
-- Name: idx_faces_blob; Type: INDEX; Schema: faces; Owner: -
--

CREATE INDEX idx_faces_blob ON faces.faces USING btree (blob_hash);


--
-- Name: idx_faces_file; Type: INDEX; Schema: faces; Owner: -
--

CREATE INDEX idx_faces_file ON faces.faces USING btree (file_id);


--
-- Name: idx_faces_person; Type: INDEX; Schema: faces; Owner: -
--

CREATE INDEX idx_faces_person ON faces.faces USING btree (person_id);


--
-- Name: idx_faces_user; Type: INDEX; Schema: faces; Owner: -
--

CREATE INDEX idx_faces_user ON faces.faces USING btree (user_id);


--
-- Name: idx_persons_user; Type: INDEX; Schema: faces; Owner: -
--

CREATE INDEX idx_persons_user ON faces.persons USING btree (user_id);


--
-- Name: one_active_run_per_job; Type: INDEX; Schema: jobs; Owner: -
--

CREATE UNIQUE INDEX one_active_run_per_job ON jobs.recoverable_runs USING btree (job_name) WHERE (status = ANY (ARRAY['Running'::text, 'Paused'::text, 'CancelRequested'::text]));


--
-- Name: recoverable_runs_job_name_started_at_idx; Type: INDEX; Schema: jobs; Owner: -
--

CREATE INDEX recoverable_runs_job_name_started_at_idx ON jobs.recoverable_runs USING btree (job_name, started_at DESC);


--
-- Name: recoverable_runs_last_progress_at_idx; Type: INDEX; Schema: jobs; Owner: -
--

CREATE INDEX recoverable_runs_last_progress_at_idx ON jobs.recoverable_runs USING btree (last_progress_at) WHERE (status = 'Running'::text);


--
-- Name: run_findings_kind_severity_created_at_idx; Type: INDEX; Schema: jobs; Owner: -
--

CREATE INDEX run_findings_kind_severity_created_at_idx ON jobs.run_findings USING btree (kind, severity, created_at);


--
-- Name: run_findings_run_id_created_at_idx; Type: INDEX; Schema: jobs; Owner: -
--

CREATE INDEX run_findings_run_id_created_at_idx ON jobs.run_findings USING btree (run_id, created_at);


--
-- Name: notifications_read_at; Type: INDEX; Schema: notif; Owner: -
--

CREATE INDEX notifications_read_at ON notif.notifications USING btree (read_at) WHERE (read_at IS NOT NULL);


--
-- Name: notifications_user_created_read; Type: INDEX; Schema: notif; Owner: -
--

CREATE INDEX notifications_user_created_read ON notif.notifications USING btree (user_id, created_at DESC) INCLUDE (read_at, kind);


--
-- Name: idx_blobs_gc_eligible; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_blobs_gc_eligible ON storage.blobs USING btree (orphaned_at) WHERE (ref_count = 0);


--
-- Name: idx_chunk_manifests_chunk_hashes_gin; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_chunk_manifests_chunk_hashes_gin ON storage.chunk_manifests USING gin (chunk_hashes);


--
-- Name: idx_chunk_manifests_ref_count_zero; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_chunk_manifests_ref_count_zero ON storage.chunk_manifests USING btree (file_hash) WHERE (ref_count = 0);


--
-- Name: idx_content_derived_blobs_blob_hash; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_content_derived_blobs_blob_hash ON storage.content_derived_blobs USING btree (blob_hash);


--
-- Name: idx_content_metadata_geo; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_content_metadata_geo ON storage.content_metadata USING btree (longitude, latitude) WHERE ((latitude IS NOT NULL) AND (longitude IS NOT NULL));


--
-- Name: idx_drives_default_for_user_unique; Type: INDEX; Schema: storage; Owner: -
--

CREATE UNIQUE INDEX idx_drives_default_for_user_unique ON storage.drives USING btree (default_for_user) WHERE (default_for_user IS NOT NULL);


--
-- Name: idx_drives_kind; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_drives_kind ON storage.drives USING btree (kind);


--
-- Name: idx_external_mounts_folder; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_external_mounts_folder ON storage.external_mounts USING btree (mount_folder_id);


--
-- Name: idx_file_attached_blobs_blob_hash; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_file_attached_blobs_blob_hash ON storage.file_attached_blobs USING btree (blob_hash);


--
-- Name: idx_files_blob_hash; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_files_blob_hash ON storage.files USING btree (blob_hash);


--
-- Name: idx_files_drive_id; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_files_drive_id ON storage.files USING btree (drive_id);


--
-- Name: idx_files_drive_trashed; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_files_drive_trashed ON storage.files USING btree (drive_id, trashed_at) WHERE is_trashed;


--
-- Name: idx_files_folder_id; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_files_folder_id ON storage.files USING btree (folder_id);


--
-- Name: idx_files_folder_lname; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_files_folder_lname ON storage.files USING btree (folder_id, lower(name), id) WHERE (NOT is_trashed);


--
-- Name: idx_files_folder_name; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_files_folder_name ON storage.files USING btree (folder_id, name) WHERE (NOT is_trashed);


--
-- Name: idx_files_media_dedup_by_drive_blob; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_files_media_dedup_by_drive_blob ON storage.files USING btree (drive_id, blob_hash, media_sort_date DESC, id DESC) WHERE ((NOT is_trashed) AND ((mime_type ~~ 'image/%'::text) OR (mime_type ~~ 'video/%'::text)));


--
-- Name: idx_files_media_timeline_by_drive; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_files_media_timeline_by_drive ON storage.files USING btree (drive_id, media_sort_date DESC) WHERE ((NOT is_trashed) AND ((mime_type ~~ 'image/%'::text) OR (mime_type ~~ 'video/%'::text)));


--
-- Name: idx_files_name_trgm; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_files_name_trgm ON storage.files USING gin (name public.gin_trgm_ops);


--
-- Name: idx_files_trash_expiry; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_files_trash_expiry ON storage.files USING btree (trashed_at) WHERE is_trashed;


--
-- Name: idx_files_unique_name_at_root; Type: INDEX; Schema: storage; Owner: -
--

CREATE UNIQUE INDEX idx_files_unique_name_at_root ON storage.files USING btree (drive_id, name) WHERE ((NOT is_trashed) AND (folder_id IS NULL));


--
-- Name: idx_files_unique_name_in_folder; Type: INDEX; Schema: storage; Owner: -
--

CREATE UNIQUE INDEX idx_files_unique_name_in_folder ON storage.files USING btree (drive_id, folder_id, name) WHERE ((NOT is_trashed) AND (folder_id IS NOT NULL));


--
-- Name: idx_folder_sync_changes_changed_at; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_folder_sync_changes_changed_at ON storage.folder_sync_changes USING btree (changed_at);


--
-- Name: idx_folder_sync_changes_collection_seq; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_folder_sync_changes_collection_seq ON storage.folder_sync_changes USING btree (collection_folder_id, seq);


--
-- Name: idx_folder_sync_changes_collection_xid; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_folder_sync_changes_collection_xid ON storage.folder_sync_changes USING btree (collection_folder_id, xid);


--
-- Name: idx_folders_drive_id; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_folders_drive_id ON storage.folders USING btree (drive_id);


--
-- Name: idx_folders_drive_trashed; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_folders_drive_trashed ON storage.folders USING btree (drive_id, trashed_at) WHERE is_trashed;


--
-- Name: idx_folders_lpath; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_folders_lpath ON storage.folders USING gist (lpath);


--
-- Name: idx_folders_name_trgm; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_folders_name_trgm ON storage.folders USING gin (name public.gin_trgm_ops);


--
-- Name: idx_folders_parent_id; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_folders_parent_id ON storage.folders USING btree (parent_id);


--
-- Name: idx_folders_parent_lname; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_folders_parent_lname ON storage.folders USING btree (parent_id, lower(name), id) WHERE (NOT is_trashed);


--
-- Name: idx_folders_path; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_folders_path ON storage.folders USING btree (path text_pattern_ops);


--
-- Name: idx_folders_trash_expiry; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_folders_trash_expiry ON storage.folders USING btree (trashed_at) WHERE is_trashed;


--
-- Name: idx_folders_unique_name; Type: INDEX; Schema: storage; Owner: -
--

CREATE UNIQUE INDEX idx_folders_unique_name ON storage.folders USING btree (parent_id, name, drive_id) WHERE ((NOT is_trashed) AND (parent_id IS NOT NULL));


--
-- Name: idx_folders_unique_name_root; Type: INDEX; Schema: storage; Owner: -
--

CREATE UNIQUE INDEX idx_folders_unique_name_root ON storage.folders USING btree (name, drive_id) WHERE ((NOT is_trashed) AND (parent_id IS NULL));


--
-- Name: idx_nc_object_ids_type; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_nc_object_ids_type ON storage.nextcloud_object_ids USING btree (object_type);


--
-- Name: idx_pending_actions_drain; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_pending_actions_drain ON storage.pending_actions USING btree (requested_at) WHERE (parked_at IS NULL);


--
-- Name: idx_pending_actions_parked; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_pending_actions_parked ON storage.pending_actions USING btree (parked_at DESC) WHERE (parked_at IS NOT NULL);


--
-- Name: idx_role_grants_expires_at; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_role_grants_expires_at ON storage.role_grants USING btree (expires_at) WHERE (expires_at IS NOT NULL);


--
-- Name: idx_role_grants_granted_by; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_role_grants_granted_by ON storage.role_grants USING btree (granted_by);


--
-- Name: idx_role_grants_resource; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_role_grants_resource ON storage.role_grants USING btree (resource_type, resource_id);


--
-- Name: idx_role_grants_subject; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_role_grants_subject ON storage.role_grants USING btree (subject_type, subject_id);


--
-- Name: idx_shares_created_by; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_shares_created_by ON storage.shares USING btree (created_by);


--
-- Name: idx_shares_item; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_shares_item ON storage.shares USING btree (item_id, item_type);


--
-- Name: idx_shares_token; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_shares_token ON storage.shares USING btree (token);


--
-- Name: idx_touches_touched; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_touches_touched ON storage.file_content_touches USING btree (touched_at DESC);


--
-- Name: idx_touches_user_touched; Type: INDEX; Schema: storage; Owner: -
--

CREATE INDEX idx_touches_user_touched ON storage.file_content_touches USING btree (user_id, touched_at DESC);


--
-- Name: idx_webdav_dead_props_file_unique; Type: INDEX; Schema: storage; Owner: -
--

CREATE UNIQUE INDEX idx_webdav_dead_props_file_unique ON storage.webdav_dead_properties USING btree (file_id, namespace, local_name) WHERE (file_id IS NOT NULL);


--
-- Name: idx_webdav_dead_props_folder_unique; Type: INDEX; Schema: storage; Owner: -
--

CREATE UNIQUE INDEX idx_webdav_dead_props_folder_unique ON storage.webdav_dead_properties USING btree (folder_id, namespace, local_name) WHERE (folder_id IS NOT NULL);


--
-- Name: users trg_cleanup_role_grants_user; Type: TRIGGER; Schema: auth; Owner: -
--

CREATE TRIGGER trg_cleanup_role_grants_user AFTER DELETE ON auth.users FOR EACH ROW EXECUTE FUNCTION storage.cleanup_role_grants_on_subject_delete('user');


--
-- Name: calendar_events calendar_events_log_sync_changes_del; Type: TRIGGER; Schema: caldav; Owner: -
--

CREATE TRIGGER calendar_events_log_sync_changes_del AFTER DELETE ON caldav.calendar_events REFERENCING OLD TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION caldav.log_calendar_sync_changes_del();


--
-- Name: calendar_events calendar_events_log_sync_changes_ins; Type: TRIGGER; Schema: caldav; Owner: -
--

CREATE TRIGGER calendar_events_log_sync_changes_ins AFTER INSERT ON caldav.calendar_events REFERENCING NEW TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION caldav.log_calendar_sync_changes_ins();


--
-- Name: calendar_events calendar_events_log_sync_changes_upd; Type: TRIGGER; Schema: caldav; Owner: -
--

CREATE TRIGGER calendar_events_log_sync_changes_upd AFTER UPDATE ON caldav.calendar_events REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION caldav.log_calendar_sync_changes_upd();


--
-- Name: calendar_todos calendar_todos_log_sync_changes_del; Type: TRIGGER; Schema: caldav; Owner: -
--

CREATE TRIGGER calendar_todos_log_sync_changes_del AFTER DELETE ON caldav.calendar_todos REFERENCING OLD TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION caldav.log_calendar_sync_changes_del();


--
-- Name: calendar_todos calendar_todos_log_sync_changes_ins; Type: TRIGGER; Schema: caldav; Owner: -
--

CREATE TRIGGER calendar_todos_log_sync_changes_ins AFTER INSERT ON caldav.calendar_todos REFERENCING NEW TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION caldav.log_calendar_sync_changes_ins();


--
-- Name: calendar_todos calendar_todos_log_sync_changes_upd; Type: TRIGGER; Schema: caldav; Owner: -
--

CREATE TRIGGER calendar_todos_log_sync_changes_upd AFTER UPDATE ON caldav.calendar_todos REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION caldav.log_calendar_todo_sync_changes_upd();


--
-- Name: contacts contacts_log_sync_changes_del; Type: TRIGGER; Schema: carddav; Owner: -
--

CREATE TRIGGER contacts_log_sync_changes_del AFTER DELETE ON carddav.contacts REFERENCING OLD TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION carddav.log_contact_sync_changes_del();


--
-- Name: contacts contacts_log_sync_changes_ins; Type: TRIGGER; Schema: carddav; Owner: -
--

CREATE TRIGGER contacts_log_sync_changes_ins AFTER INSERT ON carddav.contacts REFERENCING NEW TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION carddav.log_contact_sync_changes_ins();


--
-- Name: contacts contacts_log_sync_changes_upd; Type: TRIGGER; Schema: carddav; Owner: -
--

CREATE TRIGGER contacts_log_sync_changes_upd AFTER UPDATE ON carddav.contacts REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION carddav.log_contact_sync_changes_upd();


--
-- Name: files files_bump_folder_content_del; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER files_bump_folder_content_del AFTER DELETE ON storage.files REFERENCING OLD TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.bump_folder_content_from_files_stmt();


--
-- Name: files files_bump_folder_content_ins; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER files_bump_folder_content_ins AFTER INSERT ON storage.files REFERENCING NEW TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.bump_folder_content_from_files_stmt();


--
-- Name: files files_bump_folder_content_upd; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER files_bump_folder_content_upd AFTER UPDATE ON storage.files REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.bump_folder_content_from_files_stmt_upd();


--
-- Name: files files_bump_tree_etag_del; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER files_bump_tree_etag_del AFTER DELETE ON storage.files REFERENCING OLD TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.bump_tree_from_files_stmt();


--
-- Name: files files_bump_tree_etag_ins; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER files_bump_tree_etag_ins AFTER INSERT ON storage.files REFERENCING NEW TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.bump_tree_from_files_stmt();


--
-- Name: files files_bump_tree_etag_upd; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER files_bump_tree_etag_upd AFTER UPDATE ON storage.files REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.bump_tree_from_files_stmt_upd();


--
-- Name: files files_enqueue_search_del; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER files_enqueue_search_del AFTER DELETE ON storage.files REFERENCING OLD TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.enqueue_search_from_files_stmt();


--
-- Name: files files_enqueue_search_ins; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER files_enqueue_search_ins AFTER INSERT ON storage.files REFERENCING NEW TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.enqueue_search_from_files_stmt();


--
-- Name: files files_enqueue_search_upd; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER files_enqueue_search_upd AFTER UPDATE ON storage.files REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.enqueue_search_from_files_stmt_upd();


--
-- Name: files files_log_sync_changes_del; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER files_log_sync_changes_del AFTER DELETE ON storage.files REFERENCING OLD TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.log_file_sync_changes_del();


--
-- Name: files files_log_sync_changes_ins; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER files_log_sync_changes_ins AFTER INSERT ON storage.files REFERENCING NEW TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.log_file_sync_changes_ins();


--
-- Name: files files_log_sync_changes_upd; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER files_log_sync_changes_upd AFTER UPDATE ON storage.files REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.log_file_sync_changes_upd();


--
-- Name: folders folders_bump_folder_content_del; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER folders_bump_folder_content_del AFTER DELETE ON storage.folders REFERENCING OLD TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.bump_folder_content_from_folders_stmt();


--
-- Name: folders folders_bump_folder_content_ins; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER folders_bump_folder_content_ins AFTER INSERT ON storage.folders REFERENCING NEW TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.bump_folder_content_from_folders_stmt();


--
-- Name: folders folders_bump_folder_content_upd; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER folders_bump_folder_content_upd AFTER UPDATE ON storage.folders REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.bump_folder_content_from_folders_stmt_upd();


--
-- Name: folders folders_bump_tree_etag_del; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER folders_bump_tree_etag_del AFTER DELETE ON storage.folders REFERENCING OLD TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.bump_tree_from_folders_stmt();


--
-- Name: folders folders_bump_tree_etag_ins; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER folders_bump_tree_etag_ins AFTER INSERT ON storage.folders REFERENCING NEW TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.bump_tree_from_folders_stmt();


--
-- Name: folders folders_bump_tree_etag_upd; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER folders_bump_tree_etag_upd AFTER UPDATE ON storage.folders REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.bump_tree_from_folders_stmt_upd();


--
-- Name: folders folders_log_sync_changes_del; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER folders_log_sync_changes_del AFTER DELETE ON storage.folders REFERENCING OLD TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.log_folder_sync_changes_del();


--
-- Name: folders folders_log_sync_changes_ins; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER folders_log_sync_changes_ins AFTER INSERT ON storage.folders REFERENCING NEW TABLE AS changed_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.log_folder_sync_changes_ins();


--
-- Name: folders folders_log_sync_changes_upd; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER folders_log_sync_changes_upd AFTER UPDATE ON storage.folders REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.log_folder_sync_changes_upd();


--
-- Name: role_grants role_grants_enqueue_cleanup; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER role_grants_enqueue_cleanup AFTER DELETE ON storage.role_grants FOR EACH ROW EXECUTE FUNCTION auth.enqueue_cleanup_after_grant_removed();


--
-- Name: chunk_manifests trg_chunk_manifests_referenced_at; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER trg_chunk_manifests_referenced_at BEFORE UPDATE OF ref_count ON storage.chunk_manifests FOR EACH ROW WHEN ((new.ref_count > old.ref_count)) EXECUTE FUNCTION storage.chunk_manifests_stamp_referenced_at();


--
-- Name: files trg_cleanup_role_grants_file; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER trg_cleanup_role_grants_file AFTER DELETE ON storage.files FOR EACH ROW EXECUTE FUNCTION storage.cleanup_role_grants_on_resource_delete('file');


--
-- Name: folders trg_cleanup_role_grants_folder; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER trg_cleanup_role_grants_folder AFTER DELETE ON storage.folders FOR EACH ROW EXECUTE FUNCTION storage.cleanup_role_grants_on_resource_delete('folder');


--
-- Name: shares trg_cleanup_role_grants_token; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER trg_cleanup_role_grants_token AFTER DELETE ON storage.shares FOR EACH ROW EXECUTE FUNCTION storage.cleanup_role_grants_on_subject_delete('token');


--
-- Name: role_grants trg_cleanup_share_on_role_grant_delete; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER trg_cleanup_share_on_role_grant_delete AFTER DELETE ON storage.role_grants FOR EACH ROW EXECUTE FUNCTION storage.cleanup_share_on_last_role_grant_delete();


--
-- Name: drives trg_drives_touch_updated_at; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER trg_drives_touch_updated_at BEFORE UPDATE ON storage.drives FOR EACH ROW EXECUTE FUNCTION storage.drives_touch_updated_at();


--
-- Name: file_attached_blobs trg_file_attached_blobs_decrement_blob_ref; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER trg_file_attached_blobs_decrement_blob_ref AFTER DELETE ON storage.file_attached_blobs FOR EACH ROW EXECUTE FUNCTION storage.decrement_blob_ref();


--
-- Name: TRIGGER trg_file_attached_blobs_decrement_blob_ref ON file_attached_blobs; Type: COMMENT; Schema: storage; Owner: -
--

COMMENT ON TRIGGER trg_file_attached_blobs_decrement_blob_ref ON storage.file_attached_blobs IS 'Releases the blob reference held by an attachment row. Needed because file_id is ON DELETE CASCADE, so rows vanish inside the DB where the Rust lifecycle hooks cannot see them.';


--
-- Name: files trg_files_decrement_blob_ref; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER trg_files_decrement_blob_ref AFTER DELETE ON storage.files FOR EACH ROW EXECUTE FUNCTION storage.decrement_blob_ref();


--
-- Name: folders trg_folders_cascade_path; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER trg_folders_cascade_path AFTER UPDATE OF name, parent_id, path, lpath, drive_id ON storage.folders FOR EACH ROW EXECUTE FUNCTION storage.cascade_folder_path();


--
-- Name: folders trg_folders_path; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER trg_folders_path BEFORE INSERT OR UPDATE OF name, parent_id ON storage.folders FOR EACH ROW EXECUTE FUNCTION storage.compute_folder_path();


--
-- Name: folders trg_no_orphan_root_folder; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE CONSTRAINT TRIGGER trg_no_orphan_root_folder AFTER INSERT OR UPDATE ON storage.folders DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION storage.check_no_orphan_root_folder();


--
-- Name: content_metadata trg_sync_media_sort_date; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER trg_sync_media_sort_date AFTER INSERT OR UPDATE OF created_at ON storage.content_metadata FOR EACH ROW EXECUTE FUNCTION storage.sync_media_sort_date();


--
-- Name: files trg_sync_media_sort_date_content; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER trg_sync_media_sort_date_content BEFORE UPDATE OF content_modified_at ON storage.files FOR EACH ROW WHEN ((new.content_modified_at IS DISTINCT FROM old.content_modified_at)) EXECUTE FUNCTION storage.sync_media_sort_date_from_content();


--
-- Name: files trg_sync_media_sort_date_insert; Type: TRIGGER; Schema: storage; Owner: -
--

CREATE TRIGGER trg_sync_media_sort_date_insert BEFORE INSERT ON storage.files FOR EACH ROW WHEN (((new.mime_type ~~ 'image/%'::text) OR (new.mime_type ~~ 'video/%'::text))) EXECUTE FUNCTION storage.sync_media_sort_date_from_content();


--
-- Name: playlist_items playlist_items_file_id_fkey; Type: FK CONSTRAINT; Schema: audio; Owner: -
--

ALTER TABLE ONLY audio.playlist_items
    ADD CONSTRAINT playlist_items_file_id_fkey FOREIGN KEY (file_id) REFERENCES storage.files(id) ON DELETE CASCADE;


--
-- Name: playlist_items playlist_items_playlist_id_fkey; Type: FK CONSTRAINT; Schema: audio; Owner: -
--

ALTER TABLE ONLY audio.playlist_items
    ADD CONSTRAINT playlist_items_playlist_id_fkey FOREIGN KEY (playlist_id) REFERENCES audio.playlists(id) ON DELETE CASCADE;


--
-- Name: playlists playlists_cover_file_id_fkey; Type: FK CONSTRAINT; Schema: audio; Owner: -
--

ALTER TABLE ONLY audio.playlists
    ADD CONSTRAINT playlists_cover_file_id_fkey FOREIGN KEY (cover_file_id) REFERENCES storage.files(id) ON DELETE SET NULL;


--
-- Name: playlists playlists_owner_id_fkey; Type: FK CONSTRAINT; Schema: audio; Owner: -
--

ALTER TABLE ONLY audio.playlists
    ADD CONSTRAINT playlists_owner_id_fkey FOREIGN KEY (owner_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: app_passwords app_passwords_user_id_fkey; Type: FK CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.app_passwords
    ADD CONSTRAINT app_passwords_user_id_fkey FOREIGN KEY (user_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: cleanup_queue cleanup_queue_user_id_fkey; Type: FK CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.cleanup_queue
    ADD CONSTRAINT cleanup_queue_user_id_fkey FOREIGN KEY (user_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: device_codes device_codes_user_id_fkey; Type: FK CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.device_codes
    ADD CONSTRAINT device_codes_user_id_fkey FOREIGN KEY (user_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: magic_link_tokens magic_link_tokens_user_id_fkey; Type: FK CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.magic_link_tokens
    ADD CONSTRAINT magic_link_tokens_user_id_fkey FOREIGN KEY (user_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: sessions sessions_user_id_fkey; Type: FK CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.sessions
    ADD CONSTRAINT sessions_user_id_fkey FOREIGN KEY (user_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: subject_group_members subject_group_members_added_by_fkey; Type: FK CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.subject_group_members
    ADD CONSTRAINT subject_group_members_added_by_fkey FOREIGN KEY (added_by) REFERENCES auth.users(id) ON DELETE SET NULL;


--
-- Name: subject_group_members subject_group_members_group_id_fkey; Type: FK CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.subject_group_members
    ADD CONSTRAINT subject_group_members_group_id_fkey FOREIGN KEY (group_id) REFERENCES auth.subject_groups(id) ON DELETE CASCADE;


--
-- Name: subject_group_members subject_group_members_member_group_id_fkey; Type: FK CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.subject_group_members
    ADD CONSTRAINT subject_group_members_member_group_id_fkey FOREIGN KEY (member_group_id) REFERENCES auth.subject_groups(id) ON DELETE CASCADE;


--
-- Name: subject_group_members subject_group_members_member_user_id_fkey; Type: FK CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.subject_group_members
    ADD CONSTRAINT subject_group_members_member_user_id_fkey FOREIGN KEY (member_user_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: user_favorites user_favorites_user_id_fkey; Type: FK CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.user_favorites
    ADD CONSTRAINT user_favorites_user_id_fkey FOREIGN KEY (user_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: user_files user_files_user_id_fkey; Type: FK CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.user_files
    ADD CONSTRAINT user_files_user_id_fkey FOREIGN KEY (user_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: user_recent_files user_recent_files_user_id_fkey; Type: FK CONSTRAINT; Schema: auth; Owner: -
--

ALTER TABLE ONLY auth.user_recent_files
    ADD CONSTRAINT user_recent_files_user_id_fkey FOREIGN KEY (user_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: calendar_events calendar_events_calendar_id_fkey; Type: FK CONSTRAINT; Schema: caldav; Owner: -
--

ALTER TABLE ONLY caldav.calendar_events
    ADD CONSTRAINT calendar_events_calendar_id_fkey FOREIGN KEY (calendar_id) REFERENCES caldav.calendars(id) ON DELETE CASCADE;


--
-- Name: calendar_properties calendar_properties_calendar_id_fkey; Type: FK CONSTRAINT; Schema: caldav; Owner: -
--

ALTER TABLE ONLY caldav.calendar_properties
    ADD CONSTRAINT calendar_properties_calendar_id_fkey FOREIGN KEY (calendar_id) REFERENCES caldav.calendars(id) ON DELETE CASCADE;


--
-- Name: calendar_todos calendar_todos_calendar_id_fkey; Type: FK CONSTRAINT; Schema: caldav; Owner: -
--

ALTER TABLE ONLY caldav.calendar_todos
    ADD CONSTRAINT calendar_todos_calendar_id_fkey FOREIGN KEY (calendar_id) REFERENCES caldav.calendars(id) ON DELETE CASCADE;


--
-- Name: calendars calendars_owner_id_fkey; Type: FK CONSTRAINT; Schema: caldav; Owner: -
--

ALTER TABLE ONLY caldav.calendars
    ADD CONSTRAINT calendars_owner_id_fkey FOREIGN KEY (owner_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: address_books address_books_owner_id_fkey; Type: FK CONSTRAINT; Schema: carddav; Owner: -
--

ALTER TABLE ONLY carddav.address_books
    ADD CONSTRAINT address_books_owner_id_fkey FOREIGN KEY (owner_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: contact_groups contact_groups_address_book_id_fkey; Type: FK CONSTRAINT; Schema: carddav; Owner: -
--

ALTER TABLE ONLY carddav.contact_groups
    ADD CONSTRAINT contact_groups_address_book_id_fkey FOREIGN KEY (address_book_id) REFERENCES carddav.address_books(id) ON DELETE CASCADE;


--
-- Name: contacts contacts_address_book_id_fkey; Type: FK CONSTRAINT; Schema: carddav; Owner: -
--

ALTER TABLE ONLY carddav.contacts
    ADD CONSTRAINT contacts_address_book_id_fkey FOREIGN KEY (address_book_id) REFERENCES carddav.address_books(id) ON DELETE CASCADE;


--
-- Name: group_memberships group_memberships_contact_id_fkey; Type: FK CONSTRAINT; Schema: carddav; Owner: -
--

ALTER TABLE ONLY carddav.group_memberships
    ADD CONSTRAINT group_memberships_contact_id_fkey FOREIGN KEY (contact_id) REFERENCES carddav.contacts(id) ON DELETE CASCADE;


--
-- Name: group_memberships group_memberships_group_id_fkey; Type: FK CONSTRAINT; Schema: carddav; Owner: -
--

ALTER TABLE ONLY carddav.group_memberships
    ADD CONSTRAINT group_memberships_group_id_fkey FOREIGN KEY (group_id) REFERENCES carddav.contact_groups(id) ON DELETE CASCADE;


--
-- Name: doc_sessions doc_sessions_file_id_fkey; Type: FK CONSTRAINT; Schema: collab; Owner: -
--

ALTER TABLE ONLY collab.doc_sessions
    ADD CONSTRAINT doc_sessions_file_id_fkey FOREIGN KEY (file_id) REFERENCES storage.files(id) ON DELETE CASCADE;


--
-- Name: faces faces_file_id_fkey; Type: FK CONSTRAINT; Schema: faces; Owner: -
--

ALTER TABLE ONLY faces.faces
    ADD CONSTRAINT faces_file_id_fkey FOREIGN KEY (file_id) REFERENCES storage.files(id) ON DELETE CASCADE;


--
-- Name: faces faces_person_id_fkey; Type: FK CONSTRAINT; Schema: faces; Owner: -
--

ALTER TABLE ONLY faces.faces
    ADD CONSTRAINT faces_person_id_fkey FOREIGN KEY (person_id) REFERENCES faces.persons(id) ON DELETE SET NULL;


--
-- Name: faces faces_user_id_fkey; Type: FK CONSTRAINT; Schema: faces; Owner: -
--

ALTER TABLE ONLY faces.faces
    ADD CONSTRAINT faces_user_id_fkey FOREIGN KEY (user_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: persons persons_user_id_fkey; Type: FK CONSTRAINT; Schema: faces; Owner: -
--

ALTER TABLE ONLY faces.persons
    ADD CONSTRAINT persons_user_id_fkey FOREIGN KEY (user_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: run_findings run_findings_run_id_fkey; Type: FK CONSTRAINT; Schema: jobs; Owner: -
--

ALTER TABLE ONLY jobs.run_findings
    ADD CONSTRAINT run_findings_run_id_fkey FOREIGN KEY (run_id) REFERENCES jobs.recoverable_runs(id) ON DELETE CASCADE;


--
-- Name: notifications notifications_user_id_fkey; Type: FK CONSTRAINT; Schema: notif; Owner: -
--

ALTER TABLE ONLY notif.notifications
    ADD CONSTRAINT notifications_user_id_fkey FOREIGN KEY (user_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: drives drives_default_for_user_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.drives
    ADD CONSTRAINT drives_default_for_user_fkey FOREIGN KEY (default_for_user) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: drives drives_root_folder_id_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.drives
    ADD CONSTRAINT drives_root_folder_id_fkey FOREIGN KEY (root_folder_id) REFERENCES storage.folders(id) ON DELETE CASCADE;


--
-- Name: external_mounts external_mounts_mount_folder_id_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.external_mounts
    ADD CONSTRAINT external_mounts_mount_folder_id_fkey FOREIGN KEY (mount_folder_id) REFERENCES storage.folders(id) ON DELETE CASCADE;


--
-- Name: external_mounts external_mounts_owner_id_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.external_mounts
    ADD CONSTRAINT external_mounts_owner_id_fkey FOREIGN KEY (owner_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: file_attached_blobs file_attached_blobs_file_id_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.file_attached_blobs
    ADD CONSTRAINT file_attached_blobs_file_id_fkey FOREIGN KEY (file_id) REFERENCES storage.files(id) ON DELETE CASCADE;


--
-- Name: file_content_touches file_content_touches_file_id_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.file_content_touches
    ADD CONSTRAINT file_content_touches_file_id_fkey FOREIGN KEY (file_id) REFERENCES storage.files(id) ON DELETE CASCADE;


--
-- Name: file_content_touches file_content_touches_user_id_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.file_content_touches
    ADD CONSTRAINT file_content_touches_user_id_fkey FOREIGN KEY (user_id) REFERENCES auth.users(id) ON DELETE CASCADE;


--
-- Name: files files_content_modified_by_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.files
    ADD CONSTRAINT files_content_modified_by_fkey FOREIGN KEY (content_modified_by) REFERENCES auth.users(id) ON DELETE SET NULL;


--
-- Name: files files_created_by_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.files
    ADD CONSTRAINT files_created_by_fkey FOREIGN KEY (created_by) REFERENCES auth.users(id) ON DELETE SET NULL;


--
-- Name: files files_drive_id_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.files
    ADD CONSTRAINT files_drive_id_fkey FOREIGN KEY (drive_id) REFERENCES storage.drives(id) ON DELETE CASCADE;


--
-- Name: files files_folder_id_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.files
    ADD CONSTRAINT files_folder_id_fkey FOREIGN KEY (folder_id) REFERENCES storage.folders(id) ON DELETE CASCADE;


--
-- Name: files files_updated_by_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.files
    ADD CONSTRAINT files_updated_by_fkey FOREIGN KEY (updated_by) REFERENCES auth.users(id) ON DELETE SET NULL;


--
-- Name: folders folders_created_by_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.folders
    ADD CONSTRAINT folders_created_by_fkey FOREIGN KEY (created_by) REFERENCES auth.users(id) ON DELETE SET NULL;


--
-- Name: folders folders_drive_id_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.folders
    ADD CONSTRAINT folders_drive_id_fkey FOREIGN KEY (drive_id) REFERENCES storage.drives(id) ON DELETE CASCADE;


--
-- Name: folders folders_parent_id_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.folders
    ADD CONSTRAINT folders_parent_id_fkey FOREIGN KEY (parent_id) REFERENCES storage.folders(id) ON DELETE CASCADE;


--
-- Name: folders folders_updated_by_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.folders
    ADD CONSTRAINT folders_updated_by_fkey FOREIGN KEY (updated_by) REFERENCES auth.users(id) ON DELETE SET NULL;


--
-- Name: webdav_dead_properties webdav_dead_properties_file_id_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.webdav_dead_properties
    ADD CONSTRAINT webdav_dead_properties_file_id_fkey FOREIGN KEY (file_id) REFERENCES storage.files(id) ON DELETE CASCADE;


--
-- Name: webdav_dead_properties webdav_dead_properties_folder_id_fkey; Type: FK CONSTRAINT; Schema: storage; Owner: -
--

ALTER TABLE ONLY storage.webdav_dead_properties
    ADD CONSTRAINT webdav_dead_properties_folder_id_fkey FOREIGN KEY (folder_id) REFERENCES storage.folders(id) ON DELETE CASCADE;


--
-- PostgreSQL database dump complete
--

\unrestrict QsvDeOLgkLFl5Jf1e6WgfF5hgt1eaEdeGG7RcZfLvb58zTPv7uoKu3ghx3HDZbS

