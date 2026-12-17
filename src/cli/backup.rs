//! `enoiko backup` — produce a bundle without a running server.
//!
//! §0 of `docs/plan/backup-and-restore.md`, and the replacement for
//! `scripts/backup.sh`. That script was five lines: one `pg_dump` with a
//! hard-coded `postgres:postgres@localhost` in the command, writing
//! `backup.<date>.dump` into whatever directory it was invoked from, with no
//! blobs, no manifest and no exit-code checking.
//!
//! A dump alone is not a backup of this product. File content lives in
//! content-addressed objects on a storage backend; restoring the database
//! half yields rows referencing bytes that are not there. Everything this
//! command adds over the script — the blob copy, the manifest, the
//! completion marker, the write-lock hold — exists because of that.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Subcommand;

use crate::application::dtos::backup_dto::BundleProfile;

#[derive(Subcommand)]
pub enum Action {
    /// Write a bundle (dump + blobs + manifest) to a directory.
    Create {
        /// Where the bundle directory is created. Defaults to
        /// `<storage path>/backups`.
        #[arg(long)]
        destination: Option<PathBuf>,
        /// Also pack the finished bundle into a single file beside it.
        ///
        /// `zip` is the only value, and deliberately: a `.tar.gz` has no index,
        /// so reading ONE object means decompressing the whole stream — which
        /// takes `check --deep`, idempotent import and a future ranged read
        /// from S3 off the table. See the plan's § Packaging.
        ///
        /// Inferred when the destination itself ends in `.zip`, and said out
        /// loud when it is: packaging chosen silently is packaging nobody can
        /// audit later.
        #[arg(long, value_parser = ["zip"])]
        archive: Option<String>,
        /// Produce the CI-fixture profile: plain-format dump so a
        /// regenerated fixture is reviewable in a diff. Default is the DR
        /// profile.
        #[arg(long)]
        fixture: bool,
    },
    /// Restore a bundle into a NEW database and migrate it, and import its
    /// blob objects into the backend. Stops there:
    /// promoting is a separate command, deliberately.
    Restore {
        /// The bundle directory (the one containing `manifest.json`).
        #[arg(long)]
        bundle: PathBuf,
        /// Name for the green database. Must not already exist.
        ///
        /// Spelled the same as `verify --database`, because it is the same
        /// database: the bundle names the source, so there is no direction to
        /// disambiguate.
        #[arg(long)]
        database: String,
        /// Which declared storage entry to import the blobs into.
        ///
        /// Default: the entry the RESTORED database itself names in
        /// `auth.admin_settings`, matched against what this host declares.
        /// That is right for putting an instance back as it was, and wrong for
        /// the cases an operator actually has on a bad day — restoring onto
        /// new hardware whose storage is called something else, or into a
        /// staging backend to look at the data before promoting it.
        ///
        /// Spelled like `backend_migration`'s `?storage=` parameter, which
        /// names an entry from `OXICLOUD_STORAGE_ENTRIES` the same way.
        #[arg(long)]
        storage: Option<String>,
        /// Restore the database only, leaving the backend untouched.
        ///
        /// For rehearsing the schema half, or when the objects are already
        /// in place — the import is idempotent, so skipping it is never
        /// required, only faster. The default imports them, because a
        /// database whose bytes are missing looks healthy until someone
        /// opens a file.
        #[arg(long)]
        skip_blobs: bool,
    },
    /// Examine a bundle on its own, with NO database and NO backend.
    ///
    /// The question an operator actually asks — "is this bundle still good?"
    /// — had no cheap answer before this: `preflight` runs only inside
    /// `restore`, which provisions a database, and an object's bytes were
    /// never read until `import_blobs` wrote them somewhere. So a bundle's
    /// soundness was discovered during an incident, which is the worst moment
    /// to learn it.
    Check {
        /// The bundle directory (the one containing `manifest.json`).
        #[arg(long)]
        bundle: PathBuf,
        /// Also re-hash every object against the name it is filed under.
        ///
        /// Off by default because it reads the whole corpus, which for a real
        /// instance is the expensive part — the cheap checks (compatibility,
        /// members, object count, dump checksum) catch a truncated or
        /// interrupted bundle on their own. On for anything that has sat at
        /// rest, which is where bit-rot lives.
        #[arg(long)]
        deep: bool,
    },
    /// Check a restored database against its bundle, and say whether it can
    /// be promoted.
    Verify {
        /// The bundle the database was restored from.
        #[arg(long)]
        bundle: PathBuf,
        /// The restored (green) database.
        #[arg(long)]
        database: String,
    },
}

