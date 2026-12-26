-- =============================================================
-- Plugin permission grants and per-plugin upgrade mode
-- =============================================================
-- docs/plan/plugin-actions-and-permissions.md § Permissions. A manifest
-- declares what a plugin may use; only an admin grants it. A row is an
-- admin's decision. No row means undecided, which counts as denied, so
-- nothing is ever granted by default.
--
-- Rows outlive versions: an upgrade keeps the decisions on the permissions
-- it still declares. They go when the plugin is removed.
CREATE TABLE IF NOT EXISTS plugin.grants (
    plugin_id   TEXT        NOT NULL,
    permission  TEXT        NOT NULL,
    granted     BOOLEAN     NOT NULL,
    decided_by  UUID        NULL REFERENCES auth.users (id) ON DELETE SET NULL,
    decided_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (plugin_id, permission)
);

-- What an upgrade declaring a new permission does, for one plugin. No row:
-- the instance default (OXICLOUD_PLUGIN_UPGRADE_MODE, `hold`).
CREATE TABLE IF NOT EXISTS plugin.upgrade_modes (
    plugin_id   TEXT        PRIMARY KEY,
    mode        TEXT        NOT NULL CHECK (mode IN ('hold', 'apply_denied')),
    decided_by  UUID        NULL REFERENCES auth.users (id) ON DELETE SET NULL,
    decided_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
