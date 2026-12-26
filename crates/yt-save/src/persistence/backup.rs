use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, backup::Backup};

use super::Store;

const PENDING_RESTORE: &str = "pending.sqlite3";
const RESTORE_JOURNAL: &str = "restore-transaction.txt";
const RESTORE_CONFIRMED: &str = "restore-confirmed";
const REQUIRED_BACKUP_SCHEMA: [(&str, &[&str]); 4] = [
    ("downloads", &["id", "url", "title", "status", "created_at", "updated_at"]),
    ("app_settings", &["key", "value", "updated_at"]),
    ("playlist_subscriptions", &["id", "url", "created_at"]),
    (
        "playlist_subscription_entries",
        &[
            "subscription_id",
            "media_key",
            "available",
            "first_seen_at",
            "last_seen_at",
            "state_updated_at",
            "state",
        ],
    ),
];

impl Store {
    /// Export a consistent SQLite-only copy of the application database.
    ///
    /// Existing files are never replaced. Authentication cookies are held in a
    /// separate DPAPI-protected vault and are not part of this database.
    pub async fn export_backup(&self, destination: PathBuf) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.export_backup_blocking(destination))
            .await
            .context("join SQLite backup task")?
    }

    fn export_backup_blocking(&self, destination: PathBuf) -> Result<()> {
        let parent = destination_parent(&destination);
        ensure!(
            parent.is_dir(),
            "backup destination directory does not exist: {}",
            parent.display()
        );
        ensure!(destination.file_name().is_some(), "backup destination must name a file");
        reject_existing_destination(&destination)?;

        let (temp_path, file) = create_temporary_backup_file(parent, "backup")?;
        let temp_file = TemporaryBackup::new(temp_path.clone());
        drop(file);

        write_and_check_backup(&self.path, &temp_path)?;

        // Rename the fully validated temporary file into place. The Windows
        // API used below is atomic on the same volume and refuses an existing
        // destination, including one created after the earlier check.
        publish_without_replacing(&temp_path, &destination).with_context(|| {
            format!(
                "publish SQLite backup without replacing an existing destination {}",
                destination.display()
            )
        })?;

        drop(temp_file);
        Ok(())
    }

    /// Stage a selected application database for restoration on the next launch.
    ///
    /// The chosen file is copied through SQLite's online backup API, validated,
    /// and left under the application's data directory. The live database and
    /// cookie vault are never touched by this operation.
    pub async fn stage_restore(source: PathBuf, restore_directory: PathBuf) -> Result<PathBuf> {
        tokio::task::spawn_blocking(move || stage_restore_blocking(&source, &restore_directory))
            .await
            .context("join database restore staging task")?
    }

    /// Cancel a pending restore without deleting its staged database copy.
    pub async fn cancel_pending_restore(restore_directory: PathBuf) -> Result<Option<PathBuf>> {
        tokio::task::spawn_blocking(move || cancel_pending_restore_blocking(&restore_directory))
            .await
            .context("join pending restore cancellation task")?
    }

    /// Recover an interrupted restore or apply a staged restore before the UI
    /// opens the normal store. Returns a notice for the startup status bar.
    pub fn open_with_pending_restore(
        database_path: PathBuf,
        restore_directory: PathBuf,
    ) -> Result<(Self, Option<String>)> {
        open_with_pending_restore_blocking(&database_path, &restore_directory)
    }
}

fn stage_restore_blocking(source: &Path, restore_directory: &Path) -> Result<PathBuf> {
    fs::create_dir_all(restore_directory).with_context(|| {
        format!("create database restore directory {}", restore_directory.display())
    })?;
    let pending = restore_directory.join(PENDING_RESTORE);
    let journal = restore_directory.join(RESTORE_JOURNAL);
    let confirmed = restore_directory.join(RESTORE_CONFIRMED);
    ensure!(
        !pending.exists() && !journal.exists() && !confirmed.exists(),
        "a database restore is already pending or needs recovery in {}; finish or inspect it before staging another",
        restore_directory.display()
    );

    let (temporary_path, file) = create_temporary_backup_file(restore_directory, "staging")?;
    let temporary = TemporaryBackup::new(temporary_path.clone());
    drop(file);
    copy_database_with_online_backup(source, &temporary_path)?;
    validate_application_backup(&temporary_path)?;
    publish_without_replacing(&temporary_path, &pending)
        .with_context(|| format!("stage database restore at {}", pending.display()))?;
    drop(temporary);
    Ok(pending)
}