pub async fn run(action: Action) -> u8 {
    match action {
        Action::Create {
            destination,
            archive,
            fixture,
        } => {
            run_create(
                destination,
                archive.as_deref(),
                if fixture {
                    BundleProfile::CiFixture
                } else {
                    BundleProfile::Dr
                },
            )
            .await
        }
        Action::Restore {
            bundle,
            database,
            storage,
            skip_blobs,
        } => run_restore(&bundle, &database, storage.as_deref(), skip_blobs).await,
        Action::Check { bundle, deep } => run_check(&bundle, deep).await,
        Action::Verify { bundle, database } => run_verify(&bundle, &database).await,
    }
}

/// Admin connection: the same server, maintenance database. `CREATE DATABASE`
/// cannot be issued from inside the database it creates.
fn admin_url_from(db_url: &str) -> String {
    match db_url.rfind('/') {
        Some(i) => format!("{}/postgres", &db_url[..i]),
        None => db_url.to_string(),
    }
}

fn database_url() -> String {
    use crate::common::config::AppConfig;
    std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| AppConfig::from_env().database.connection_string.clone())
}

async fn run_restore(
    bundle: &std::path::Path,
    database: &str,
    storage: Option<&str>,
    skip_blobs: bool,
) -> u8 {
    use crate::application::dtos::backup_dto::RestoreCapabilities;
    use crate::infrastructure::services::restore_service::RestoreService;

    let service = RestoreService::new(admin_url_from(&database_url()));
    match service
        .prepare(bundle, database, &RestoreCapabilities::current())
        .await
    {
        Ok(report) => {
            println!("restored into: {}", report.target_database);
            println!("  bundle schema head: {}", report.bundle_head);
            if report.migrations_applied {
                println!("  migrations were applied — this bundle predates the running binary");
            }
            // The blob half, unless asked to skip it.
            //
            // Done HERE rather than left to the operator as a third command,
            // because forgetting it yields a database that lists every file
            // and serves none of their bytes — and nothing downstream
            // notices: `verify` asks whether the objects are in the BUNDLE,
            // not whether they are in the backend. The next
            // `backend_consistency` run would say so, hours later.
            //
            // Safe to do before the promote: the import is additive and
            // idempotent, and objects nothing references are collectable.
            // That is why the pivot belongs to the database half alone.
            if !skip_blobs {
                match import_bundle_blobs(bundle, &report.target_database, storage).await {
                    Ok(imported) => println!("  blobs: {imported}"),
                    Err(e) => {
                        eprintln!("blob import failed: {e}");
                        eprintln!(
                            "the database is restored but its objects are NOT — \
                             do not promote it. Fix the cause and re-run; the \
                             import is idempotent."
                        );
                        return 1;
                    }
                }
            }

            // The next step is NOT taken automatically. An operator decides to
            // promote after seeing the verification, which is why this prints
            // the command rather than running it.
            println!(
                "\nNothing has been promoted. Verify it next:\n  \
                 enoiko backup verify --bundle {} --database {}",
                bundle.display(),
                report.target_database
            );
            0
        }
        Err(e) => {
            eprintln!("restore failed: {e}");
            1
        }
    }
}

