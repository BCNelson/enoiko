-- =============================================================
-- Plugin queue rollups and alerts
-- =============================================================
-- docs/plan/plugin-actions-and-permissions.md § Queue metrics and fuel
-- alerts. Prometheus holds the live series; the admin UI cannot read
-- Prometheus, so the server also keeps one row per plugin per minute here.
--
-- Several server instances may write the same minute: each upserts its own
-- numbers, combined with GREATEST for maxima and percentiles (an
-- over-estimate, never an under-estimate) and with + for totals.
CREATE TABLE IF NOT EXISTS plugin.queue_rollups (
    plugin_id              TEXT        NOT NULL,
    minute                 TIMESTAMPTZ NOT NULL,
    max_depth              INTEGER     NOT NULL DEFAULT 0,
    max_bytes              BIGINT      NOT NULL DEFAULT 0,
    wait_p50_ms            BIGINT      NULL,
    wait_p95_ms            BIGINT      NULL,
    fuel_blocked_ms        BIGINT      NOT NULL DEFAULT 0,
    concurrency_blocked_ms BIGINT      NOT NULL DEFAULT 0,
    runs                   BIGINT      NOT NULL DEFAULT 0,
    fuel_used              BIGINT      NOT NULL DEFAULT 0,
    -- Deliveries created in this minute: the arrival rate the fuel
    -- suggestion is computed from.
    enqueued               BIGINT      NOT NULL DEFAULT 0,
    PRIMARY KEY (plugin_id, minute),
    CONSTRAINT queue_rollups_minute_aligned CHECK (minute = date_trunc('minute', minute))
);

CREATE INDEX IF NOT EXISTS queue_rollups_minute_idx ON plugin.queue_rollups (minute);

-- One row per incident. `fuel_starved`: at most one unresolved per plugin.
-- `delivery_stuck`: one per stuck delivery.
--
-- States: open → resolved, or open ⇄ capped → resolved. `capped` means the
-- plugin is still short of fuel and the ideal rate is above the instance
-- ceiling, so raising the plugin's rate alone cannot fix it. It stays
-- visible until the load drops or the ceiling is raised.
CREATE TABLE IF NOT EXISTS plugin.alerts (
    id           UUID        PRIMARY KEY,
    plugin_id    TEXT        NOT NULL,
    kind         TEXT        NOT NULL CHECK (kind IN ('fuel_starved', 'delivery_stuck')),
    state        TEXT        NOT NULL CHECK (state IN ('open', 'capped', 'resolved')),
    delivery_id  UUID        NULL,
    -- The suggestion and the numbers behind it, for the UI.
    detail       JSONB       NOT NULL DEFAULT '{}'::jsonb,
    opened_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- When the condition was last seen clear; it resolves after a full
    -- window clear.
    clear_since  TIMESTAMPTZ NULL,
    resolved_at  TIMESTAMPTZ NULL,
    CONSTRAINT alerts_resolved_iff_resolved_at
        CHECK ((state = 'resolved') = (resolved_at IS NOT NULL)),
    CONSTRAINT alerts_stuck_names_delivery
        CHECK ((kind = 'delivery_stuck') = (delivery_id IS NOT NULL))
);

CREATE UNIQUE INDEX IF NOT EXISTS alerts_one_fuel_incident_idx
    ON plugin.alerts (plugin_id)
    WHERE kind = 'fuel_starved' AND state <> 'resolved';

CREATE UNIQUE INDEX IF NOT EXISTS alerts_one_per_stuck_delivery_idx
    ON plugin.alerts (delivery_id)
    WHERE kind = 'delivery_stuck';

CREATE INDEX IF NOT EXISTS alerts_plugin_idx ON plugin.alerts (plugin_id, opened_at DESC);
