-- ============================================================================
-- Emergency security rules — see `src/infrastructure/services/security_rules/`.
--
-- `security.*` holds the last accepted bundle per feed (so a restart starts
-- with the last good rule set before the first fetch completes) and admin
-- overrides. Distinct from `admin.*` / `auth.*` because the bundle is
-- signed third-party content, not operator settings.
-- ============================================================================

CREATE SCHEMA IF NOT EXISTS security;

-- ─── rule_bundles ────────────────────────────────────────────────────────────
-- Latest ACCEPTED bundle per feed. Only written after signature, feed-name,
-- serial and compile checks pass; a refused bundle never lands here.
--
--   • `bundle_json` is the exact signed bytes (BYTEA, not JSONB): the
--     signature is over those bytes and is re-verified on every load, so a
--     row edited in the database, or a key the operator has since removed,
--     is refused rather than trusted.
--   • `serial` only ever goes up (enforced in code before the upsert, and
--     by the WHERE clause on the upsert itself).
--   • `fetched_at` — when this serial was accepted.
--   • `last_success_at` — last successful check of the feed, including
--     304 Not Modified. Drives the 24 h stale-feed warning.
CREATE TABLE security.rule_bundles (
    feed             TEXT        PRIMARY KEY,
    serial           BIGINT      NOT NULL CHECK (serial >= 0),
    bundle_json      BYTEA       NOT NULL,
    signature        BYTEA       NOT NULL,
    etag             TEXT,
    fetched_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_success_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- ─── rule_overrides ──────────────────────────────────────────────────────────
-- Admin "disable" / "force log-only" per rule. Tied to `revision`: when
-- upstream bumps a rule's revision the override stops applying and the new
-- revision is enforced until an admin reviews it.
--
-- `set_by` carries no FK on purpose: an override is an audit record and
-- must survive the admin's account being deleted.
CREATE TABLE security.rule_overrides (
    feed      TEXT        NOT NULL,
    rule_id   TEXT        NOT NULL,
    revision  INTEGER     NOT NULL CHECK (revision >= 0),
    state     TEXT        NOT NULL CHECK (state IN ('disabled', 'log')),
    reason    TEXT        NOT NULL CHECK (length(btrim(reason)) > 0),
    set_by    UUID        NOT NULL,
    set_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (feed, rule_id)
);