/// Import a bundle's objects into the backend the RESTORED database names.
///
/// The active entry is read from the green database's `auth.admin_settings`
/// and matched against the entries THIS host declares. Both halves matter: the
/// name comes from the data being restored, so the objects land where that
/// deployment expects to read them, and an unmatched name is an error rather
/// than a guess — filling the wrong backend leaves the right one empty and
/// says nothing.
async fn import_bundle_blobs(
    bundle: &std::path::Path,
    database: &str,
    storage: Option<&str>,
) -> Result<String, String> {
    use crate::common::config::AppConfig;
    use crate::infrastructure::services::entry_backend::{
        ActiveEntry, build_entry_backend, resolve_active_entry,
    };
    use crate::infrastructure::services::restore_service::RestoreService;

    let config = AppConfig::from_env();
    let green_url = replace_database(&database_url(), database);
    let green = sqlx::PgPool::connect(&green_url)
        .await
        .map_err(|e| format!("connecting to the restored database: {e}"))?;

    // The flag wins; `.env` (or the config file) answers when it is absent.
    // An operator restoring onto new hardware says it once there rather than
    // remembering a flag under pressure, which is the only time a restore
    // actually happens.
    let storage = storage.map(|s| s.to_string()).or_else(|| {
        config.backup.restore_storage.clone().inspect(|name| {
            println!("  storage entry from OXICLOUD_BACKUP_RESTORE_STORAGE: {name}");
        })
    });
    let entry = match storage.as_deref() {
        // Named explicitly: never fall back. An operator who asked for
        // `s3_prod` and silently got `local_main` because the name was
        // misspelled would have a restore that succeeded into the wrong place,
        // so an unknown name is an error that lists what this host declares.
        Some(name) => config
            .storage_entries
            .iter()
            .find(|e| e.name == name)
            .ok_or_else(|| {
                let declared: Vec<&str> = config
                    .storage_entries
                    .iter()
                    .map(|e| e.name.as_str())
                    .collect();
                format!(
                    "no storage entry named `{name}`. This host declares: {} \
                     (OXICLOUD_STORAGE_ENTRIES).",
                    if declared.is_empty() {
                        "none".to_string()
                    } else {
                        declared.join(", ")
                    }
                )
            })?,
        None => match resolve_active_entry(&green, &config.storage_entries).await {
            Ok(ActiveEntry::Explicit(e)) => e,
            Ok(ActiveEntry::Unset) => config.storage_entries.first().ok_or_else(|| {
                "no storage entries declared — set OXICLOUD_STORAGE_ENTRIES".to_string()
            })?,
            Err(e) => {
                return Err(format!(
                    "resolving the restored instance's storage entry: {e}. Name one \
                     explicitly with `--storage <entry>` if this host spells its entries \
                     differently from the instance the bundle came from."
                ));
            }
        },
    };
    println!("  storage entry: {}", entry.name);
    let backend = build_entry_backend(entry, std::path::Path::new(&config.storage.root_dir));
    backend
        .initialize()
        .await
        .map_err(|e| format!("preparing the backend: {e}"))?;

    let service = RestoreService::new(admin_url_from(&database_url()));
    let report = service
        .import_blobs(bundle, backend.as_ref())
        .await
        .map_err(|e| e.to_string())?;
    Ok(format!(
        "{} imported, {} already present, {} bytes stored",
        report.imported, report.skipped, report.stored_bytes
    ))
}

/// Swap the database component of a connection URL.
///
/// Same job as `RestoreService`'s own, which is private to it; this is the
/// CLI needing to reach the green side it just created.
fn replace_database(url: &str, database: &str) -> String {
    match url.rsplit_once('/') {
        Some((prefix, _)) => format!("{prefix}/{database}"),
        None => url.to_string(),
    }
}