fn cancel_pending_restore_blocking(restore_directory: &Path) -> Result<Option<PathBuf>> {
    let journal = restore_directory.join(RESTORE_JOURNAL);
    let confirmed = restore_directory.join(RESTORE_CONFIRMED);
    ensure!(
        !journal.exists() && !confirmed.exists(),
        "a database restore transaction has started and can only be recovered during startup"
    );
    let pending = restore_directory.join(PENDING_RESTORE);
    preserve_restore_file(&pending, restore_directory, "cancelled")
}

fn open_with_pending_restore_blocking(
    database_path: &Path,
    restore_directory: &Path,
) -> Result<(Store, Option<String>)> {
    let pending = restore_directory.join(PENDING_RESTORE);
    let journal = restore_directory.join(RESTORE_JOURNAL);
    let confirmed = restore_directory.join(RESTORE_CONFIRMED);

    if confirmed.exists() {
        let rollback = read_restore_confirmation(&confirmed, restore_directory)?;
        let active_store = validate_application_backup(database_path)
            .and_then(|()| Store::open(database_path.to_path_buf()));
        let store = match active_store {
            Ok(store) => store,
            Err(active_error) => {
                let Some(snapshot) = rollback.as_deref() else {
                    bail!(
                        "the confirmed restored database is missing or invalid ({active_error:#}); no rollback snapshot is available, so the database was left untouched"
                    );
                };
                rollback_original_database(database_path, Some(snapshot)).with_context(|| {
                    format!(
                        "recover the retained original database after the confirmed database failed validation ({active_error:#})"
                    )
                })?;
                let preserved = preserve_restore_file(&pending, restore_directory, "recovered")?;
                let store = Store::open(database_path.to_path_buf())?;
                let _ = fs::remove_file(&journal);
                let _ = fs::remove_file(&confirmed);
                return Ok((
                    store,
                    Some(format!(
                        "The confirmed restored database was missing or invalid ({active_error:#}); the original database was recovered. {} {}",
                        preserved.map_or_else(
                            || format!("Restore files remain in {}.", restore_directory.display()),
                            |path| format!("The staged copy was preserved at {}.", path.display())
                        ),
                        rollback_status(Some(snapshot))
                    )),
                ));
            }
        };
        let applied = preserve_restore_file(&pending, restore_directory, "applied")?;
        let _ = fs::remove_file(&journal);
        let _ = fs::remove_file(&confirmed);
        let notice = Some(format!(
            "Database restore is active. {} {} Saved download paths remain unchanged and sign-in cookies were excluded.",
            applied.map_or_else(
                || format!("Restore files remain in {}.", restore_directory.display()),
                |path| format!("The staged copy was preserved at {}.", path.display())
            ),
            rollback_status(rollback.as_deref())
        ));
        return Ok((store, notice));
    }

    if journal.exists() {
        let rollback = read_restore_journal(&journal)?;
        rollback_original_database(database_path, rollback.as_deref())
            .context("recover the original database after an interrupted restore")?;
        let preserved = preserve_restore_file(&pending, restore_directory, "recovered")?;
        fs::remove_file(&journal)
            .with_context(|| format!("remove completed restore journal {}", journal.display()))?;
        let _ = fs::remove_file(&confirmed);
        let store = Store::open(database_path.to_path_buf())?;
        return Ok((
            store,
            Some(format!(
                "An interrupted database restore was rolled back. {} {} The original database is active.",
                preserved.map_or_else(
                    || format!("Restore files remain in {}.", restore_directory.display()),
                    |path| format!("The staged copy was preserved at {}.", path.display())
                ),
                rollback_status(rollback.as_deref())
            )),
        ));
    }

    if !pending.exists() {
        return Ok((Store::open(database_path.to_path_buf())?, None));
    }

    if let Err(error) = validate_application_backup(&pending) {
        let preserved = preserve_restore_file(&pending, restore_directory, "rejected")?;
        let store = Store::open(database_path.to_path_buf())?;
        return Ok((
            store,
            Some(format!(
                "A staged database was rejected ({error:#}). {} The current database is still active.",
                preserved.map_or_else(
                    || format!("Restore files remain in {}.", restore_directory.display()),
                    |path| format!("The candidate was preserved at {}.", path.display())
                )
            )),
        ));
    }

    let rollback = if database_path.exists() {
        match create_rollback_snapshot(database_path, restore_directory) {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                let store = Store::open(database_path.to_path_buf())?;
                return Ok((
                    store,
                    Some(format!(
                        "The staged restore remains at {} because a rollback snapshot could not be created ({error:#}). The current database is still active.",
                        pending.display()
                    )),
                ));
            }
        }
    } else {
        None
    };
    if let Err(error) = write_restore_journal(&journal, rollback.as_deref()) {
        let store = Store::open(database_path.to_path_buf())?;
        return Ok((
            store,
            Some(format!(
                "The staged restore remains at {} because its recovery journal could not be written ({error:#}). The current database is still active. {}",
                pending.display(),
                rollback_status(rollback.as_deref())
            )),
        ));
    }

    let apply_result = apply_candidate_database(database_path, &pending);
    match apply_result {
        Ok(store) => {
            if let Err(confirm_error) =
                write_restore_confirmation(&confirmed, restore_directory, rollback.as_deref())
            {
                rollback_original_database(database_path, rollback.as_deref()).context(
                    "restore the original database after confirmation could not be recorded",
                )?;
                let preserved = preserve_restore_file(&pending, restore_directory, "recovered")?;
                fs::remove_file(&journal).with_context(|| {
                    format!("remove restore journal {} after rollback", journal.display())
                })?;
                let store = Store::open(database_path.to_path_buf())?;
                return Ok((
                    store,
                    Some(format!(
                        "The database restore could not be recorded ({confirm_error:#}) and was rolled back. {} {}",
                        preserved.map_or_else(
                            || format!("Restore files remain in {}.", restore_directory.display()),
                            |path| format!("Its staged copy was preserved at {}.", path.display())
                        ),
                        rollback_status(rollback.as_deref())
                    )),
                ));
            }
            let preserved = preserve_restore_file(&pending, restore_directory, "applied")?;
            fs::remove_file(&journal)
                .with_context(|| format!("remove restore journal {}", journal.display()))?;
            fs::remove_file(&confirmed)
                .with_context(|| format!("remove restore confirmation {}", confirmed.display()))?;
            Ok((
                store,
                Some(format!(
                    "Database restore applied. {} {} Saved download paths remain unchanged and sign-in cookies were excluded.",
                    preserved.map_or_else(
                        || format!("Restore files remain in {}.", restore_directory.display()),
                        |path| format!("The staged copy was preserved at {}.", path.display())
                    ),
                    rollback_status(rollback.as_deref())
                )),
            ))
        }
        Err(error) => {
            rollback_original_database(database_path, rollback.as_deref()).context(
                "restore the original database after the staged database failed to open",
            )?;
            let preserved = preserve_restore_file(&pending, restore_directory, "rejected")?;
            fs::remove_file(&journal).with_context(|| {
                format!("remove restore journal {} after rollback", journal.display())
            })?;
            let store = Store::open(database_path.to_path_buf())?;
            Ok((
                store,
                Some(format!(
                    "The staged database could not be opened ({error:#}); the original database was restored. {} {}",
                    preserved.map_or_else(
                        || format!("Restore files remain in {}.", restore_directory.display()),
                        |path| format!("The candidate was preserved at {}.", path.display())
                    ),
                    rollback_status(rollback.as_deref())
                )),
            ))
        }
    }
}

