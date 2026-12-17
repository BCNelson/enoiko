//! Reading and writing a backup bundle on disk — §1 of
//! `docs/plan/backup-and-restore.md`.
//!
//! The manifest type and the restore gates live in
//! [`crate::application::dtos::backup_dto`]; this is the filesystem half: the
//! layout, the write order that makes an interrupted backup detectable, and
//! the pre-flight checks a restore runs before touching anything.
//!
//! **Write order is a correctness property, not a convention.**
//! [`BundleWriter::finish`] refuses to write the manifest until the dump is
//! present, so a bundle carrying a manifest is one whose dump and blob copy
//! completed. That makes the manifest its own completion marker: no sentinel
//! file, and a backup killed mid-copy is refused by
//! [`BundleReader::open`] rather than restored as if it were whole.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::application::dtos::backup_dto::{
    BLOB_FORMAT_MAX, BUNDLE_FORMAT, BundleManifest, PRODUCT, RestoreCapabilities, RestoreRefusal,
};

/// File and directory names inside a bundle. Constants rather than literals at
/// call sites: a reader and a writer disagreeing about a name produces a
/// bundle that looks interrupted.
pub const MANIFEST_FILE: &str = "manifest.json";
pub const DUMP_FILE: &str = "dump.sql";
pub const BLOBS_DIR: &str = "blobs";
pub const EXPECTED_FILE: &str = "expected.json";

/// Why a bundle could not be read, verified or written.
///
/// Distinct from [`RestoreRefusal`], which answers "this binary cannot restore
/// that bundle". These answer "that is not a whole bundle" — and the two reach
/// an operator through different sections of the runbook, so they stay
/// separate types.
#[derive(Debug)]
pub enum BundleError {
    /// No manifest. Since the manifest is written last, this is an
    /// interrupted backup — not a corrupt one.
    Incomplete { dir: PathBuf },
    /// The manifest is present but not parseable: damaged or hand-edited.
    ManifestUnreadable { dir: PathBuf, detail: String },
    /// The dump's bytes no longer match `dump_sha256`.
    DumpChecksumMismatch { expected: String, found: String },
    /// `blobs/` holds a different number of objects than the manifest claims.
    BlobCountMismatch { manifest: u64, found: u64 },
    /// The objects present are not the SET the dump references: the manifest's
    /// `blob_hash_sum` and the sum of the names on disk disagree.
    ///
    /// Distinct from `BlobCountMismatch` because the count can agree while
    /// this does not — one object substituted, or one referenced twice while
    /// another is absent. Both sums travel with the error so an operator can
    /// compare against a sibling generation and tell which bundle is the odd
    /// one out.
    BlobSetMismatch {
        manifest: String,
        found: String,
        counted: u64,
    },
    /// A required member of the bundle is missing.
    MemberMissing { path: PathBuf },
    /// This binary cannot restore this bundle — the gates in
    /// [`BundleManifest::check_restorable`].
    Refused(RestoreRefusal),
    /// Filesystem trouble, kept verbatim so an operator sees the real cause.
    Io { path: PathBuf, detail: String },
}

impl BundleError {
    /// Stable machine-readable key, same convention as
    /// [`RestoreRefusal::reason`] — audit lines filter on these.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Incomplete { .. } => "bundle_incomplete",
            Self::ManifestUnreadable { .. } => "manifest_unreadable",
            Self::DumpChecksumMismatch { .. } => "dump_checksum_mismatch",
            Self::BlobCountMismatch { .. } => "blob_count_mismatch",
            Self::BlobSetMismatch { .. } => "blob_set_mismatch",
            Self::MemberMissing { .. } => "bundle_member_missing",
            Self::Refused(r) => r.reason(),
            Self::Io { .. } => "bundle_io_error",
        }
    }
}

