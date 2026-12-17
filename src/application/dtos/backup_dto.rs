//! Backup bundle manifest — §1 of `docs/plan/backup-and-restore.md`.
//!
//! A bundle is a directory:
//!
//! ```text
//! backup-<version>-<timestampZ>/
//!   manifest.json      this type
//!   dump.sql           `-F c` for DR, plain for a CI fixture
//!   blobs/             content-addressed, inherently incremental
//!   expected.json      CI-fixture profile only (§4)
//! ```
//!
//! Without the manifest you have two artifacts and a hope: nothing says which
//! schema the dump expects, which blob format the bytes are in, or whether the
//! copy finished.
//!
//! **The manifest is written LAST.** A bundle that has one is, by
//! construction, a bundle whose dump and blobs completed — so the file doubles
//! as the completion marker and an interrupted backup is refused without a
//! separate sentinel. Writers must preserve that order; readers may rely on
//! it.
//!
//! **The brand lives in values, never in keys.** `product` carries
//! `"enoiko"`; there is deliberately no `enoiko_version` field, because a
//! renamed KEY reads as absent and absent is indistinguishable from a corrupt
//! manifest, while a renamed value reads back plainly and needs no format
//! bump. The fork from OxiCloud is why this is a rule and not a preference.

use serde::{Deserialize, Serialize};

/// The manifest's own version. Bumped only when a reader cannot make sense of
/// an older document; additive fields do not need it, since readers ignore
/// what they do not know.
pub const BUNDLE_FORMAT: u32 = 1;

/// Which product wrote a bundle. A value, not part of any key — see the module
/// docs.
pub const PRODUCT: &str = "enoiko";

/// The product this binary is, as the build stamped it.
pub const PRODUCT_VERSION: &str = env!("OXICLOUD_VERSION");

/// Highest OXCPT body format this binary can read. `1` today; `3` once
/// `docs/plan/chunk-compression.md` ships.
pub const BLOB_FORMAT_MAX: u16 = 1;

/// How a profile's dump is written, and therefore how it must be read back.
///
/// Declared ONCE because the two sides used to decide separately, and a plain
/// dump handed to `pg_restore` fails with "input file appears to be a text
/// format dump" — which is how a `CiFixture` bundle turned out to be
/// unrestorable the first time one was recorded. The backup picks the
/// `pg_dump` flag from this; the restore picks the TOOL from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DumpFormat {
    /// `pg_dump -F p`, replayed with `psql`. Reviewable in a diff, which is
    /// what a committed fixture wants — and greppable, which is how the
    /// recorder proves no credential table carries data.
    PlainSql,
    /// `pg_dump -F c`, replayed with `pg_restore`. Compact, and the only
    /// format that supports selective restore.
    Custom,
}

impl DumpFormat {
    /// The `-F` value `pg_dump` wants.
    pub fn pg_dump_flag(self) -> &'static str {
        match self {
            DumpFormat::PlainSql => "p",
            DumpFormat::Custom => "c",
        }
    }
}

/// Which of the two profiles a bundle was taken under. They share one format;
/// what differs is size, lifetime, dump encoding and whether `expected.json`
/// is present.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleProfile {
    /// Whole instance, incremental, retained for a window.
    Dr,
    /// A few KB, committed, kept forever, restored by every later version.
    CiFixture,
}

impl BundleProfile {
    /// Which dump format this profile produces.
    pub fn dump_format(self) -> DumpFormat {
        match self {
            BundleProfile::Dr => DumpFormat::Custom,
            BundleProfile::CiFixture => DumpFormat::PlainSql,
        }
    }
}

/// How the bundle was captured. Recorded now although only `Live` is
/// produced, because § Future's volume-snapshot path would otherwise need a
/// format bump to describe itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleSource {
    /// Dump and blob copy taken from a running instance, inside the §2
    /// consistency window.
    Live,
    /// Taken from an atomic volume snapshot, so the window is a point.
    Snapshot,
}