fn open_integrity_checked_database(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open candidate database {} read-only", path.display()))?;
    let mut quick_check = connection.prepare("PRAGMA quick_check")?;
    let checks = quick_check
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        checks.len() == 1 && checks[0] == "ok",
        "SQLite quick_check rejected {}: {}",
        path.display(),
        checks.join("; ")
    );
    drop(quick_check);
    Ok(connection)
}

fn validate_application_backup(path: &Path) -> Result<()> {
    let connection = open_integrity_checked_database(path)?;

    // Earlier releases had only the downloads table, with optional playlist
    // subscriptions. Store::open creates the newer tables and migrates columns.
    let table_exists = |name: &str| -> Result<bool> {
        Ok(connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [name],
            |row| row.get(0),
        )?)
    };
    let legacy = !table_exists("app_settings")? && !table_exists("playlist_subscription_entries")?;
    let legacy_schema: &[(&str, &[&str])] = &[(
        "downloads",
        &["id", "url", "title", "source", "status", "progress", "created_at", "updated_at"],
    )];
    let schema = if legacy { legacy_schema } else { &REQUIRED_BACKUP_SCHEMA };

    for &(table, required_columns) in schema {
        let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(!columns.is_empty(), "database backup is missing the required `{table}` table");
        let missing = required_columns
            .iter()
            .filter(|column| !columns.iter().any(|actual| actual == **column))
            .copied()
            .collect::<Vec<_>>();
        ensure!(
            missing.is_empty(),
            "database backup table `{table}` is missing required columns: {}",
            missing.join(", ")
        );
    }

    let mut statement = connection.prepare("PRAGMA foreign_key_check")?;
    let mut rows = statement.query([])?;
    let mut violations = 0usize;
    while rows.next()?.is_some() {
        violations += 1;
    }
    ensure!(violations == 0, "database backup contains {violations} foreign-key violation(s)");
    Ok(())
}