impl std::fmt::Display for BundleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Incomplete { dir } => write!(
                f,
                "{} has no {MANIFEST_FILE}: the manifest is written last, so \
                 this backup was interrupted before it finished — take a new \
                 one rather than restoring this",
                dir.display()
            ),
            Self::ManifestUnreadable { dir, detail } => write!(
                f,
                "{}/{MANIFEST_FILE} is not a readable manifest ({detail})",
                dir.display()
            ),
            Self::DumpChecksumMismatch { expected, found } => write!(
                f,
                "dump checksum mismatch: manifest says {expected}, the file \
                 hashes to {found} — the dump is truncated or altered"
            ),
            Self::BlobCountMismatch { manifest, found } => write!(
                f,
                "manifest claims {manifest} blobs, {BLOBS_DIR}/ holds {found} \
                 — the copy did not finish"
            ),
            Self::BlobSetMismatch {
                manifest,
                found,
                counted,
            } => write!(
                f,
                "the {counted} object(s) in {BLOBS_DIR}/ are not the set the dump \
                 references — manifest sum {manifest}, found {found}. The COUNT \
                 agrees, so this is a substitution or a double reference, not a \
                 short copy"
            ),
            Self::MemberMissing { path } => {
                write!(f, "bundle member missing: {}", path.display())
            }
            Self::Refused(r) => write!(f, "{r}"),
            Self::Io { path, detail } => write!(f, "{}: {detail}", path.display()),
        }
    }
}

impl std::error::Error for BundleError {}

impl From<RestoreRefusal> for BundleError {
    fn from(r: RestoreRefusal) -> Self {
        Self::Refused(r)
    }
}

type Result<T> = std::result::Result<T, BundleError>;

/// The hash an object file is filed under: its stem, with the `.blob` suffix
/// the backend uses stripped. A name that is not a plausible hash still comes
/// back as-is, so the audit reports it rather than skipping it — an unexpected
/// file in `blobs/` is something an operator should hear about.
fn object_hash(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    Some(name.strip_suffix(".blob").unwrap_or(name).to_string())
}

fn io_err(path: &Path, e: &std::io::Error) -> BundleError {
    BundleError::Io {
        path: path.to_path_buf(),
        detail: e.to_string(),
    }
}

/// SHA-256 of a file, hex-encoded, read in chunks so a multi-gigabyte dump
/// never lands in memory.
pub fn sha256_file(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut file = fs::File::open(path).map_err(|e| io_err(path, &e))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf).map_err(|e| io_err(path, &e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Paths of a bundle's members. Pure path arithmetic — nothing here touches
/// the filesystem.
#[derive(Debug, Clone)]
pub struct BundleLayout {
    pub dir: PathBuf,
}

impl BundleLayout {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn manifest(&self) -> PathBuf {
        self.dir.join(MANIFEST_FILE)
    }
    pub fn dump(&self) -> PathBuf {
        self.dir.join(DUMP_FILE)
    }
    pub fn blobs(&self) -> PathBuf {
        self.dir.join(BLOBS_DIR)
    }
    /// Where one object lives inside the bundle: `blobs/<aa>/<hash>.blob`,
    /// byte for byte the layout `LocalBlobBackend::blob_path` uses.
    ///
    /// Mirrored rather than flattened for two reasons:
    ///
    ///   * **Directory size.** At the 10k-user target a flat `blobs/` holds
    ///     every object an instance has, and a directory with millions of
    ///     entries is slow to walk on every filesystem and pathological on
    ///     some. 256 buckets is what the backend already decided.
    ///   * **One layout for blob storage, not two.** A reader of either side
    ///     recognises the other, and nothing has to explain which shape it is
    ///     looking at.
    ///
    /// It also means an operator *could* `cp -r` a bundle's objects into a
    /// local backend. That is NOT recommended and is not why this exists: it
    /// bypasses the hash check that keeps a corrupt object out of a
    /// content-addressed name, and it is wrong outright on an encrypted-at-
    /// rest backend, where the bundle's plaintext objects (`copy_one` reads
    /// through `get_blob_stream`, which decrypts) would land where framed ones
    /// are expected.
    ///
    /// The `.blob` suffix is part of the parity. Without it the bundle would
    /// be a THIRD layout — sharded like the backend but named unlike it.
    pub fn object_path(&self, hash: &str) -> PathBuf {
        // A BLAKE3 hex hash is 64 chars; anything shorter is a caller bug and
        // slicing would panic. Bucket such a name under `__` instead: the
        // audit then reports it as not matching its name, which is both true
        // and the right place to notice it.
        let prefix = if hash.len() >= 2 { &hash[0..2] } else { "__" };
        self.blobs().join(prefix).join(format!("{hash}.blob"))
    }

    pub fn expected(&self) -> PathBuf {
        self.dir.join(EXPECTED_FILE)
    }

    /// `backup-<product_version>-<timestamp>`, the directory name a backup run
    /// creates under its destination. `-` separated and colon-free so it is a
    /// legal name on every filesystem and a legal key prefix on object stores.
    pub fn bundle_dir_name(product_version: &str, at: chrono::DateTime<chrono::Utc>) -> String {
        format!("backup-{product_version}-{}", at.format("%Y%m%dT%H%M%SZ"))
    }
}

/// How a finished bundle is packaged to leave the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    /// A single `.zip`, zip64, blobs STORED and the dump deflated only when it
    /// is not already compressed. Decided 2026-12-17 over tar.gz — see the
    /// plan's § Packaging. In short: a zip's central directory lets ONE object
    /// be read without touching the rest, which is what `check --deep`,
    /// idempotent import and a future ranged read from S3 all need, and a
    /// single gzip stream forbids all three.
    Zip,
}

impl ArchiveFormat {
    pub fn extension(self) -> &'static str {
        match self {
            ArchiveFormat::Zip => "zip",
        }
    }

    /// Infer from a destination's suffix, for the convenience spelling
    /// `--destination …/my-backup.zip`. The caller SAYS what it inferred:
    /// packaging chosen silently is packaging nobody can audit later.
    pub fn from_extension(path: &Path) -> Option<Self> {
        match path.extension().and_then(|e| e.to_str()) {
            Some("zip") => Some(ArchiveFormat::Zip),
            _ => None,
        }
    }
}

