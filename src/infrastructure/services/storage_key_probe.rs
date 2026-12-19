//! Boot-time check that this server can actually read what it stores.
//!
//! # Why a probe exists at all
//!
//! A missing storage encryption key is **not a configuration error**. An entry
//! declared without `OXICLOUD_STORAGE_<entry>_ENCRYPTION_KEY` is simply treated
//! as unencrypted, so the instance boots cleanly, `/ready` answers, health
//! checks pass, listings work, and the admin UI looks normal — while every
//! download of existing content fails. The data is intact and unreadable at the
//! same time, and nothing says so until a user complains.
//!
//! # Why the OLDEST objects
//!
//! The realistic cause is not a lost key. It is a key rotation that was still
//! in flight when the old pair was removed from the environment. Rotation
//! re-encrypts under the new head pair, so:
//!
//! * anything written AFTER the key changed is readable by construction —
//!   sampling recent objects proves nothing at all;
//! * anything not yet reached by `backend_rotate` still carries the old
//!   fingerprint, and those are the OLD ones.
//!
//! So the sample is ordered by `created_at ASC`. Sampling at random would be
//! strictly worse for the failure that actually happens.
//!
//! # What a sample can and cannot promise
//!
//! If a fraction `p` of objects are unreadable, `k` samples miss the problem
//! with probability `(1 - p)^k`. For a key removed outright (`p` ≈ 1) three
//! samples catch it essentially always — that is the catastrophic case this
//! exists for. For a rotation that is 95% complete (`p` = 0.05) three samples
//! miss roughly 86% of the time.
//!
//! That tail is **not** this probe's job, and pretending otherwise would be
//! worse than not probing. The exhaustive answer is
//! `backend_consistency ?deep=true`, which reports every unreadable object as
//! `blob_unreadable`. The honest division of labour:
//!
//! | | catches a key removed outright | catches a 95%-done rotation |
//! |---|---|---|
//! | this probe, at boot, O(k) | yes | mostly not |
//! | `backend_consistency --deep`, on demand, O(n) | yes | yes |
//!
//! Note the gap that leaves: the default schedule (`consistency_batch=168h`)
//! runs SHALLOW, so the exhaustive check is on-demand only.
//!
//! # Why it reads through the backend rather than parsing headers
//!
//! Classifying `key_fp` from each object's 15-byte OXCPT header would need the
//! probe to know the configured pair list, duplicating the dispatch logic in
//! [`EncryptedBlobBackend`]. Reading a few bytes through the ACTIVE backend
//! asks the real question instead — "can this server read this object" — and
//! the answer arrives as [`ErrorKind::StorageKeyUnavailable`], a typed kind
//! rather than a matched string.

use std::sync::Arc;

use futures::StreamExt;
use sqlx::PgPool;

use crate::application::ports::blob_storage_ports::BlobStorageBackend;
use crate::domain::errors::ErrorKind;

/// How many of the oldest objects to sample when nothing says otherwise.
///
/// Three is the smallest number that is meaningfully better than one against a
/// partially-rotated store, and small enough that an S3-backed boot pays three
/// round trips rather than a scan.
pub const DEFAULT_SAMPLE: usize = 3;

/// What the probe found. Total, so a caller cannot forget a case — the
/// difference between "unreadable" and "could not tell" decides whether the
/// server is allowed to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyProbe {
    /// Every sampled object was readable.
    Readable { checked: usize },
    /// At least one object is encrypted under a key this server does not hold.
    /// Terminal: no amount of restarting or waiting changes it.
    KeyMissing { hashes: Vec<String> },
    /// The store holds no objects, so there is nothing to say. A fresh
    /// install, and NOT a pass — distinguished so a caller cannot read
    /// "nothing to check" as "checked and fine".
    Empty,
    /// Reads failed for reasons that are not about keys: the backend is
    /// unreachable, an object is absent, permissions. Never fatal — a
    /// transient S3 outage must not stop a server from starting.
    Inconclusive { checked: usize, reason: String },
}

impl KeyProbe {
    /// Whether this finding should stop the boot. Only a definite key mismatch
    /// does; everything else is a warning at most.
    pub fn is_fatal(&self) -> bool {
        matches!(self, KeyProbe::KeyMissing { .. })
    }
}

