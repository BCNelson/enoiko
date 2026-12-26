-- =============================================================
-- Plugin host calls and wake-ups (ABI v1)
-- =============================================================
-- docs/plan/plugin-actions-and-permissions.md § Execution model,
-- § Retries and idempotency keys.
--
-- A plugin's `call(action, args, key?)` writes one row here and returns its
-- id at once; the action runs on the server, outside the plugin's run, and
-- OUTLIVES it: a call keeps going whether the run that submitted it ends,
-- fails or times out.
--
-- States:  pending → running → done | failed
--          pending → cancelled          (`call_cancel`, before it starts)
--
-- Idempotency: `(plugin_id, idempotency_key)` is unique. Submitting an
-- existing key returns the existing call; the same key with different
-- arguments is refused. Keys live as long as their call row, which is
-- pruned `OXICLOUD_PLUGIN_CALL_RETENTION_DAYS` after it finishes; after
-- that, the same key makes a new call.
--
-- `lease_until` is held while an action runs, so a server that dies
-- mid-action has its call failed as `interrupted` by another instance's
-- recovery sweep, instead of it staying `running` forever. The action may
-- or may not have taken effect: the plugin learns `interrupted`, and
-- re-submitting under a NEW key is its explicit choice to try again.
CREATE TABLE IF NOT EXISTS plugin.calls (
    id              UUID PRIMARY KEY,
    plugin_id       TEXT        NOT NULL,
    action          TEXT        NOT NULL,
    args            JSONB       NOT NULL,
    idempotency_key TEXT        NULL CHECK (octet_length(idempotency_key) <= 256),
    state           TEXT        NOT NULL DEFAULT 'pending'
        CHECK (state IN ('pending', 'running', 'done', 'failed', 'cancelled')),
    result          JSONB       NULL,
    error_code      TEXT        NULL,
    error_message   TEXT        NULL,
    -- The delivery whose run submitted it. No FK: deliveries are pruned
    -- on their own schedule.
    delivery_id     UUID        NULL,
    lease_until     TIMESTAMPTZ NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at      TIMESTAMPTZ NULL,
    finished_at     TIMESTAMPTZ NULL,
    CONSTRAINT calls_finished_iff_terminal
        CHECK ((state IN ('done', 'failed', 'cancelled')) = (finished_at IS NOT NULL)),
    CONSTRAINT calls_lease_iff_running
        CHECK ((state = 'running') = (lease_until IS NOT NULL)),
    CONSTRAINT calls_done_has_result CHECK (state <> 'done' OR result IS NOT NULL),
    CONSTRAINT calls_failed_has_error CHECK (state <> 'failed' OR error_code IS NOT NULL)
);

CREATE UNIQUE INDEX IF NOT EXISTS calls_idempotency_idx
    ON plugin.calls (plugin_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;

-- The recovery sweep: unfinished calls only.
CREATE INDEX IF NOT EXISTS calls_unfinished_idx
    ON plugin.calls (state, created_at)
    WHERE state IN ('pending', 'running');

CREATE INDEX IF NOT EXISTS calls_finished_idx
    ON plugin.calls (finished_at)
    WHERE finished_at IS NOT NULL;

-- `wake_on(call, priority, tag)`: when the call finishes, queue a
-- `plugin.call_completed` delivery at `priority`. At most one registration
-- per call; registering again replaces it. `fired_at` is set in the SAME
-- transaction that queues the delivery, and the call's completion and the
-- registration both lock the call row, so a completion is never missed and
-- never delivered twice.
CREATE TABLE IF NOT EXISTS plugin.wakeups (
    call_id    UUID        PRIMARY KEY REFERENCES plugin.calls (id) ON DELETE CASCADE,
    plugin_id  TEXT        NOT NULL,
    priority   SMALLINT    NOT NULL CHECK (priority BETWEEN 0 AND 100),
    tag        TEXT        NULL CHECK (octet_length(tag) <= 256),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    fired_at   TIMESTAMPTZ NULL
);