/// Pack a finished bundle directory into a single archive beside it.
///
/// A packaging step AFTER a whole bundle, never a second write path: `check`,
/// `import_blobs` and §5's retention keep working on the directory, and the
/// manifest-written-last signal that distinguishes an interrupted backup from
/// a corrupt one stays where it is.
///
/// Returns the archive's path and its size.
pub fn pack(layout: &BundleLayout, format: ArchiveFormat) -> Result<(PathBuf, u64)> {
    use zip::write::SimpleFileOptions;

    let ArchiveFormat::Zip = format;
    // APPEND the extension; never `with_extension`, which replaces everything
    // after the first dot. A bundle directory is
    // `backup-0.10.2-test1-85-g0e8be61b4-20261217T000337Z`, so
    // `with_extension("zip")` produced `backup-0.10.zip` — the version turned
    // into a file extension and the name stopped identifying anything. Caught
    // the first time the zip chain ran.
    let target = PathBuf::from(format!("{}.{}", layout.dir.display(), format.extension()));
    let file = fs::File::create(&target).map_err(|e| io_err(&target, &e))?;
    let mut zip = zip::ZipWriter::new(file);

    // `large_file(true)` is zip64: a real instance's bundle passes 4 GB and
    // the 32-bit header limit is silent until it is not.
    let stored = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .large_file(true);
    let deflated = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .large_file(true);

    // The manifest first so a reader can find out what this is cheaply — and
    // because it is what a truncated archive is missing when it is missing
    // anything.
    let manifest = layout.manifest();
    add_file(&mut zip, &manifest, MANIFEST_FILE, deflated)?;

    // The dump: deflate only when it is not already compressed. `-F c` output
    // re-deflates to nothing for real CPU, and plain SQL compresses hard.
    let dump = layout.dump();
    let dump_opts = if is_already_compressed(&dump)? {
        stored
    } else {
        deflated
    };
    add_file(&mut zip, &dump, DUMP_FILE, dump_opts)?;

    // Blobs STORED, always: content-addressed chunks are frequently already
    // compressed or encrypted, and STORED keeps every one byte-addressable —
    // which is the whole reason this is a zip.
    let blobs = layout.blobs();
    for shard in fs::read_dir(&blobs).map_err(|e| io_err(&blobs, &e))? {
        let shard = shard.map_err(|e| io_err(&blobs, &e))?.path();
        if !shard.is_dir() {
            continue;
        }
        let shard_name = shard
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        for object in fs::read_dir(&shard).map_err(|e| io_err(&shard, &e))? {
            let object = object.map_err(|e| io_err(&shard, &e))?.path();
            if !object.is_file() {
                continue;
            }
            let name = object
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let entry = format!("{BLOBS_DIR}/{shard_name}/{name}");
            add_file(&mut zip, &object, &entry, stored)?;
        }
    }

    let finished = zip.finish().map_err(|e| BundleError::Io {
        path: target.clone(),
        detail: format!("finishing the archive: {e}"),
    })?;
    let size = finished.metadata().map(|m| m.len()).unwrap_or(0);
    Ok((target, size))
}