/// Whether the copied blob bytes are ciphertext, and under which key.
///
/// A named state rather than `Option<String>`: "no encryption" and "encrypted,
/// key unrecorded" are different facts, and only one of them is restorable.
/// The key itself is NEVER in the bundle — see § Not in the bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BundleEncryption {
    /// Blobs are stored plaintext; any binary can read them.
    None,
    /// Blobs are ciphertext under the KEK with this fingerprint. Restoring
    /// needs that key from configuration, which the bundle does not carry.
    Kek { key_fp: String },
}

/// Self-description of a bundle. Field order mirrors
/// `docs/plan/backup-and-restore.md` § The manifest is what makes it a bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleManifest {
    /// [`BUNDLE_FORMAT`] at write time.
    pub format: u32,
    /// [`PRODUCT`] at write time. Gates foreign bundles: `migration_head`
    /// assumes one migration history, and sibling forks diverge after their
    /// split, so a head alone cannot tell a foreign bundle from a newer one.
    pub product: String,
    /// The writing binary's version, for operator reporting. Never compared.
    pub product_version: String,
    /// `_sqlx_migrations` head at dump time. Drives the asymmetric version
    /// rule: refuse newer, accept older, because accepting older is the whole
    /// point of §4.
    pub migration_head: String,
    pub profile: BundleProfile,
    /// `local` / `s3` / `azure`, and where the blobs came from.
    pub backend_kind: String,
    pub backend_locator: String,
    /// Blob objects copied into `blobs/`.
    pub blob_count: u64,
    /// **Stored** total — header + nonce + tag + body. What the copy actually
    /// transferred, and therefore what a partial bundle is short of.
    ///
    /// A LOWER BOUND whenever `blob_bytes_measured < blob_count`:
    /// `storage.blobs.stored_bytes` is NULL for rows written before §0b, and
    /// a bundle reports the sum it has rather than a confident wrong total.
    pub blob_bytes: u64,
    /// How many of `blob_count` contributed a measured `stored_bytes`.
    pub blob_bytes_measured: u64,
    /// Plaintext total, so a restore can say "3.1 GB logical, 900 MB on disk"
    /// instead of one ambiguous number.
    pub blob_logical_bytes: u64,
    /// Blobs the dump REFERENCES, which is not the same as the number copied:
    /// the gap is how a short copy is detected before a restore rather than at
    /// first read.
    pub blob_referenced_count: u64,
    /// Additive checksum over the hashes of the blobs the dump references:
    /// their 256-bit sum, modulo 2^256, hex-encoded.
    ///
    /// `blob_referenced_count` proves the SIZE of that set; this proves the
    /// set itself, for the same 32 bytes whatever the corpus. A bundle where
    /// one chunk is referenced twice while another is absent has a matching
    /// count and a broken reference graph, and nothing at rest noticed before
    /// this field.
    ///
    /// Addition and not XOR deliberately — XOR cancels duplicates, which is
    /// exactly the case above. See `infrastructure::services::hash_sum`.
    ///
    /// A CHECKSUM, not a commitment: it is not collision-resistant against
    /// someone who wants a collision, and anyone able to rewrite a bundle's
    /// objects can rewrite this beside them. Tamper-evidence is the operator
    /// signing the archive, which is theirs to do and deliberately not ours.
    ///
    /// `None` on bundles written before this landed. Absent means "the set is
    /// not verifiable", never "the set is broken" — older bundles must stay
    /// restorable, which is the property `playbook1` exists to test.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_hash_sum: Option<String>,
    /// Highest OXCPT body format present. An independent gate from
    /// `migration_head`, because blob readability is not a schema question —
    /// a format change with no migration would otherwise slip through and
    /// fail at first read instead of at the gate.
    pub blob_format_max: u16,
    /// The dump is not content-addressed, so it carries its own checksum.
    pub dump_sha256: String,
    /// §2's consistency window. `window_start` is before the dump, `window_end`
    /// after the blob copy; anything written inside it may or may not be in the
    /// bundle, and that is stated rather than hidden.
    pub window_start: chrono::DateTime<chrono::Utc>,
    pub window_end: chrono::DateTime<chrono::Utc>,
    pub source: BundleSource,
    pub encryption: BundleEncryption,
}

