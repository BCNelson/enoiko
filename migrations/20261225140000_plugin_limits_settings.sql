-- =============================================================
-- Plugin limit overrides, settings values, per-call timeout
-- =============================================================
-- docs/plan/plugin-actions-and-permissions.md § Limits and § Settings.
-- Both tables hold admin decisions, like plugin.grants, and go when the
-- plugin is removed.

-- An admin's override of one limit. The effective value is this, else the
-- manifest's recommendation, else the instance default, always capped at
-- the instance ceiling (applied in code, so a lowered ceiling takes effect
-- without rewriting rows).
CREATE TABLE IF NOT EXISTS plugin.limit_overrides (
    plugin_id   TEXT        NOT NULL,
    key         TEXT        NOT NULL,
    value       BIGINT      NOT NULL CHECK (value >= 1),
    decided_by  UUID        NULL REFERENCES auth.users (id) ON DELETE SET NULL,
    decided_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (plugin_id, key)
);

-- One setting's value, checked against the manifest's schema when written.
-- Kept when an upgrade changes the field; a value the new schema refuses is
-- reported and not used.
CREATE TABLE IF NOT EXISTS plugin.settings (
    plugin_id   TEXT        NOT NULL,
    key         TEXT        NOT NULL,
    value       JSONB       NOT NULL,
    decided_by  UUID        NULL REFERENCES auth.users (id) ON DELETE SET NULL,
    decided_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (plugin_id, key)
);

-- The action timeout in force when the call was made: a call outlives the
-- run that made it, and may be executed by recovery after a restart.
ALTER TABLE plugin.calls
    ADD COLUMN IF NOT EXISTS timeout_ms BIGINT NOT NULL DEFAULT 300000
        CHECK (timeout_ms >= 1);