fn add_file<W: std::io::Write + std::io::Seek>(
    zip: &mut zip::ZipWriter<W>,
    source: &Path,
    entry: &str,
    options: zip::write::SimpleFileOptions,
) -> Result<()> {
    use std::io::Write as _;
    zip.start_file(entry, options)
        .map_err(|e| BundleError::Io {
            path: source.to_path_buf(),
            detail: format!("starting zip entry {entry}: {e}"),
        })?;
    let bytes = fs::read(source).map_err(|e| io_err(source, &e))?;
    zip.write_all(&bytes).map_err(|e| io_err(source, &e))?;
    Ok(())
}

/// Is this dump already a compressed container? `pg_dump -F c` writes a
/// `PGDMP` header and compresses internally; plain SQL does not.
fn is_already_compressed(dump: &Path) -> Result<bool> {
    use std::io::Read as _;
    let mut head = [0u8; 5];
    let mut f = fs::File::open(dump).map_err(|e| io_err(dump, &e))?;
    match f.read_exact(&mut head) {
        Ok(()) => Ok(&head == b"PGDMP"),
        // Shorter than five bytes cannot be a custom dump.
        Err(_) => Ok(false),
    }
}

/// What `verify_hash_sum` concluded.
///
/// Carries both sums rather than a bool, for the same reason `audit_objects`
/// reports what an object hashes to: "the set differs" sends an operator
/// nowhere, while two values they can compare against a sibling generation
/// tells them whether this bundle or the other one is the odd on out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashSumVerdict {
    pub matches: bool,
    pub expected: String,
    pub actual: String,
    /// Objects that contributed to the sum.
    pub counted: u64,
    /// Files in `blobs/` whose names are not hashes, so they could not.
    pub unnamed: u64,
}

/// What `audit_objects` found.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ObjectAudit {
    /// Objects read and hashed.
    pub checked: u64,
    /// Their total size on disk.
    pub bytes: u64,
    /// `(name it is filed under, what its bytes actually hash to)` — every
    /// one, not just the first.
    pub corrupt: Vec<(String, String)>,
}

impl ObjectAudit {
    pub fn is_sound(&self) -> bool {
        self.corrupt.is_empty()
    }
}

/// Creates a bundle, manifest last.
///
/// The writer owns the ordering guarantee: the dump and the blobs go in first
/// through [`Self::layout`], and [`Self::finish`] refuses unless the dump is
/// actually there. A caller cannot produce a manifest-bearing bundle that is
/// missing its payload without going around this type.
#[derive(Debug)]
pub struct BundleWriter {
    layout: BundleLayout,
}

impl BundleWriter {
    /// Create the bundle directory and its `blobs/` subdirectory.
    pub fn create(dir: impl Into<PathBuf>) -> Result<Self> {
        let layout = BundleLayout::new(dir);
        fs::create_dir_all(layout.blobs()).map_err(|e| io_err(&layout.blobs(), &e))?;
        Ok(Self { layout })
    }

    pub fn layout(&self) -> &BundleLayout {
        &self.layout
    }

    /// Write `manifest.json`, completing the bundle.
    ///
    /// Refuses when the dump is absent: a manifest beside no dump would make
    /// an interrupted backup indistinguishable from a whole one, which is the
    /// one thing the write order exists to prevent.
    pub fn finish(self, manifest: &BundleManifest) -> Result<BundleLayout> {
        let dump = self.layout.dump();
        if !dump.is_file() {
            return Err(BundleError::MemberMissing { path: dump });
        }
        let json = serde_json::to_vec_pretty(manifest).map_err(|e| BundleError::Io {
            path: self.layout.manifest(),
            detail: e.to_string(),
        })?;
        let path = self.layout.manifest();
        fs::write(&path, &json).map_err(|e| io_err(&path, &e))?;
        Ok(self.layout)
    }
}

/// Opens an existing bundle and answers the pre-flight questions.
#[derive(Debug)]
pub struct BundleReader {
    layout: BundleLayout,
    manifest: BundleManifest,
}