/// Verify a bundle without restoring it.
///
/// Needs no database, no backend and no server: a bundle is self-describing,
/// and every object's name IS its content address, so everything here is
/// answerable from the directory alone.
async fn run_check(bundle: &std::path::Path, deep: bool) -> u8 {
    use crate::application::dtos::backup_dto::RestoreCapabilities;
    use crate::infrastructure::services::backup_bundle::BundleReader;

    let reader = match BundleReader::open(bundle) {
        Ok(r) => r,
        Err(e) => {
            // `open` distinguishes an INTERRUPTED backup (dump and blobs, no
            // manifest — the write order makes that unambiguous) from a
            // corrupt one, and the two send an operator to different places.
            eprintln!("cannot open the bundle: {e}");
            return 1;
        }
    };

    let m = reader.manifest();
    println!("bundle:  {}", bundle.display());
    println!("  product: {} {}", m.product, m.product_version);
    println!("  profile: {:?}", m.profile);
    println!("  schema:  {}", m.migration_head);
    println!("  taken:   {} → {}", m.window_start, m.window_end);
    println!(
        "  blobs:   {} objects, {} referenced",
        m.blob_count, m.blob_referenced_count
    );

    // The cheap half: compatibility, members present, object count against the
    // manifest, and the dump's checksum.
    match reader.preflight(&RestoreCapabilities::current()) {
        Ok(()) => println!("\n✅ structure, compatibility and dump checksum all check out"),
        Err(e) => {
            eprintln!("\n❌ {e}");
            return 1;
        }
    }

    // The reference SET, from filenames alone — the check a COUNT cannot make.
    // Here as well as in `backup_scrub` because this is the hand-audit face of
    // the same questions, and an operator comparing two generations by eye
    // should not have to trigger a job to get the answer the job would give.
    match reader.verify_hash_sum() {
        Ok(Some(v)) if v.matches => println!(
            "✅ the {} objects present are exactly the set the dump references",
            v.counted
        ),
        Ok(Some(v)) => {
            eprintln!(
                "\n❌ the objects present are NOT the set the dump references.\n\
                 \x20  manifest: {}\n\x20  present:  {}\n\x20  counted {} object(s){}\n\
                 This is the failure a count cannot see — one object substituted, or \
                 one referenced twice while another is absent. Compare both sums \
                 against another generation to tell which bundle is the odd one out.",
                v.expected,
                v.actual,
                v.counted,
                if v.unnamed > 0 {
                    format!(
                        ", and {} file(s) in blobs/ whose names are not hashes",
                        v.unnamed
                    )
                } else {
                    String::new()
                }
            );
            return 1;
        }
        // Written before `blob_hash_sum` existed. Not verifiable is not broken.
        Ok(None) => println!(
            "ℹ this bundle predates `blob_hash_sum`, so the object SET cannot be \
             checked — only its size, which agreed above"
        ),
        Err(e) => {
            eprintln!("\n❌ could not read the objects: {e}");
            return 1;
        }
    }

    if !deep {
        println!(
            "\nObject bytes were NOT read. Pass --deep to re-hash every object \
             against its name, which is what catches bit-rot at rest."
        );
        return 0;
    }

    match reader.audit_objects().await {
        Ok(audit) if audit.is_sound() => {
            println!(
                "✅ re-hashed {} objects ({} bytes) — every one matches its name",
                audit.checked, audit.bytes
            );
            0
        }
        Ok(audit) => {
            eprintln!(
                "\n❌ {} of {} objects do NOT hash to the name they are filed under:",
                audit.corrupt.len(),
                audit.checked
            );
            for (name, actual) in audit.corrupt.iter().take(20) {
                eprintln!("    {name}\n      hashes to {actual}");
            }
            if audit.corrupt.len() > 20 {
                eprintln!("    … and {} more", audit.corrupt.len() - 20);
            }
            eprintln!(
                "\nDo not restore from this bundle. Importing it would be refused \
                 object by object, and the reason these must never be forced in is \
                 that a wrong-but-named object makes dedup serve the corruption to \
                 every file that matches it."
            );
            1
        }
        Err(e) => {
            eprintln!("\n❌ could not read the objects: {e}");
            1
        }
    }
}