pub(super) fn create_rollback_snapshot(
    database_path: &Path,
    restore_directory: &Path,
) -> Result<PathBuf> {
    let (temporary_path, file) = create_temporary_backup_file(restore_directory, "rollback")?;
    let temporary = TemporaryBackup::new(temporary_path.clone());
    drop(file);
    copy_database_with_online_backup(database_path, &temporary_path)?;
    let rollback = restore_directory.join(format!("rollback-{}.sqlite3", uuid::Uuid::new_v4()));
    publish_without_replacing(&temporary_path, &rollback)
        .with_context(|| format!("retain rollback database at {}", rollback.display()))?;
    drop(temporary);
    Ok(rollback)
}

pub(super) fn write_restore_journal(journal: &Path, rollback: Option<&Path>) -> Result<()> {
    let rollback_name = rollback
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "none".to_owned());
    let contents = format!("yt-save-restore-v1\nprepared\n{rollback_name}\n");
    let parent = destination_parent(journal);
    let (temporary_path, mut file) = create_temporary_backup_file(parent, "journal")?;
    let temporary = TemporaryBackup::new(temporary_path.clone());
    use std::io::Write;
    file.write_all(contents.as_bytes())?;
    file.sync_all().context("flush restore journal")?;
    drop(file);
    publish_without_replacing(&temporary_path, journal)
        .with_context(|| format!("publish restore journal {}", journal.display()))?;
    drop(temporary);
    Ok(())
}

fn read_restore_journal(journal: &Path) -> Result<Option<PathBuf>> {
    let contents = fs::read_to_string(journal)
        .with_context(|| format!("read restore journal {}", journal.display()))?;
    let lines = contents.lines().collect::<Vec<_>>();
    ensure!(
        lines.len() == 3 && lines[0] == "yt-save-restore-v1" && lines[1] == "prepared",
        "restore journal is invalid; database files were left untouched at {}",
        journal.display()
    );
    if lines[2] == "none" {
        return Ok(None);
    }
    let name = Path::new(lines[2]);
    ensure!(
        name.components().count() == 1
            && lines[2].starts_with("rollback-")
            && name
                .extension()
                .is_some_and(|extension| extension == std::ffi::OsStr::new("sqlite3")),
        "restore journal contains an unsafe rollback path"
    );
    let path = journal.parent().unwrap_or_else(|| Path::new(".")).join(name);
    ensure!(path.is_file(), "rollback snapshot is missing: {}", path.display());
    open_integrity_checked_database(&path).context("validate retained rollback snapshot")?;
    Ok(Some(path))
}