impl BundleReader {
    /// Read and parse the manifest.
    ///
    /// A missing manifest is [`BundleError::Incomplete`], not "not found": the
    /// write order makes its absence mean the backup was interrupted, and
    /// saying so is the difference between an operator taking a fresh backup
    /// and hunting a phantom corruption.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self> {
        let layout = BundleLayout::new(dir);
        let path = layout.manifest();
        if !path.is_file() {
            return Err(BundleError::Incomplete { dir: layout.dir });
        }
        let bytes = fs::read(&path).map_err(|e| io_err(&path, &e))?;
        let manifest: BundleManifest =
            serde_json::from_slice(&bytes).map_err(|e| BundleError::ManifestUnreadable {
                dir: layout.dir.clone(),
                detail: e.to_string(),
            })?;
        Ok(Self { layout, manifest })
    }

    pub fn manifest(&self) -> &BundleManifest {
        &self.manifest
    }

    pub fn layout(&self) -> &BundleLayout {
        &self.layout
    }

    /// Everything that can be checked without a database, in the order that
    /// fails cheapest first: can this binary read it at all, is every member
    /// present, does the blob count agree, does the dump still hash to what
    /// the manifest recorded.
    ///
    /// The dump hash is last because it is the only step that reads the whole
    /// file. Refusing a foreign bundle costs a string compare; proving a
    /// 40 GB dump intact does not.
    pub fn preflight(&self, caps: &RestoreCapabilities) -> Result<()> {
        self.manifest.check_restorable(caps)?;

        let dump = self.layout.dump();
        if !dump.is_file() {
            return Err(BundleError::MemberMissing { path: dump });
        }
        let blobs = self.layout.blobs();
        if !blobs.is_dir() {
            return Err(BundleError::MemberMissing { path: blobs });
        }

        // The SET, before the count — a mismatch here is the more specific
        // answer, and reporting "wrong number of blobs" when the number is
        // right would send an operator looking for a short copy that did not
        // happen.
        //
        // Cheap enough to belong in the structural pass: it reads FILENAMES,
        // each of which is already the object's hash. No bytes are opened,
        // which is what separates this from `--deep`.
        if let Some(verdict) = self.verify_hash_sum()?
            && !verdict.matches
        {
            return Err(BundleError::BlobSetMismatch {
                manifest: verdict.expected,
                found: verdict.actual,
                counted: verdict.counted,
            });
        }

        let found = self.count_blobs()?;
        if found != self.manifest.blob_count {
            return Err(BundleError::BlobCountMismatch {
                manifest: self.manifest.blob_count,
                found,
            });
        }

        let digest = sha256_file(&dump)?;
        if digest != self.manifest.dump_sha256 {
            return Err(BundleError::DumpChecksumMismatch {
                expected: self.manifest.dump_sha256.clone(),
                found: digest,
            });
        }
        Ok(())
    }

    /// Does the set of objects present match the set the manifest says the
    /// dump references?
    ///
    /// Cheap: it reads FILENAMES, not bytes — each name is already the
    /// object's hash — so this runs in the structural pass beside the count,
    /// not in `--deep`. Which matters, because the failure it catches is the
    /// one a count cannot see: one chunk referenced twice while another is
    /// absent leaves `blob_referenced_count` satisfied and the reference graph
    /// broken.
    ///
    /// `Ok(None)` when the manifest predates the field. Absent means "not
    /// verifiable", never "broken" — an older bundle must stay restorable.
    pub fn verify_hash_sum(&self) -> Result<Option<HashSumVerdict>> {
        let Some(expected) = self.manifest().blob_hash_sum.as_deref() else {
            return Ok(None);
        };

        let mut actual = crate::infrastructure::services::hash_sum::HashSum::new();
        let mut counted = 0u64;
        let mut unnamed = 0u64;
        for shard in self.shards()? {
            for (hash, _) in self.objects_in(&shard)? {
                if actual.add_hex(&hash) {
                    counted += 1;
                } else {
                    // A file in `blobs/` whose name is not a hash. Counted
                    // separately rather than silently skipped: it cannot
                    // contribute to the sum, and a bundle holding one is worth
                    // a word even though it is not itself corruption.
                    unnamed += 1;
                }
            }
        }

        Ok(Some(HashSumVerdict {
            matches: actual.to_hex() == expected,
            expected: expected.to_string(),
            actual: actual.to_hex(),
            counted,
            unnamed,
        }))
    }

    /// Re-hash every object against the name it is filed under.
    ///
    /// `preflight` COUNTS objects and hashes the dump; it never reads an
    /// object's bytes. That gap is why a bundle could only be proven sound by
    /// importing it, which means provisioning a database and a backend — so
    /// the question "is this six-month-old bundle still good?" had no cheap
    /// answer, and an operator found out during an incident.
    ///
    /// Each name IS a BLAKE3 content address, so the check needs nothing but
    /// the bundle: read the object, hash it, compare. Returns every mismatch
    /// rather than the first, because an operator deciding between two
    /// bundles needs to know whether one object rotted or a thousand did.
    pub async fn audit_objects(&self) -> Result<ObjectAudit> {
        let mut audit = ObjectAudit::default();
        for shard in self.shards()? {
            for (name, path) in self.objects_in(&shard)? {
                let actual =
                    crate::infrastructure::services::blob_handler::BlobHandler::hash_file(&path)
                        .await
                        .map_err(|e| io_err(&path, &e))?;
                audit.checked += 1;
                audit.bytes += std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                if actual != name {
                    audit.corrupt.push((name, actual));
                }
            }
        }
        Ok(audit)
    }

    /// The buckets to scan: `blobs/<aa>/`, plus `blobs/` itself when it holds
    /// objects directly.
    ///
    /// At most 257 entries, so this one IS safe to materialise — which is the
    /// point of returning the buckets rather than the objects. A bundle from a
    /// 10k-user instance can hold millions of objects, and a `Vec` of those
    /// would be hundreds of megabytes on a box that is also the fileserver.
    /// Callers scan one bucket at a time and keep counters, so peak memory is
    /// one 256th of the corpus listing.
    ///
    /// `blobs/` is included because bundles written before the layout matched
    /// the backend are flat, and reading one is discovery, not repair. A write
    /// always produces the sharded form.
    pub fn shards(&self) -> Result<Vec<PathBuf>> {
        let blobs = self.layout().blobs();
        let mut out = vec![blobs.clone()];
        for shard in fs::read_dir(&blobs).map_err(|e| io_err(&blobs, &e))? {
            let path = shard.map_err(|e| io_err(&blobs, &e))?.path();
            if path.is_dir() {
                out.push(path);
            }
        }
        Ok(out)
    }

    /// The objects in one bucket, as `(hash, path)`.
    pub fn objects_in(&self, shard: &Path) -> Result<Vec<(String, PathBuf)>> {
        let mut out = Vec::new();
        for object in fs::read_dir(shard).map_err(|e| io_err(shard, &e))? {
            let path = object.map_err(|e| io_err(shard, &e))?.path();
            if path.is_file()
                && let Some(hash) = object_hash(&path)
            {
                out.push((hash, path));
            }
        }
        Ok(out)
    }

    /// How many objects the bundle holds, counted the same way they are read.
    fn count_blobs(&self) -> Result<u64> {
        let mut n = 0u64;
        for shard in self.shards()? {
            n += self.objects_in(&shard)?.len() as u64;
        }
        Ok(n)
    }
}

