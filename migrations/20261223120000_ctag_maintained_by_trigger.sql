-- Maintain `ctag` on write instead of deriving it per PROPFIND.
--
-- The previous commits serve a content-derived CalendarServer `getctag` by
-- running an aggregate over every member row on each PROPFIND. That is correct
-- by construction — a derived value cannot go stale — but it is O(n) in the
-- collection's size on a path DAVx5 polls.
--
-- This moves the SAME expression from read time to write time. The hash is
-- byte-for-byte the one those commits compute, extracted from
-- `content_ctags()` rather than retyped, so the stored value and the derived
-- one agree by construction and a consistency check can recompute and compare.
--
-- WHY A TRIGGER, not application code: `ctag` has existed on both tables since
-- `20260307000000_initial_schema.sql` with a NOT NULL DEFAULT, and nothing has
-- ever written it. Application code was meant to keep it current and did not —
-- across REST, CalDAV/CardDAV PUT/DELETE, batch import, trash and restore. A
-- trigger fires whichever path caused the change, including a manual
-- statement, so the tag is an invariant of the table rather than a promise each
-- call site has to keep.
--
-- WHY A HASH, not a bumped timestamp: a hash is verifiable — recompute it and
-- compare. A timestamp can only be trusted. It also does not move when an
-- idempotent PUT rewrites identical content, so clients do not resync for
-- nothing.
--
-- Three details copied from `20260626000000_tree_etag_statement_triggers.sql`,
-- which solved the same problem for `storage.folders.tree_modified_at`:
--
--   * STATEMENT-level triggers with transition tables, so a bulk import fires
--     once per statement rather than once per object;
--   * `IS DISTINCT FROM`, so a recompute that yields the same value writes
--     nothing and does not wake replicas;
--
-- NOT copied from it: its `ORDER BY id … FOR UPDATE`. That exists because a
-- tree bump locks a whole ANCESTOR CHAIN, and ordering stops two overlapping
-- chains deadlocking. Here each statement touches exactly the collections it
-- names, one row each, so there is no chain to order — and taking FOR UPDATE
-- actively CAUSES the deadlock it was meant to prevent: inserting a member
-- takes `FOR KEY SHARE` on the referenced collection row for the foreign key,
-- so two concurrent writers each hold a shared lock and each try to upgrade to
-- exclusive. `test_contact_sync_concurrent_writers_delta_contains_both` found
-- this as a 500/DatabaseError on the second writer.
--
-- A plain UPDATE of a non-key column takes `FOR NO KEY UPDATE`, which does not
-- conflict with the foreign key's share locks, so concurrent writers serialise
-- instead of deadlocking.

-- ── Calendars ────────────────────────────────────────────────────────────────

CREATE OR REPLACE FUNCTION caldav.refresh_calendar_ctags(target_ids uuid[])
RETURNS void
LANGUAGE plpgsql
AS $$
BEGIN
    UPDATE caldav.calendars c
       SET ctag =
           md5(
           c.updated_at::text || '|' || coalesce(c.color, '') || '|' ||
           coalesce((
           SELECT count(*)::text || ':' || coalesce(string_agg(
           e.id::text || '/' || coalesce(e.etag, '') || '/' || e.updated_at::text,
           ',' ORDER BY e.id), '')
           FROM caldav.calendar_events e WHERE e.calendar_id = c.id
           ), '') || '|' ||
           coalesce((
           SELECT count(*)::text || ':' || coalesce(string_agg(
           t.id::text || '/' || t.updated_at::text || '/' || md5(coalesce(t.ical_data, '')),
           ',' ORDER BY t.id), '')
           FROM caldav.calendar_todos t WHERE t.calendar_id = c.id
           ), '')
           )
     WHERE c.id = ANY(target_ids)
       AND c.ctag IS DISTINCT FROM
           md5(
           c.updated_at::text || '|' || coalesce(c.color, '') || '|' ||
           coalesce((
           SELECT count(*)::text || ':' || coalesce(string_agg(
           e.id::text || '/' || coalesce(e.etag, '') || '/' || e.updated_at::text,
           ',' ORDER BY e.id), '')
           FROM caldav.calendar_events e WHERE e.calendar_id = c.id
           ), '') || '|' ||
           coalesce((
           SELECT count(*)::text || ':' || coalesce(string_agg(
           t.id::text || '/' || t.updated_at::text || '/' || md5(coalesce(t.ical_data, '')),
           ',' ORDER BY t.id), '')
           FROM caldav.calendar_todos t WHERE t.calendar_id = c.id
           ), '')
           );