fn rollback_status(rollback: Option<&Path>) -> String {
    match rollback {
        Some(path) if path.is_file() => {
            format!("Rollback snapshot retained at {}.", path.display())
        }
        Some(path) => {
            format!("The recorded rollback snapshot is unavailable at {}.", path.display())
        }
        None => "No pre-restore database snapshot was recorded.".to_owned(),
    }
}

pub(super) fn write_restore_confirmation(
    confirmed: &Path,
    restore_directory: &Path,
    rollback: Option<&Path>,
) -> Result<()> {
    if confirmed.exists() {
        return Ok(());
    }
    let rollback_name = rollback
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "none".to_owned());
    let contents = format!("yt-save-restore-confirmed-v1\n{rollback_name}\n");
    let (temporary_path, mut file) = create_temporary_backup_file(restore_directory, "confirmed")?;
    let temporary = TemporaryBackup::new(temporary_path.clone());
    use std::io::Write;
    file.write_all(contents.as_bytes())?;
    file.sync_all().context("flush restore confirmation")?;
    drop(file);
    publish_without_replacing(&temporary_path, confirmed)
        .with_context(|| format!("publish restore confirmation {}", confirmed.display()))?;
    drop(temporary);
    Ok(())
}

fn read_restore_confirmation(
    confirmed: &Path,
    restore_directory: &Path,
) -> Result<Option<PathBuf>> {
    let contents = fs::read_to_string(confirmed)
        .with_context(|| format!("read restore confirmation {}", confirmed.display()))?;
    let lines = contents.lines().collect::<Vec<_>>();
    ensure!(
        lines.len() == 2 && lines[0] == "yt-save-restore-confirmed-v1",
        "restore confirmation is invalid; database files were left untouched at {}",
        confirmed.display()
    );
    if lines[1] == "none" {
        return Ok(None);
    }
    let name = Path::new(lines[1]);
    ensure!(
        name.components().count() == 1
            && lines[1].starts_with("rollback-")
            && name
                .extension()
                .is_some_and(|extension| extension == std::ffi::OsStr::new("sqlite3")),
        "restore confirmation contains an unsafe rollback path"
    );
    let rollback = restore_directory.join(name);
    Ok(Some(rollback))
}

pub(super) fn apply_candidate_database(database_path: &Path, pending: &Path) -> Result<Store> {
    if database_path.exists() {
        checkpoint_database(database_path)?;
    }
    let parent = destination_parent(database_path);
    let (replacement_path, file) = create_temporary_backup_file(parent, "restore")?;
    let replacement = TemporaryBackup::new(replacement_path.clone());
    drop(file);
    copy_database_with_online_backup(pending, &replacement_path)?;
    validate_application_backup(&replacement_path)?;

    remove_database_sidecars(database_path)?;
    replace_file_atomically(&replacement_path, database_path)
        .with_context(|| format!("replace application database {}", database_path.display()))?;
    drop(replacement);
    Store::open(database_path.to_path_buf())
}

fn rollback_original_database(database_path: &Path, rollback: Option<&Path>) -> Result<()> {
    match rollback {
        Some(snapshot) => {
            let parent = destination_parent(database_path);
            let (replacement_path, file) = create_temporary_backup_file(parent, "rollback-apply")?;
            let replacement = TemporaryBackup::new(replacement_path.clone());
            drop(file);
            copy_database_with_online_backup(snapshot, &replacement_path)?;
            open_integrity_checked_database(&replacement_path)?;
            remove_database_sidecars(database_path)?;
            replace_file_atomically(&replacement_path, database_path).with_context(|| {
                format!("restore application database from {}", snapshot.display())
            })?;
            drop(replacement);
        }
        None => {
            remove_database_sidecars(database_path)?;
            match fs::remove_file(database_path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "remove database created by failed restore {}",
                            database_path.display()
                        )
                    });
                }
            }
        }
    }
    Ok(())
}

fn checkpoint_database(path: &Path) -> Result<()> {
    let connection = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .with_context(|| {
            format!("open database {} to checkpoint before restore", path.display())
        })?;
    connection.busy_timeout(Duration::from_secs(5))?;
    let (busy, _log_frames, _checkpointed_frames): (i64, i64, i64) = connection
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .context("checkpoint current database before restore")?;
    ensure!(busy == 0, "current database remained busy during restore checkpoint");
    drop(connection);
    remove_database_sidecars(path)
}

