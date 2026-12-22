-- =============================================================
-- Plugin event deliveries: the durable queue
-- =============================================================
-- docs/plan/plugin-actions-and-permissions.md § Execution model.
--
-- One row per (event, subscribed plugin). An event is fanned out at
-- enqueue time to every plugin subscribed to it, so each plugin's
-- deliveries succeed, retry and get stuck independently.
--
-- States:  queued → running → done
--                          ↘ retrying → (queued again at next_attempt_at)
--                          ↘ stuck     (attempts exhausted, or input the
--                                       plugin can never accept)
--          queued | retrying | stuck → cancelled   (admin, or plugin removed)
--
-- `retrying` rows are claimable once `next_attempt_at` passes, exactly
-- like `queued` ones; the separate state exists so an operator can see
-- which deliveries have already failed at least once.
--
-- Claiming is `FOR UPDATE SKIP LOCKED` plus a lease (`lease_until`), so
-- several server instances can drain one table, and a delivery whose
-- runner died is reclaimed when its lease expires instead of being lost.
--
-- Producers that run inside a transaction (a deactivation, say) insert
-- the row in THAT transaction: the outbox pattern, so an event is never
-- lost and never delivered for work that rolled back.
CREATE SCHEMA IF NOT EXISTS plugin;

CREATE TABLE IF NOT EXISTS plugin.deliveries (
    id              UUID PRIMARY KEY,
    plugin_id       TEXT        NOT NULL,
    event           TEXT        NOT NULL,
    -- The PluginInput.context fields, minus the plugin id (which is the
    -- row's own) — kept as columns so the admin view can filter on them.
    user_id         TEXT        NULL,
    invocation_id   TEXT        NOT NULL,
    payload         JSONB       NOT NULL,
    state           TEXT        NOT NULL DEFAULT 'queued'
        CHECK (state IN ('queued', 'running', 'done', 'retrying', 'stuck', 'cancelled')),
    -- 0..=100, higher first. Step 3 (scheduling) sets it from the
    -- manifest; every delivery is 50 until then.
    priority        SMALLINT    NOT NULL DEFAULT 50
        CHECK (priority BETWEEN 0 AND 100),
    attempts        INTEGER     NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    max_attempts    INTEGER     NOT NULL CHECK (max_attempts >= 1),
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    lease_until     TIMESTAMPTZ NULL,
    -- Stable machine-readable outcome key of the last failed attempt
    -- (`trap`, `timeout`, `worker_failed`, …) and its human detail.
    last_reason     TEXT        NULL,
    last_error      TEXT        NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at     TIMESTAMPTZ NULL,
    -- A running row always holds a lease; nothing else does.
    CONSTRAINT deliveries_lease_iff_running
        CHECK ((state = 'running') = (lease_until IS NOT NULL)),
    -- Terminal rows carry their finish time; live ones do not.
    CONSTRAINT deliveries_finished_iff_terminal
        CHECK ((state IN ('done', 'stuck', 'cancelled')) = (finished_at IS NOT NULL))
);

-- The claim query: per plugin, the claimable rows in priority order.
CREATE INDEX IF NOT EXISTS deliveries_claimable_idx
    ON plugin.deliveries (plugin_id, priority DESC, created_at)
    WHERE state IN ('queued', 'retrying');

-- Expired-lease recovery scans only running rows.
CREATE INDEX IF NOT EXISTS deliveries_running_lease_idx
    ON plugin.deliveries (lease_until)
    WHERE state = 'running';

-- The admin view (one plugin, newest first) and the retention prune
-- (terminal rows by age).
CREATE INDEX IF NOT EXISTS deliveries_plugin_created_idx
    ON plugin.deliveries (plugin_id, created_at DESC);
CREATE INDEX IF NOT EXISTS deliveries_finished_idx
    ON plugin.deliveries (finished_at)
    WHERE finished_at IS NOT NULL;