async fn run_verify(bundle: &std::path::Path, database: &str) -> u8 {
    use crate::infrastructure::services::restore_service::RestoreService;

    let service = RestoreService::new(admin_url_from(&database_url()));
    let report = match service.verify(database, bundle).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("verification failed: {e}");
            return 1;
        }
    };
    println!("blobs referenced: {}", report.referenced);
    println!("unreferenced objects in the bundle: {}", report.orphaned);
    if report.orphaned > 0 {
        println!(
            "  (reclaimable, not a problem — a backup that raced a deletion \
             leaves these)"
        );
    }
    match service.promote(&report, database) {
        Ok(()) => {
            println!(
                "\n✅ `{database}` is coherent and may be promoted. Point the \
                 deployment's database connection at it and restart."
            );
            0
        }
        Err(e) => {
            eprintln!("\n{e}");
            1
        }
    }
}

/// Resolve `--destination` into a local path, or refuse it with the reason.
///
/// The plan's § Where the destination lives specifies a **backend locator**,
/// not a path: `file:///srv/backup`, `s3://bucket/prefix`,
/// `azure://container/prefix`, reusing the same abstraction drives use. §2
/// shipped the LOCAL subset — a bundle is written with `std::fs` — so this
/// accepts the local spellings and refuses the remote ones by name rather
/// than pretending.
///
/// It matters because of what a bare `PathBuf` does with the refused ones:
/// `Path::new("s3://bucket/backups")` is a RELATIVE path whose first
/// component is `s3:`, so `create_dir_all` would quietly make
/// `./s3:/bucket/backups` and the backup would report success. An operator who
/// believed their bundle was in S3 would find out when they needed it.
///
///   * a plain path and `file:///<path>` mean the same local directory,
///     `file://` being the canonical URL form (RFC 8089). `local:<path>`
///     appeared in the plan's prose and was never implemented anywhere, so it
///     is not accepted — inventing an alias would invent a compatibility
///     burden;
///   * `s3://` and `azure://` are refused as NOT YET IMPLEMENTED, pointing at
///     the plan, because they are designed and a reader deserves to know the
///     difference between "never" and "not yet". A single-file bundle is
///     planned the same way — `--archive zip`, decided 2026-12-17, zip rather
///     than tar.gz because a content-addressed bundle has to stay addressable
///     one object at a time;
///   * any other scheme is refused as unknown.
fn resolve_destination(dest: &Path) -> Result<PathBuf, String> {
    let as_str = dest.to_string_lossy().to_string();

    if let Some(rest) = as_str.strip_prefix("file://") {
        // `file:///tmp/x` → `/tmp/x`. `file://host/x` names another machine's
        // filesystem, which this cannot reach.
        if !rest.starts_with('/') {
            return Err(format!(
                "`{as_str}` names a host (`file://<host>/<path>`), which this cannot write to. \
                 For a local path use three slashes: `file:///<path>`."
            ));
        }
        return Ok(PathBuf::from(rest));
    }

    // A scheme is `<alpha><alphanum|+|-|.>*://`. Checked rather than guessed
    // at, so a Windows `C:\path` or a directory legitimately containing a
    // colon is not mistaken for one.
    if let Some(colon) = as_str.find("://") {
        let scheme = &as_str[..colon];
        let looks_like_a_scheme = !scheme.is_empty()
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if looks_like_a_scheme {
            return Err(match scheme {
                "s3" | "azure" => format!(
                    "`{scheme}://` destinations are designed but NOT YET IMPLEMENTED — \
                     `docs/plan/backup-and-restore.md` § Where the destination lives. A bundle \
                     is written with the filesystem today, so write it locally and sync it from \
                     there; that also keeps a local copy for `backup check --deep` to audit.\n\
                     Local forms: `file:///srv/backup`, or a plain `/srv/backup`."
                ),
                other => format!(
                    "`{other}://` is not a destination this understands. Local forms: \
                     `file:///srv/backup`, or a plain `/srv/backup`. `s3://` and \
                     `azure://` are planned — see `docs/plan/backup-and-restore.md`."
                ),
            });
        }
    }

    Ok(dest.to_path_buf())
}