END;
$$;

CREATE OR REPLACE FUNCTION caldav.calendar_members_bump_ctag()
RETURNS trigger
LANGUAGE plpgsql
AS $$
DECLARE
    ids uuid[];
BEGIN
    -- Both transition tables are declared on UPDATE; only one exists on
    -- INSERT or DELETE, hence the per-operation branches.
    IF TG_OP = 'INSERT' THEN
        SELECT array_agg(DISTINCT calendar_id) INTO ids FROM new_rows;
    ELSIF TG_OP = 'DELETE' THEN
        SELECT array_agg(DISTINCT calendar_id) INTO ids FROM old_rows;
    ELSE
        SELECT array_agg(DISTINCT calendar_id) INTO ids
          FROM (SELECT calendar_id FROM old_rows
                UNION SELECT calendar_id FROM new_rows) u;
    END IF;

    IF ids IS NOT NULL THEN
        PERFORM caldav.refresh_calendar_ctags(ids);
    END IF;
    RETURN NULL;
END;
$$;

-- ── Address books ────────────────────────────────────────────────────────────

CREATE OR REPLACE FUNCTION carddav.refresh_address_book_ctags(target_ids uuid[])
RETURNS void
LANGUAGE plpgsql
AS $$
BEGIN
    UPDATE carddav.address_books b
       SET ctag =
           md5(
           b.updated_at::text || '|' || coalesce(b.color, '') || '|' ||
           coalesce((
           SELECT count(*)::text || ':' || coalesce(string_agg(
           c.id::text || '/' || c.etag || '/' || c.updated_at::text,
           ',' ORDER BY c.id), '')
           FROM carddav.contacts c WHERE c.address_book_id = b.id
           ), '')
           )
     WHERE b.id = ANY(target_ids)
       AND b.ctag IS DISTINCT FROM
           md5(
           b.updated_at::text || '|' || coalesce(b.color, '') || '|' ||
           coalesce((
           SELECT count(*)::text || ':' || coalesce(string_agg(
           c.id::text || '/' || c.etag || '/' || c.updated_at::text,
           ',' ORDER BY c.id), '')
           FROM carddav.contacts c WHERE c.address_book_id = b.id
           ), '')
           );
END;
$$;

CREATE OR REPLACE FUNCTION carddav.contacts_bump_ctag()
RETURNS trigger
LANGUAGE plpgsql
AS $$
DECLARE
    ids uuid[];
BEGIN
    IF TG_OP = 'INSERT' THEN
        SELECT array_agg(DISTINCT address_book_id) INTO ids FROM new_rows;
    ELSIF TG_OP = 'DELETE' THEN
        SELECT array_agg(DISTINCT address_book_id) INTO ids FROM old_rows;
    ELSE
        SELECT array_agg(DISTINCT address_book_id) INTO ids
          FROM (SELECT address_book_id FROM old_rows
                UNION SELECT address_book_id FROM new_rows) u;
    END IF;

    IF ids IS NOT NULL THEN
        PERFORM carddav.refresh_address_book_ctags(ids);
    END IF;
    RETURN NULL;
END;
$$;

-- ── Triggers ─────────────────────────────────────────────────────────────────

DROP TRIGGER IF EXISTS calendar_events_bump_ctag_ins ON caldav.calendar_events;
CREATE TRIGGER calendar_events_bump_ctag_ins
    AFTER INSERT ON caldav.calendar_events
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION caldav.calendar_members_bump_ctag();

DROP TRIGGER IF EXISTS calendar_events_bump_ctag_upd ON caldav.calendar_events;
CREATE TRIGGER calendar_events_bump_ctag_upd
    AFTER UPDATE ON caldav.calendar_events
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION caldav.calendar_members_bump_ctag();

DROP TRIGGER IF EXISTS calendar_events_bump_ctag_del ON caldav.calendar_events;
CREATE TRIGGER calendar_events_bump_ctag_del
    AFTER DELETE ON caldav.calendar_events
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION caldav.calendar_members_bump_ctag();

DROP TRIGGER IF EXISTS calendar_todos_bump_ctag_ins ON caldav.calendar_todos;
CREATE TRIGGER calendar_todos_bump_ctag_ins
    AFTER INSERT ON caldav.calendar_todos
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION caldav.calendar_members_bump_ctag();

