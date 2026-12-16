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
    /// Restore a bundle into a NEW database and migrate it. Stops there:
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
        Action::Restore { bundle, database } => run_restore(&bundle, &database).await,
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

async fn run_restore(bundle: &std::path::Path, database: &str) -> u8 {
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
