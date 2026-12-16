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

use std::path::PathBuf;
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
            fixture,
        } => {
            run_create(
                destination,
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
            skip_blobs,
        } => run_restore(&bundle, &database, skip_blobs).await,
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

async fn run_restore(bundle: &std::path::Path, database: &str, skip_blobs: bool) -> u8 {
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
                match import_bundle_blobs(bundle, &report.target_database).await {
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
async fn import_bundle_blobs(bundle: &std::path::Path, database: &str) -> Result<String, String> {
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

    let entry = match resolve_active_entry(&green, &config.storage_entries).await {
        Ok(ActiveEntry::Explicit(e)) => e,
        Ok(ActiveEntry::Unset) => config.storage_entries.first().ok_or_else(|| {
            "no storage entries declared — set OXICLOUD_STORAGE_ENTRIES".to_string()
        })?,
        Err(e) => {
            return Err(format!(
                "resolving the restored instance's storage entry: {e}"
            ));
        }
    };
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

async fn run_create(destination: Option<PathBuf>, profile: BundleProfile) -> u8 {
    use crate::application::services::backend_write_gate::BackendWriteGate;
    use crate::common::config::AppConfig;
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

    let dest = destination
        .unwrap_or_else(|| default_destination(std::path::Path::new(&config.storage.root_dir)));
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
            0
        }
        Err(e) => {
            eprintln!("backup failed: {e}");
            1
        }
    }
}