/// What this binary can restore. Separate from the manifest so the gate is a
/// pure comparison that tests can drive without a database or a build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreCapabilities {
    pub product: String,
    pub manifest_format: u32,
    /// Highest migration version this binary embeds.
    pub migration_head: i64,
    pub blob_format_max: u16,
}

/// Why a bundle cannot be restored by this binary.
///
/// An enum rather than a string so the audit line and the operator message
/// come from one place and neither can drift: [`Self::reason`] is the stable
/// machine key, `Display` is the human half.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreRefusal {
    /// Another product — or another fork — wrote this bundle.
    ForeignProduct { found: String, expected: String },
    /// The manifest itself is from a future format.
    ManifestFormatTooNew { found: u32, supported: u32 },
    /// The dump contains schema this code does not know.
    MigrationHeadTooNew { found: i64, binary: i64 },
    /// `migration_head` is not a migration version.
    MigrationHeadUnreadable { found: String },
    /// The blobs are framed in a way this binary cannot decode.
    BlobFormatTooNew { found: u16, supported: u16 },
    /// Fewer blobs were copied than the dump references: a short bundle,
    /// caught before anything is restored rather than at first read.
    ShortBundle { referenced: u64, copied: u64 },
}

impl RestoreRefusal {
    /// Stable machine-readable key for `target: "audit"` lines and log
    /// filters. Never reworded: a new cause gets a new key.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::ForeignProduct { .. } => "foreign_product",
            Self::ManifestFormatTooNew { .. } => "manifest_format_too_new",
            Self::MigrationHeadTooNew { .. } => "migration_head_too_new",
            Self::MigrationHeadUnreadable { .. } => "migration_head_unreadable",
            Self::BlobFormatTooNew { .. } => "blob_format_too_new",
            Self::ShortBundle { .. } => "short_bundle",
        }
    }
}

impl std::fmt::Display for RestoreRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ForeignProduct { found, expected } => write!(
                f,
                "bundle was written by {found}, and this is {expected}; \
                 migration histories diverge after a fork, so its head cannot \
                 be compared with ours"
            ),
            Self::ManifestFormatTooNew { found, supported } => write!(
                f,
                "manifest format {found} is newer than the {supported} this \
                 binary reads — upgrade before restoring"
            ),
            Self::MigrationHeadTooNew { found, binary } => write!(
                f,
                "bundle's schema head {found} is newer than this binary's \
                 {binary}; the dump contains schema this code does not know"
            ),
            Self::MigrationHeadUnreadable { found } => write!(
                f,
                "migration head {found:?} is not a migration version — the \
                 manifest is damaged or hand-edited"
            ),
            Self::BlobFormatTooNew { found, supported } => write!(
                f,
                "bundle contains OXCPT format {found} blobs and this binary \
                 reads up to {supported} — upgrade before restoring"
            ),
            Self::ShortBundle { referenced, copied } => write!(
                f,
                "bundle copied {copied} blobs but its dump references \
                 {referenced}; the copy did not finish"
            ),
        }
    }
}

impl std::error::Error for RestoreRefusal {}

impl BundleManifest {
    /// The asymmetric version rule, plus the gates that sit either side of it.
    ///
    /// Order matters. `product` is checked FIRST because a head comparison
    /// across forks is a category error with a confident-looking answer: two
    /// bundles can carry a timestamp present in one lineage and absent from
    /// the other, or the same timestamp naming different migrations. Only once
    /// the lineage is known to be ours does comparing heads mean anything.
    ///
    /// Then: refuse a newer manifest format, refuse a newer schema head,
    /// refuse a newer blob format, refuse a short copy. **Accept older** — an
    /// older bundle is not a degraded case, it *is* §4's regression test.
    pub fn check_restorable(&self, caps: &RestoreCapabilities) -> Result<(), RestoreRefusal> {
        if self.product != caps.product {
            return Err(RestoreRefusal::ForeignProduct {
                found: self.product.clone(),
                expected: caps.product.clone(),
            });
        }
        if self.format > caps.manifest_format {
            return Err(RestoreRefusal::ManifestFormatTooNew {
                found: self.format,
                supported: caps.manifest_format,
            });
        }
        let head: i64 =
            self.migration_head
                .parse()
                .map_err(|_| RestoreRefusal::MigrationHeadUnreadable {
                    found: self.migration_head.clone(),
                })?;
        if head > caps.migration_head {
            return Err(RestoreRefusal::MigrationHeadTooNew {
                found: head,
                binary: caps.migration_head,
            });
        }
        if self.blob_format_max > caps.blob_format_max {
            return Err(RestoreRefusal::BlobFormatTooNew {
                found: self.blob_format_max,
                supported: caps.blob_format_max,
            });
        }
        if self.blob_count < self.blob_referenced_count {
            return Err(RestoreRefusal::ShortBundle {
                referenced: self.blob_referenced_count,
                copied: self.blob_count,
            });
        }
        Ok(())
    }