fn remove_database_sidecars(path: &Path) -> Result<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        let sidecar = PathBuf::from(sidecar);
        match fs::remove_file(&sidecar) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("remove stale SQLite sidecar {}", sidecar.display()));
            }
        }
    }
    Ok(())
}

fn preserve_restore_file(
    source: &Path,
    restore_directory: &Path,
    label: &str,
) -> Result<Option<PathBuf>> {
    if !source.exists() {
        return Ok(None);
    }
    for _ in 0..8 {
        let destination =
            restore_directory.join(format!("{label}-{}.sqlite3", uuid::Uuid::new_v4()));
        match publish_without_replacing(source, &destination) {
            Ok(()) => {
                match fs::remove_file(source) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("finish preserving staged restore file {}", source.display())
                        });
                    }
                }
                return Ok(Some(destination));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("preserve staged restore file {}", source.display()));
            }
        }
    }
    bail!("could not choose a unique name to preserve staged restore {}", source.display())
}

fn destination_parent(destination: &Path) -> &Path {
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    if parent.as_os_str().is_empty() { Path::new(".") } else { parent }
}

fn reject_existing_destination(destination: &Path) -> Result<()> {
    match fs::symlink_metadata(destination) {
        Ok(_) => bail!(
            "backup destination already exists; choose a new file name: {}",
            destination.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("inspect backup destination {}", destination.display())),
    }
}

fn create_temporary_backup_file(parent: &Path, label: &str) -> Result<(PathBuf, File)> {
    for _ in 0..8 {
        let path = parent.join(format!(".yt-save-{label}-{}.sqlite3", uuid::Uuid::new_v4()));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => {
                return Ok((path, file));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("reserve temporary SQLite backup beside {}", parent.display())
                });
            }
        }
    }
    bail!("could not reserve a unique temporary SQLite backup file")
}

fn write_and_check_backup(source_path: &Path, temp_path: &Path) -> Result<()> {
    copy_database_with_online_backup(source_path, temp_path)
}

fn copy_database_with_online_backup(source_path: &Path, temp_path: &Path) -> Result<()> {
    let source =
        Connection::open_with_flags(source_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("open SQLite source {} read-only", source_path.display()))?;
    source.busy_timeout(Duration::from_secs(5))?;
    let mut destination = Connection::open(temp_path)
        .with_context(|| format!("open SQLite destination {}", temp_path.display()))?;
    {
        let backup = Backup::new(&source, &mut destination)
            .context("initialize consistent SQLite online backup")?;
        backup
            .run_to_completion(128, Duration::from_millis(20), None)
            .context("copy SQLite database")?;
    }
    let mut statement = destination.prepare("PRAGMA quick_check")?;
    let checks = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        checks.len() == 1 && checks[0] == "ok",
        "SQLite copy integrity check failed: {}",
        checks.join("; ")
    );
    drop(statement);
    drop(destination);
    drop(source);
    Ok(())
}

#[cfg(windows)]
fn publish_without_replacing(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

    let source = source.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let destination = destination.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let moved =
        unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if moved == 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

#[cfg(windows)]
fn replace_file_atomically(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let source = source.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let destination = destination.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let replaced = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if replaced == 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

#[cfg(not(windows))]
fn replace_file_atomically(source: &Path, destination: &Path) -> std::io::Result<()> {
    fs::rename(source, destination)
}

#[cfg(not(windows))]
fn publish_without_replacing(source: &Path, destination: &Path) -> std::io::Result<()> {
    // Keep the non-Windows fallback no-overwrite safe as well. The shipped app
    // uses MoveFileW, which also works on Windows filesystems without hard links.
    fs::hard_link(source, destination)
}

struct TemporaryBackup {
    path: PathBuf,
}

impl TemporaryBackup {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for TemporaryBackup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        for suffix in ["-journal", "-wal", "-shm"] {
            let mut sidecar = self.path.as_os_str().to_owned();
            sidecar.push(suffix);
            let _ = fs::remove_file(PathBuf::from(sidecar));
        }
    }
}