async fn run_create(
    destination: Option<PathBuf>,
    archive: Option<&str>,
    profile: BundleProfile,
) -> u8 {
    use crate::application::services::backend_write_gate::BackendWriteGate;
    use crate::common::config::AppConfig;
    use crate::infrastructure::services::backup_bundle::ArchiveFormat;
    use crate::infrastructure::services::backup_service::{BackupService, default_destination};

    let config = AppConfig::from_env();
    // Same source the server boots on, so a bundle describes the database an
    // operator actually runs — `DATABASE_URL` wins, as everywhere else.
    let db_url =
        std::env::var("DATABASE_URL").unwrap_or_else(|_| config.database.connection_string.clone());

    let pool = match sqlx::PgPool::connect(&db_url).await {
        Ok(p) => Arc::new(p),
        Err(e) => {
            eprintln!("cannot connect to the database: {e}");
            return 1;
        }
    };

    // The backend the server would be using: the entry named in
    // `auth.admin_settings`, falling back to the first declared one exactly
    // as boot does. Reading it rather than taking a flag means a bundle can
    // never quietly describe a backend nobody is serving from.
    use crate::infrastructure::services::entry_backend::{ActiveEntry, resolve_active_entry};
    let entry = match resolve_active_entry(pool.as_ref(), &config.storage_entries).await {
        Ok(ActiveEntry::Explicit(e)) => e,
        Ok(ActiveEntry::Unset) => match config.storage_entries.first() {
            Some(e) => e,
            None => {
                eprintln!("no storage entries declared — set OXICLOUD_STORAGE_ENTRIES");
                return 1;
            }
        },
        // A stored name that matches no declared entry resolves to an Err
        // here, and that is the right outcome for a backup: guessing which
        // backend a bundle describes is how a manifest ends up naming a
        // locator nothing was ever read from.
        Err(e) => {
            eprintln!("cannot resolve the active storage entry: {e}");
            return 1;
        }
    };
    let backend = crate::infrastructure::services::entry_backend::build_entry_backend(
        entry,
        std::path::Path::new(&config.storage.root_dir),
    );

    // A standalone CLI run owns its own gate: there is no server process to
    // share one with. The hold still matters — it is what a concurrently
    // running server's `backend_reclaim` would observe — but a separate
    // process cannot see this one's memory, so the real protection for the
    // CLI path is the orphan grace window, not this object. Stated plainly
    // rather than implied: see § What the backup actually has to do about
    // other jobs.
    let gate = Arc::new(BackendWriteGate::new());

    let (dest, archive_format) = match destination {
        Some(given) => match resolve_destination(&given) {
            Ok(path) => {
                // A destination ending in `.zip` names the ARCHIVE, so the
                // bundle directory is its stem and the packaging is implied.
                // Said out loud, never assumed in silence.
                match ArchiveFormat::from_extension(&path) {
                    Some(inferred) => {
                        println!(
                            "  inferred --archive {} from the destination's suffix",
                            inferred.extension()
                        );
                        let parent = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
                        (parent, Some(inferred))
                    }
                    None => (path, None),
                }
            }
            Err(why) => {
                eprintln!("{why}");
                return 2;
            }
        },
        None => (
            default_destination(std::path::Path::new(&config.storage.root_dir)),
            None,
        ),
    };
    // An explicit flag wins over the inference, and `value_parser` has already
    // rejected anything but `zip`.
    let archive_format = match archive {
        Some("zip") => Some(ArchiveFormat::Zip),
        Some(_) => None,
        None => archive_format,
    };
    if let Err(e) = std::fs::create_dir_all(&dest) {
        eprintln!("cannot create {}: {e}", dest.display());
        return 1;
    }

    // The entry is resolved above, so the locator is known rather than
    // guessed: its root for a local entry, otherwise the entry name, which is
    // what identifies an S3 or Azure target in `OXICLOUD_STORAGE_ENTRIES`.
    let locator = entry.root_dir.clone().unwrap_or_else(|| entry.name.clone());
    // The CLI passes its destination per invocation, so the scheduled one is
    // `None` here: there is no cadence to inherit.
    let service = BackupService::new(pool, backend, gate, db_url, locator, None);
    match service.create_bundle(&dest, profile).await {
        Ok(summary) => {
            println!("bundle: {}", summary.layout.dir.display());
            println!(
                "  dump: {} bytes, blobs: {} objects, {} bytes stored",
                summary.dump_bytes, summary.blob_count, summary.blob_bytes
            );
            // Packaging happens AFTER a whole bundle, never instead of one:
            // `check`, `import_blobs` and retention all keep working on the
            // directory, and the archive is what leaves the box.
            if let Some(format) = archive_format {
                match crate::infrastructure::services::backup_bundle::pack(&summary.layout, format)
                {
                    Ok((path, size)) => {
                        println!("  archive: {} ({size} bytes)", path.display());
                        println!(
                            "  the DIRECTORY is still the bundle — `backup check` and \
                             `backup restore` read that, not the archive"
                        );
                    }
                    Err(e) => {
                        // The bundle itself is sound; only the convenience copy
                        // failed. Say so precisely rather than implying the
                        // backup did not happen.
                        eprintln!("the bundle was written, but packing it failed: {e}");
                        return 1;
                    }
                }
            }
            0
        }
        Err(e) => {
            eprintln!("backup failed: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The local spellings, all three meaning one directory.
    #[test]
    fn every_local_form_resolves_to_the_same_path() {
        for given in ["/srv/backup", "file:///srv/backup"] {
            assert_eq!(
                resolve_destination(Path::new(given)).unwrap(),
                PathBuf::from("/srv/backup"),
                "{given}"
            );
        }
        // Relative stays relative — resolved by the OS, not here.
        assert_eq!(
            resolve_destination(Path::new("backups")).unwrap(),
            PathBuf::from("backups")
        );
    }

    /// A planned-but-unbuilt destination says so, and does not become a
    /// directory named after its scheme.
    #[test]
    fn a_remote_locator_is_refused_as_not_yet_implemented() {
        for given in ["s3://bucket/prefix", "azure://container/prefix"] {
            let err = resolve_destination(Path::new(given)).unwrap_err();
            assert!(err.contains("NOT YET IMPLEMENTED"), "{given}: {err}");
            assert!(
                err.contains("backup-and-restore.md"),
                "{given}: a refusal for something DESIGNED must point at the design: {err}"
            );
        }

        // THE POINT. Without the refusal that string is a relative path whose
        // first component is the scheme, so the bundle lands in
        // `./s3:/bucket/prefix` and the run reports success — discovered when
        // the bundle is needed, which is the worst moment.
        assert_eq!(
            Path::new("s3://bucket/prefix")
                .components()
                .next()
                .unwrap()
                .as_os_str(),
            "s3:"
        );
        assert!(Path::new("s3://bucket/prefix").is_relative());
    }

    /// An unknown scheme is refused too, and names the forms that work.
    #[test]
    fn an_unknown_scheme_names_the_working_forms() {
        let err = resolve_destination(Path::new("ftp://host/x")).unwrap_err();
        assert!(err.contains("not a destination this understands"), "{err}");
        assert!(err.contains("file:///srv/backup"), "{err}");
    }

    /// `file://host/path` names another machine. Refused, not silently taken
    /// as `./host/path`.
    #[test]
    fn a_file_url_with_a_host_is_refused() {
        let err = resolve_destination(Path::new("file://nas/backups")).unwrap_err();
        assert!(err.contains("names a host"), "{err}");
        assert!(
            err.contains("three slashes"),
            "and says how to fix it: {err}"
        );
    }

    /// A colon in a path is not a scheme.
    #[test]
    fn a_colon_in_a_path_is_not_a_scheme() {
        for given in ["/srv/odd:name", "://weird"] {
            assert_eq!(
                resolve_destination(Path::new(given)).unwrap(),
                PathBuf::from(given),
                "{given}"
            );
        }
    }
}