    /// Whether `blob_bytes` is the whole stored total or a floor.
    ///
    /// Callers must say which when they report it: §0b leaves
    /// `storage.blobs.stored_bytes` NULL on rows written before it, and a
    /// bundle states a lower bound rather than a confident wrong number.
    pub fn blob_bytes_is_exact(&self) -> bool {
        self.blob_bytes_measured == self.blob_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window_at(offset_secs: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(1_765_000_000 + offset_secs, 0).expect("valid timestamp")
    }

    fn caps() -> RestoreCapabilities {
        RestoreCapabilities {
            product: PRODUCT.to_string(),
            manifest_format: BUNDLE_FORMAT,
            migration_head: 20_261_215_120_000,
            blob_format_max: BLOB_FORMAT_MAX,
        }
    }

    fn manifest() -> BundleManifest {
        BundleManifest {
            format: BUNDLE_FORMAT,
            product: PRODUCT.to_string(),
            product_version: "0.10.2".to_string(),
            migration_head: "20261215120000".to_string(),
            profile: BundleProfile::Dr,
            backend_kind: "local".to_string(),
            backend_locator: "/srv/enoiko/.blobs".to_string(),
            blob_count: 10,
            blob_bytes: 4096,
            blob_bytes_measured: 10,
            blob_logical_bytes: 3600,
            blob_referenced_count: 10,
            blob_hash_sum: None,
            blob_format_max: 1,
            dump_sha256: "0".repeat(64),
            // Fixed, not `Utc::now()`: two calls to this helper must produce
            // equal manifests, or any test comparing one against a round-trip
            // fails on the microseconds between them.
            window_start: window_at(0),
            window_end: window_at(42),
            source: BundleSource::Live,
            encryption: BundleEncryption::None,
        }
    }

    #[test]
    fn same_head_restores() {
        assert_eq!(manifest().check_restorable(&caps()), Ok(()));
    }

    /// The rule that makes §4 possible at all, and the one whose inversion
    /// would silently block the entire upgrade-compatibility suite: an older
    /// bundle is not degraded, it is the regression test.
    #[test]
    fn older_head_restores() {
        let mut m = manifest();
        m.migration_head = "20260307000000".to_string();
        m.product_version = "0.9.2".to_string();
        assert_eq!(m.check_restorable(&caps()), Ok(()));
    }

    #[test]
    fn newer_head_is_refused() {
        let mut m = manifest();
        m.migration_head = "20271231000000".to_string();
        assert_eq!(
            m.check_restorable(&caps()),
            Err(RestoreRefusal::MigrationHeadTooNew {
                found: 20_271_231_000_000,
                binary: 20_261_215_120_000,
            })
        );
    }

    /// Checked BEFORE the head, because comparing heads across lineages is a
    /// category error that returns a confident answer.
    ///
    /// The fixture is a foreign bundle whose head is also NEWER, which is the
    /// only shape that discriminates: with the product check ordered later,
    /// the head gate fires first and reports `migration_head_too_new` — and
    /// that is actively wrong advice, because no upgrade will ever make
    /// another fork's bundle restorable. An earlier version of this test used
    /// an OLD head, which falls through every gate and reports
    /// `foreign_product` wherever the check sits; it passed with the check
    /// moved last and therefore tested nothing.
    #[test]
    fn foreign_product_is_refused_before_the_head_is_consulted() {
        let mut m = manifest();
        m.product = "oxicloud".to_string();
        m.migration_head = "20271231000000".to_string();
        let refusal = m.check_restorable(&caps()).expect_err("must refuse");
        assert_eq!(
            refusal.reason(),
            "foreign_product",
            "a foreign bundle with a newer head must be refused as foreign, \
             not as out-of-date: {refusal}"
        );
    }

    #[test]
    fn newer_blob_format_is_refused_independently_of_the_head() {
        let mut m = manifest();
        // Same schema head as this binary: a compression-era bundle whose
        // format change carried no migration would otherwise pass the schema
        // gate and fail at the first blob read.
        m.blob_format_max = 3;
        assert_eq!(
            m.check_restorable(&caps()),
            Err(RestoreRefusal::BlobFormatTooNew {
                found: 3,
                supported: 1,
            })
        );
    }

    #[test]
    fn newer_manifest_format_is_refused() {
        let mut m = manifest();
        m.format = BUNDLE_FORMAT + 1;
        assert_eq!(refusal_reason(&m), "manifest_format_too_new");
    }

    #[test]
    fn unparseable_head_is_refused_rather_than_assumed_old() {
        let mut m = manifest();
        m.migration_head = "head".to_string();
        assert_eq!(refusal_reason(&m), "migration_head_unreadable");
    }

    /// A copy that stopped early leaves a bundle whose dump references blobs
    /// that are not in `blobs/`. Caught here, before anything is restored,
    /// rather than as a `blob_missing_from_backend` finding afterwards.
    #[test]
    fn short_copy_is_refused() {
        let mut m = manifest();
        m.blob_count = 9;
        assert_eq!(
            m.check_restorable(&caps()),
            Err(RestoreRefusal::ShortBundle {
                referenced: 10,
                copied: 9,
            })
        );
    }

    /// More blobs than the dump references is NOT a refusal — an extra
    /// unreferenced object is an orphan, reported and reclaimable. Refusing it
    /// would make every bundle taken while a delete was in flight
    /// unrestorable.
    #[test]
    fn extra_blobs_do_not_refuse() {
        let mut m = manifest();
        m.blob_count = 11;
        assert_eq!(m.check_restorable(&caps()), Ok(()));
    }

    #[test]
    fn blob_bytes_is_a_lower_bound_until_every_row_is_measured() {
        let mut m = manifest();
        assert!(m.blob_bytes_is_exact());
        m.blob_bytes_measured = 9;
        assert!(
            !m.blob_bytes_is_exact(),
            "one unmeasured row makes the total a floor; reporting it as exact \
             is how a short copy goes undetected"
        );
    }

    /// Round-trips through JSON with the field names the format publishes.
    /// `product` is a VALUE — the assertion is spelled out because a reader
    /// looking for a renamed KEY finds nothing, and absent is
    /// indistinguishable from a corrupt manifest.
    #[test]
    fn serializes_with_brand_free_keys() {
        let json = serde_json::to_string(&manifest()).expect("serialize");
        assert!(json.contains(r#""product":"enoiko""#), "{json}");
        assert!(json.contains(r#""product_version":"#), "{json}");
        assert!(
            !json.contains("enoiko_version") && !json.contains("oxicloud_version"),
            "the brand must not appear in a KEY: {json}"
        );
        let back: BundleManifest = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, manifest());
    }

    /// `None` and "encrypted, key unrecorded" are different facts and only one
    /// is restorable, so the state is named rather than inferred from an
    /// absent string.
    #[test]
    fn encryption_states_are_distinguishable_on_the_wire() {
        let plain = serde_json::to_string(&BundleEncryption::None).expect("serialize");
        let kek = serde_json::to_string(&BundleEncryption::Kek {
            key_fp: "ab12".to_string(),
        })
        .expect("serialize");
        assert_eq!(plain, r#"{"kind":"none"}"#);
        assert_eq!(kek, r#"{"kind":"kek","key_fp":"ab12"}"#);
    }

    fn refusal_reason(m: &BundleManifest) -> &'static str {
        m.check_restorable(&caps())
            .expect_err("must refuse")
            .reason()
    }
}