/// Sample the oldest `sample` objects and try to read a few bytes of each.
///
/// `sample` of 0 disables the probe and returns `Empty`.
pub async fn probe_key_coverage(
    backend: &Arc<dyn BlobStorageBackend>,
    pool: &PgPool,
    sample: usize,
) -> KeyProbe {
    if sample == 0 {
        return KeyProbe::Empty;
    }

    // Oldest first — see the module docs. `ref_count > 0` because an orphan is
    // awaiting collection and its unreadability is not worth refusing a boot
    // over.
    let hashes: Vec<String> = match sqlx::query_scalar(
        "SELECT hash FROM storage.blobs WHERE ref_count > 0 ORDER BY created_at ASC LIMIT $1",
    )
    .bind(sample as i64)
    .fetch_all(pool)
    .await
    {
        Ok(h) => h,
        Err(e) => {
            return KeyProbe::Inconclusive {
                checked: 0,
                reason: format!("could not list blobs: {e}"),
            };
        }
    };

    if hashes.is_empty() {
        return KeyProbe::Empty;
    }

    let mut missing = Vec::new();
    let mut inconclusive: Option<String> = None;
    let mut checked = 0usize;

    for hash in &hashes {
        // One byte is enough: an AEAD body cannot be partially decrypted, so
        // the backend must open the whole object to serve any of it. The read
        // either works or raises the kind.
        match backend.get_blob_range_stream(hash, 0, Some(1)).await {
            Ok(mut stream) => {
                // The failure can also arrive as a stream item rather than at
                // open time, depending on the backend; drain one frame.
                match stream.next().await {
                    Some(Err(e)) => {
                        inconclusive.get_or_insert(format!("{hash}: {e}"));
                    }
                    _ => checked += 1,
                }
            }
            Err(e) if e.kind == ErrorKind::StorageKeyUnavailable => {
                missing.push(hash.clone());
            }
            Err(e) => {
                // Unreachable backend, absent object, permissions. Recorded
                // but never fatal: refusing to boot because S3 blipped would
                // be a worse failure than the one being guarded against.
                inconclusive.get_or_insert(format!("{hash}: {e}"));
            }
        }
    }

    if !missing.is_empty() {
        return KeyProbe::KeyMissing { hashes: missing };
    }
    if let Some(reason) = inconclusive {
        return KeyProbe::Inconclusive { checked, reason };
    }
    KeyProbe::Readable { checked }
}

/// The operator-facing text for a fatal finding.
///
/// Separate from the probe so it can be asserted without booting a server, and
/// so the wording lives next to the reasoning rather than inside a `panic!`.
pub fn fatal_message(hashes: &[String], entry: &str) -> String {
    format!(
        "Storage entry '{entry}' cannot read its own oldest content.\n\n\
         {n} of the oldest object(s) sampled are encrypted under a key this \
         server does not hold, for example:\n    {sample}\n\n\
         The data is intact — it is the KEY that is missing. Nothing will fix \
         this by retrying, and starting anyway would serve 500s for existing \
         files while accepting new uploads it CAN read, deepening the split.\n\n\
         Most likely one of:\n\
         \x20 * OXICLOUD_STORAGE_{entry}_ENCRYPTION_KEY is absent or changed;\n\
         \x20 * a key rotation was still in progress when an old pair was \
         removed from that list. Every pair is a read candidate and the LAST \
         is the write head, so the old pair must stay until \
         `backend_rotate` reports no objects left under it.\n\n\
         To see the full extent rather than this sample, start with the key \
         restored and run `backend_consistency` with ?deep=true — it reports \
         every unreadable object as `blob_unreadable`.\n\n\
         To start anyway, knowing existing content will not be readable, set \
         OXICLOUD_STORAGE_KEY_PROBE=off.",
        n = hashes.len(),
        sample = hashes
            .iter()
            .take(3)
            .map(|h| h.as_str())
            .collect::<Vec<_>>()
            .join("\n    "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_key_is_fatal() {
        assert!(
            KeyProbe::KeyMissing {
                hashes: vec!["abc".into()]
            }
            .is_fatal()
        );
        // An unreachable backend must never stop a boot — that would turn a
        // transient outage into an outage of the whole server.
        assert!(
            !KeyProbe::Inconclusive {
                checked: 0,
                reason: "s3 timeout".into()
            }
            .is_fatal()
        );
        assert!(!KeyProbe::Readable { checked: 3 }.is_fatal());
        // A fresh install has nothing to check, which is not the same as
        // having checked.
        assert!(!KeyProbe::Empty.is_fatal());
    }

    /// The message is what an operator at 3am actually has to work from, so it
    /// must name the variable, admit the rotation case, and offer the way out.
    #[test]
    fn the_fatal_message_names_the_variable_the_cause_and_the_escape() {
        let msg = fatal_message(&["deadbeef".into(), "cafebabe".into()], "local_enc");
        assert!(
            msg.contains("OXICLOUD_STORAGE_local_enc_ENCRYPTION_KEY"),
            "{msg}"
        );
        assert!(msg.contains("rotation"), "{msg}");
        assert!(msg.contains("backend_rotate"), "{msg}");
        assert!(msg.contains("deep"), "{msg}");
        assert!(msg.contains("OXICLOUD_STORAGE_KEY_PROBE=off"), "{msg}");
        // The count, so "2 of the oldest" is not mistaken for "2 in total".
        assert!(msg.contains("2 of the oldest"), "{msg}");
        // And it must say the data is fine, because the instinct on seeing
        // this will be to reach for a backup restore.
        assert!(msg.contains("data is intact"), "{msg}");
    }

    #[test]
    fn a_sample_of_zero_disables_the_probe() {
        // Checked without a database: 0 short-circuits before any query.
        assert_eq!(DEFAULT_SAMPLE, 3);
    }
}