DROP TRIGGER IF EXISTS calendar_todos_bump_ctag_upd ON caldav.calendar_todos;
CREATE TRIGGER calendar_todos_bump_ctag_upd
    AFTER UPDATE ON caldav.calendar_todos
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION caldav.calendar_members_bump_ctag();

DROP TRIGGER IF EXISTS calendar_todos_bump_ctag_del ON caldav.calendar_todos;
CREATE TRIGGER calendar_todos_bump_ctag_del
    AFTER DELETE ON caldav.calendar_todos
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION caldav.calendar_members_bump_ctag();

DROP TRIGGER IF EXISTS contacts_bump_ctag_ins ON carddav.contacts;
CREATE TRIGGER contacts_bump_ctag_ins
    AFTER INSERT ON carddav.contacts
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION carddav.contacts_bump_ctag();

DROP TRIGGER IF EXISTS contacts_bump_ctag_upd ON carddav.contacts;
CREATE TRIGGER contacts_bump_ctag_upd
    AFTER UPDATE ON carddav.contacts
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION carddav.contacts_bump_ctag();

DROP TRIGGER IF EXISTS contacts_bump_ctag_del ON carddav.contacts;
CREATE TRIGGER contacts_bump_ctag_del
    AFTER DELETE ON carddav.contacts
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION carddav.contacts_bump_ctag();

-- The collections' own `updated_at` and `color` are part of the hash, so a
-- PROPPATCH that renames a calendar or recolours it must bump the tag too.
-- Row-level here: a collection update touches one row, and a statement-level
-- trigger on the same table would recurse through its own UPDATE.

CREATE OR REPLACE FUNCTION caldav.calendar_self_bump_ctag()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    PERFORM caldav.refresh_calendar_ctags(ARRAY[NEW.id]);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION carddav.address_book_self_bump_ctag()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    PERFORM carddav.refresh_address_book_ctags(ARRAY[NEW.id]);
    RETURN NULL;
END;
$$;

DROP TRIGGER IF EXISTS calendars_self_bump_ctag ON caldav.calendars;
CREATE TRIGGER calendars_self_bump_ctag
    AFTER UPDATE OF updated_at, color ON caldav.calendars
    FOR EACH ROW
    WHEN (OLD.updated_at IS DISTINCT FROM NEW.updated_at
          OR OLD.color IS DISTINCT FROM NEW.color)
    EXECUTE FUNCTION caldav.calendar_self_bump_ctag();

DROP TRIGGER IF EXISTS address_books_self_bump_ctag ON carddav.address_books;
CREATE TRIGGER address_books_self_bump_ctag
    AFTER UPDATE OF updated_at, color ON carddav.address_books
    FOR EACH ROW
    WHEN (OLD.updated_at IS DISTINCT FROM NEW.updated_at
          OR OLD.color IS DISTINCT FROM NEW.color)
    EXECUTE FUNCTION carddav.address_book_self_bump_ctag();

-- A collection CREATED after this migration must get a tag too. Without this
-- a fresh MKCALENDAR keeps the initial schema's literal '0' until its first
-- member write, and a client polling an empty new calendar sees a tag that
-- never changes — which `tests/api/dav_ctag_maintained.hurl` caught on its
-- first run, because the backfill below only covers rows that already existed.
--
-- No recursion: `refresh_*_ctags` sets only `ctag`, and the UPDATE triggers
-- above are `UPDATE OF updated_at, color`, so they do not fire for it.

DROP TRIGGER IF EXISTS calendars_init_ctag ON caldav.calendars;
CREATE TRIGGER calendars_init_ctag
    AFTER INSERT ON caldav.calendars
    FOR EACH ROW
    EXECUTE FUNCTION caldav.calendar_self_bump_ctag();

DROP TRIGGER IF EXISTS address_books_init_ctag ON carddav.address_books;
CREATE TRIGGER address_books_init_ctag
    AFTER INSERT ON carddav.address_books
    FOR EACH ROW
    EXECUTE FUNCTION carddav.address_book_self_bump_ctag();

-- ── Backfill ─────────────────────────────────────────────────────────────────
-- Every existing collection still holds the initial schema's literal '0'.

SELECT caldav.refresh_calendar_ctags(array_agg(id)) FROM caldav.calendars;
SELECT carddav.refresh_address_book_ctags(array_agg(id)) FROM carddav.address_books;
