-- `storage.blobs.stored_bytes` — how many bytes the BACKEND holds.
--
-- §0b of `docs/plan/backup-and-restore.md`, pulled forward from
-- `docs/plan/chunk-compression.md` because the backup manifest needs the
-- number immediately and two live meanings of "blob bytes" is how an
-- ambiguity gets baked into a format.
--
-- `size` keeps meaning LOGICAL — plaintext bytes, what the file layer sees
-- and what quota is computed from. `stored_bytes` is the on-backend size:
-- OXCPT header + nonce + ciphertext + tag today, and after compression ships
-- it diverges by the compression ratio, which is the number an operator
-- actually asks about ("how much disk did this save?").
--
-- NULLABLE, and NULL means "not measured", never "zero":
--
--   * New writes populate it exactly and for free — `put_blob*` already
--     RETURNS the byte count it handed the backend, and every caller was
--     discarding it. No heuristic and no sweep.
--   * Existing rows stay NULL. Backfilling them means reading every object
--     off the backend, which is `backend_consistency` work (and arrives with
--     the compression plan's repair sweep), not a migration's.
--
-- So a consumer MUST treat `SUM(stored_bytes)` as a LOWER BOUND while any
-- NULL remains, and say so rather than reporting a confidently wrong total.
-- The backup manifest does exactly that: `blob_bytes` beside a coverage
-- count, never a bare sum.
--
-- One accuracy caveat, deliberately not worked around here. The write path
-- is idempotent-skip: when the object already exists the backend writes
-- nothing and returns the length it WOULD have written. That equals the
-- stored length for the same plaintext under the same format pair, which is
-- the normal case. It is wrong where the existing object predates the
-- current format (a legacy plaintext blob, or an older key with a different
-- header), and `backend_rotate` is what converges those. A wrong value here
-- is a reporting inaccuracy, never a correctness problem: nothing reads
-- `stored_bytes` to find, verify or serve content.

ALTER TABLE storage.blobs ADD COLUMN IF NOT EXISTS stored_bytes BIGINT;

COMMENT ON COLUMN storage.blobs.stored_bytes IS
    'On-backend byte count (header + nonce + ciphertext + tag; compression ratio once it ships). NULL = not measured, never zero — treat SUM() as a lower bound. `size` stays logical/plaintext.';