impl RestoreCapabilities {
    /// What this build can restore.
    ///
    /// `migration_head` is the highest version among the migrations embedded
    /// by `sqlx::migrate!()` — the same set `run_migrations` applies — so the
    /// gate compares a bundle against the schema this binary can actually
    /// produce, not against whatever a database happens to be at.
    pub fn current() -> Self {
        let migration_head = sqlx::migrate!()
            .iter()
            .map(|m| m.version)
            .max()
            .unwrap_or(0);
        Self {
            product: PRODUCT.to_string(),
            manifest_format: BUNDLE_FORMAT,
            migration_head,
            blob_format_max: BLOB_FORMAT_MAX,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::dtos::backup_dto::{BundleEncryption, BundleProfile, BundleSource};
    use tempfile::TempDir;

    fn manifest_for(dir: &Path, blob_count: u64) -> BundleManifest {
        BundleManifest {
            format: BUNDLE_FORMAT,
            product: PRODUCT.to_string(),
            product_version: "0.10.2".to_string(),
            migration_head: "20260307000000".to_string(),
            profile: BundleProfile::CiFixture,
            backend_kind: "local".to_string(),
            backend_locator: dir.display().to_string(),
            blob_count,
            blob_bytes: 0,
            blob_bytes_measured: blob_count,
            blob_logical_bytes: 0,
            blob_referenced_count: blob_count,
            blob_hash_sum: None,
            blob_format_max: 1,
            dump_sha256: String::new(),
            window_start: chrono::DateTime::from_timestamp(1_765_000_000, 0).unwrap(),
            window_end: chrono::DateTime::from_timestamp(1_765_000_042, 0).unwrap(),
            source: BundleSource::Live,
            encryption: BundleEncryption::None,
        }
    }

    /// Build a whole, self-consistent bundle: `n` blob files, a dump, and a
    /// manifest whose checksum and counts match.
    fn whole_bundle(root: &Path, n: u64) -> BundleLayout {
        let writer = BundleWriter::create(root.join("bundle")).expect("create");
        fs::write(writer.layout().dump(), b"-- dump --").expect("dump");
        for i in 0..n {
            // Through `object_path`, so the fixture exercises the layout the
            // writer actually produces rather than a flat one the reader
            // merely tolerates.
            let target = writer.layout().object_path(&format!("blob{i}"));
            fs::create_dir_all(target.parent().unwrap()).expect("shard");
            fs::write(target, b"x").expect("blob");
        }
        let mut m = manifest_for(root, n);
        m.dump_sha256 = sha256_file(&writer.layout().dump()).expect("hash");
        writer.finish(&m).expect("finish")
    }

    fn caps() -> RestoreCapabilities {
        RestoreCapabilities {
            product: PRODUCT.to_string(),
            manifest_format: BUNDLE_FORMAT,
            migration_head: 20_261_215_120_000,
            blob_format_max: BLOB_FORMAT_MAX,
        }
    }

    /// The gap `--deep` exists to close, stated as a test rather than as a
    /// paragraph: a bundle with a ROTTED object passes every cheap check.
    ///
    /// `preflight` counts objects and hashes the dump, so an object whose
    /// bytes changed in place — bit-rot, a bad disk, a truncated copy — leaves
    /// the count and the dump untouched and sails through. The first half of
    /// this test asserts that it DOES pass, which is the uncomfortable half
    /// and the reason the second half has to exist.
    #[tokio::test]
    async fn a_rotted_object_passes_preflight_and_fails_the_audit() {
        let tmp = TempDir::new().unwrap();
        let content = b"the honest content".as_slice();
        let name = blake3::hash(content).to_hex().to_string();

        let writer = BundleWriter::create(tmp.path().join("bundle")).expect("create");
        fs::write(writer.layout().dump(), b"-- dump --").expect("dump");
        fs::write(writer.layout().blobs().join(&name), content).expect("object");
        let mut m = manifest_for(tmp.path(), 1);
        m.dump_sha256 = sha256_file(&writer.layout().dump()).expect("hash");
        let layout = writer.finish(&m).expect("finish");

        // Sound to begin with, by both measures.
        let reader = BundleReader::open(&layout.dir).expect("open");
        reader.preflight(&caps()).expect("a whole bundle must pass");
        assert!(
            reader.audit_objects().await.expect("audit").is_sound(),
            "and its object must hash to its name"
        );

        // Rot it: same name, same count, same dump, different bytes.
        fs::write(layout.blobs().join(&name), b"rotted in place").expect("rot");

        let reader = BundleReader::open(&layout.dir).expect("open");
        reader.preflight(&caps()).expect(
            "THE POINT: the cheap checks still pass. The count is unchanged and \
             the dump is untouched, so nothing short of reading the bytes can \
             tell. A backup verified this way and no further is a backup whose \
             soundness is discovered during an incident.",
        );

        let audit = reader.audit_objects().await.expect("audit");
        assert!(
            !audit.is_sound(),
            "the audit must catch what preflight cannot"
        );
        assert_eq!(audit.checked, 1);
        assert_eq!(audit.corrupt.len(), 1);
        assert_eq!(audit.corrupt[0].0, name, "the name it is filed under");
        assert_ne!(
            audit.corrupt[0].1, name,
            "and what it actually hashes to — reported rather than just a bool, \
             because a one-bit flip and a truncated read have different \
             signatures and send an operator to different places"
        );
    }

    #[test]
    fn round_trips_and_passes_preflight() {
        let tmp = TempDir::new().unwrap();
        let layout = whole_bundle(tmp.path(), 3);
        let reader = BundleReader::open(&layout.dir).expect("open");
        assert_eq!(reader.manifest().blob_count, 3);
        reader.preflight(&caps()).expect("whole bundle must pass");
    }

    /// The interrupted-backup case from § Negative fixtures. A bundle with a
    /// dump and blobs but no manifest is NOT a corrupt bundle — the write
    /// order makes it an unfinished one, and the two send an operator to
    /// different places.
    #[test]
    fn a_bundle_without_a_manifest_reads_as_interrupted() {
        let tmp = TempDir::new().unwrap();
        let writer = BundleWriter::create(tmp.path().join("bundle")).expect("create");
        fs::write(writer.layout().dump(), b"-- dump --").expect("dump");

        let err = BundleReader::open(tmp.path().join("bundle")).expect_err("must refuse");
        assert_eq!(err.reason(), "bundle_incomplete");
        assert!(
            err.to_string().contains("interrupted"),
            "the message has to name the cause, or an operator hunts a \
             corruption that is not there: {err}"
        );
    }

    /// The write order is enforced, not documented: a manifest cannot be
    /// written beside a missing dump, because that is precisely the artifact
    /// that would make an interrupted backup look whole.
    #[test]
    fn finish_refuses_without_a_dump() {
        let tmp = TempDir::new().unwrap();
        let writer = BundleWriter::create(tmp.path().join("bundle")).expect("create");
        let err = writer
            .finish(&manifest_for(tmp.path(), 0))
            .expect_err("must refuse");
        assert_eq!(err.reason(), "bundle_member_missing");
        assert!(
            !tmp.path().join("bundle").join(MANIFEST_FILE).exists(),
            "a refused finish must leave no manifest behind — one written \
             anyway would mark an incomplete bundle as complete"
        );
    }

    #[test]
    fn a_truncated_dump_fails_preflight() {
        let tmp = TempDir::new().unwrap();
        let layout = whole_bundle(tmp.path(), 1);
        fs::write(layout.dump(), b"-- dum").expect("truncate");

        let err = BundleReader::open(&layout.dir)
            .expect("open")
            .preflight(&caps())
            .expect_err("must refuse");
        assert_eq!(err.reason(), "dump_checksum_mismatch");
    }

    #[test]
    fn a_short_blob_copy_fails_preflight() {
        let tmp = TempDir::new().unwrap();
        let layout = whole_bundle(tmp.path(), 3);
        // Through `object_path` too — the object is at `blobs/bl/blob2.blob`
        // now, and removing a flat path that no longer exists would make this
        // test pass for the wrong reason (nothing removed, count still 3,
        // refusal never fired).
        fs::remove_file(layout.object_path("blob2")).expect("unlink");

        let err = BundleReader::open(&layout.dir)
            .expect("open")
            .preflight(&caps())
            .expect_err("must refuse");
        assert_eq!(err.reason(), "blob_count_mismatch");
    }

    #[test]
    fn a_hand_edited_manifest_reads_as_unreadable_not_missing() {
        let tmp = TempDir::new().unwrap();
        let layout = whole_bundle(tmp.path(), 1);
        fs::write(layout.manifest(), b"{ not json").expect("damage");

        let err = BundleReader::open(&layout.dir).expect_err("must refuse");
        assert_eq!(err.reason(), "manifest_unreadable");
    }

    /// Cheapest refusal first: a bundle this binary cannot restore is turned
    /// away before its dump is read. With the order reversed a foreign or
    /// too-new bundle would still cost a full hash of a multi-gigabyte file
    /// to reject.
    #[test]
    fn preflight_refuses_a_foreign_bundle_without_hashing_the_dump() {
        let tmp = TempDir::new().unwrap();
        let layout = whole_bundle(tmp.path(), 1);
        let reader = BundleReader::open(&layout.dir).expect("open");

        // Make the dump's checksum wrong TOO: if the product gate did not run
        // first, this would surface as a checksum mismatch instead.
        fs::write(layout.dump(), b"altered").expect("alter");
        let mut foreign = caps();
        foreign.product = "something-else".to_string();

        let err = reader.preflight(&foreign).expect_err("must refuse");
        assert_eq!(
            err.reason(),
            "foreign_product",
            "the gates must run before the dump is hashed: {err}"
        );
    }

    /// The embedded migration set is what the gate compares against, so an
    /// empty or stale head would silently accept bundles from the future.
    #[test]
    fn current_capabilities_report_the_embedded_migration_head() {
        let caps = RestoreCapabilities::current();
        assert_eq!(caps.product, PRODUCT);
        assert!(
            caps.migration_head >= 20_261_215_120_000,
            "head {} predates the stored_bytes migration — `sqlx::migrate!()` \
             is not seeing migrations/",
            caps.migration_head
        );
    }

    #[test]
    fn bundle_dir_name_is_filesystem_and_object_store_safe() {
        let name = BundleLayout::bundle_dir_name(
            "0.10.2",
            chrono::DateTime::from_timestamp(1_765_000_000, 0).unwrap(),
        );
        assert!(name.starts_with("backup-0.10.2-"), "{name}");
        assert!(
            !name.contains(':') && !name.contains(' '),
            "a colon is illegal on Windows and awkward in an S3 key: {name}"
        );
    }
}
