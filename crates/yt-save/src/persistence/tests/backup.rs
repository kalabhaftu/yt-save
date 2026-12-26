use super::super::*;

fn create_legacy_database(path: &std::path::Path) {
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE downloads (
            id TEXT PRIMARY KEY NOT NULL, url TEXT NOT NULL, title TEXT NOT NULL,
            source TEXT NOT NULL DEFAULT '', status TEXT NOT NULL,
            progress REAL NOT NULL DEFAULT 0, downloaded_bytes INTEGER, total_bytes INTEGER,
            speed_bytes_per_second REAL, eta_seconds INTEGER, output_path TEXT, error TEXT,
            created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
         );
         INSERT INTO downloads (id, url, title, status, created_at, updated_at)
         VALUES ('legacy', 'https://example.test/media', 'Legacy', 'Completed', 1, 2);",
        )
        .unwrap();
}

#[tokio::test]
async fn legacy_downloads_only_backup_is_staged_and_migrated() {
    let temp_dir = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let source = temp_dir.join("legacy.sqlite3");
    let active = temp_dir.join("active.sqlite3");
    let restore = temp_dir.join("restore");
    create_legacy_database(&source);
    drop(Store::open(active.clone()).unwrap());
    Store::stage_restore(source, restore.clone()).await.unwrap();
    let (store, _) = Store::open_with_pending_restore(active, restore).unwrap();
    let rows = store.list_downloads().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "legacy");
    drop(store);
    std::fs::remove_dir_all(temp_dir).unwrap();
}

#[tokio::test]
async fn interrupted_restore_recovers_legacy_original_before_migration() {
    let temp_dir = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let active = temp_dir.join("active.sqlite3");
    let source = temp_dir.join("source.sqlite3");
    let restore = temp_dir.join("restore");
    create_legacy_database(&active);
    drop(Store::open(source.clone()).unwrap());
    Store::stage_restore(source, restore.clone()).await.unwrap();
    let rollback = super::super::backup::create_rollback_snapshot(&active, &restore).unwrap();
    super::super::backup::write_restore_journal(
        &restore.join("restore-transaction.txt"),
        Some(&rollback),
    )
    .unwrap();
    drop(
        super::super::backup::apply_candidate_database(&active, &restore.join("pending.sqlite3"))
            .unwrap(),
    );
    let (store, notice) = Store::open_with_pending_restore(active, restore).unwrap();
    assert!(notice.unwrap().contains("rolled back"));
    let rows = store.list_downloads().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "legacy");
    drop(store);
    std::fs::remove_dir_all(temp_dir).unwrap();
}

#[tokio::test]
async fn exported_backup_contains_database_content_and_passes_quick_check() {
    let temp_dir = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let db_path = temp_dir.join("state.sqlite3");
    let backup_path = temp_dir.join("export.sqlite3");
    let store = Store::open(db_path).unwrap();
    store.set_max_concurrent_downloads(7, 42).await.unwrap();
    store
        .save_download(DownloadRecord::queued(
            "backup-row".to_owned(),
            "https://example.test/media".to_owned(),
            43,
        ))
        .await
        .unwrap();

    store.export_backup(backup_path.clone()).await.unwrap();

    let backup =
        Connection::open_with_flags(&backup_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let quick_check: String = backup.query_row("PRAGMA quick_check", [], |row| row.get(0)).unwrap();
    assert_eq!(quick_check, "ok");
    let download_url: String = backup
        .query_row("SELECT url FROM downloads WHERE id = 'backup-row'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(download_url, "https://example.test/media");
    let max_concurrent: String = backup
        .query_row(
            "SELECT value FROM app_settings WHERE key = 'max_concurrent_downloads'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(max_concurrent, "7");

    drop(backup);
    drop(store);
    std::fs::remove_dir_all(temp_dir).unwrap();
}

#[tokio::test]
async fn backup_rejects_live_database_and_preserves_existing_destination() {
    let temp_dir = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let db_path = temp_dir.join("state.sqlite3");
    let existing_path = temp_dir.join("already-here.sqlite3");
    let store = Store::open(db_path.clone()).unwrap();
    store.set_max_concurrent_downloads(5, 12).await.unwrap();

    assert!(store.export_backup(db_path.clone()).await.is_err());

    std::fs::write(&existing_path, b"keep this file").unwrap();
    assert!(store.export_backup(existing_path.clone()).await.is_err());
    assert_eq!(std::fs::read(&existing_path).unwrap(), b"keep this file");

    drop(store);
    std::fs::remove_dir_all(temp_dir).unwrap();
}

#[tokio::test]
async fn restore_stages_then_applies_on_startup_and_keeps_rollback_snapshot() {
    let temp_dir = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let active_path = temp_dir.join("active.sqlite3");
    let source_path = temp_dir.join("source.sqlite3");
    let restore_directory = temp_dir.join("restore");

    let active = Store::open(active_path.clone()).unwrap();
    active.set_max_concurrent_downloads(2, 10).await.unwrap();
    let source = Store::open(source_path.clone()).unwrap();
    source.set_max_concurrent_downloads(7, 11).await.unwrap();
    drop(source);

    let staged = Store::stage_restore(source_path, restore_directory.clone()).await.unwrap();
    assert!(staged.is_file());
    assert_eq!(active.load_max_concurrent_downloads().await.unwrap(), 2);
    drop(active);

    let (restored, notice) =
        Store::open_with_pending_restore(active_path, restore_directory.clone()).unwrap();
    assert_eq!(restored.load_max_concurrent_downloads().await.unwrap(), 7);
    assert!(
        notice.as_deref().is_some_and(|notice| notice.contains("Rollback snapshot retained at"))
    );
    let retained = std::fs::read_dir(&restore_directory)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(retained.iter().any(|name| name.starts_with("applied-")));
    assert!(retained.iter().any(|name| name.starts_with("rollback-")));
    drop(restored);
    std::fs::remove_dir_all(temp_dir).unwrap();
}

#[tokio::test]
async fn restore_rejects_unrelated_sqlite_database_before_staging() {
    let temp_dir = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let source_path = temp_dir.join("unrelated.sqlite3");
    let restore_directory = temp_dir.join("restore");
    Connection::open(&source_path)
        .unwrap()
        .execute_batch("CREATE TABLE unrelated (value TEXT);")
        .unwrap();

    assert!(Store::stage_restore(source_path, restore_directory.clone()).await.is_err());
    assert!(!restore_directory.join("pending.sqlite3").exists());
    std::fs::remove_dir_all(temp_dir).unwrap();
}

#[tokio::test]
async fn cancel_pending_restore_preserves_the_candidate_for_manual_recovery() {
    let temp_dir = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let source_path = temp_dir.join("source.sqlite3");
    let restore_directory = temp_dir.join("restore");
    let source = Store::open(source_path.clone()).unwrap();
    drop(source);

    Store::stage_restore(source_path, restore_directory.clone()).await.unwrap();
    let canceled = Store::cancel_pending_restore(restore_directory.clone()).await.unwrap().unwrap();
    assert!(!restore_directory.join("pending.sqlite3").exists());
    assert!(canceled.is_file());
    assert!(canceled.file_name().unwrap().to_string_lossy().starts_with("cancelled-"));
    std::fs::remove_dir_all(temp_dir).unwrap();
}

#[tokio::test]
async fn restore_rolls_back_when_candidate_fails_current_store_migration() {
    let temp_dir = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let active_path = temp_dir.join("active.sqlite3");
    let source_path = temp_dir.join("migration-failure.sqlite3");
    let restore_directory = temp_dir.join("restore");
    let active = Store::open(active_path.clone()).unwrap();
    active.set_max_concurrent_downloads(4, 20).await.unwrap();
    drop(active);

    let candidate = Connection::open(&source_path).unwrap();
    candidate
        .execute_batch(
            "CREATE TABLE downloads (
                id TEXT PRIMARY KEY NOT NULL,
                url TEXT NOT NULL,
                title TEXT NOT NULL,
                status TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
             );
             CREATE TABLE app_settings (
                key TEXT PRIMARY KEY NOT NULL,
                value TEXT NOT NULL,
                updated_at INTEGER NOT NULL
             );
             CREATE TABLE playlist_subscriptions (
                id TEXT PRIMARY KEY NOT NULL,
                url TEXT NOT NULL,
                created_at INTEGER NOT NULL
             );
             CREATE TABLE playlist_subscription_entries (
                subscription_id TEXT NOT NULL,
                media_key TEXT NOT NULL,
                available INTEGER NOT NULL,
                first_seen_at INTEGER NOT NULL,
                last_seen_at INTEGER NOT NULL,
                state_updated_at INTEGER NOT NULL,
                state TEXT NOT NULL,
                PRIMARY KEY (subscription_id, media_key)
             );",
        )
        .unwrap();
    drop(candidate);

    Store::stage_restore(source_path, restore_directory.clone()).await.unwrap();
    let (restored, notice) =
        Store::open_with_pending_restore(active_path, restore_directory.clone()).unwrap();
    assert_eq!(restored.load_max_concurrent_downloads().await.unwrap(), 4);
    assert!(
        notice.as_deref().is_some_and(|notice| notice.contains("original database was restored"))
    );
    let retained = std::fs::read_dir(&restore_directory)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(retained.iter().any(|name| name.starts_with("rejected-")));
    assert!(retained.iter().any(|name| name.starts_with("rollback-")));
    drop(restored);
    std::fs::remove_dir_all(temp_dir).unwrap();
}

#[tokio::test]
async fn interrupted_restore_recovers_rollback_before_opening_store() {
    let temp_dir = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let active_path = temp_dir.join("active.sqlite3");
    let source_path = temp_dir.join("source.sqlite3");
    let restore_directory = temp_dir.join("restore");

    let active = Store::open(active_path.clone()).unwrap();
    active.set_max_concurrent_downloads(3, 30).await.unwrap();
    drop(active);
    let source = Store::open(source_path.clone()).unwrap();
    source.set_max_concurrent_downloads(8, 31).await.unwrap();
    drop(source);
    Store::stage_restore(source_path, restore_directory.clone()).await.unwrap();

    let rollback =
        super::super::backup::create_rollback_snapshot(&active_path, &restore_directory).unwrap();
    super::super::backup::write_restore_journal(
        &restore_directory.join("restore-transaction.txt"),
        Some(&rollback),
    )
    .unwrap();
    let pending = restore_directory.join("pending.sqlite3");
    let applied = super::super::backup::apply_candidate_database(&active_path, &pending).unwrap();
    drop(applied);

    let (recovered, notice) =
        Store::open_with_pending_restore(active_path, restore_directory.clone()).unwrap();
    assert_eq!(recovered.load_max_concurrent_downloads().await.unwrap(), 3);
    assert!(
        notice
            .as_deref()
            .is_some_and(|notice| notice.contains("interrupted database restore was rolled back"))
    );
    let retained = std::fs::read_dir(&restore_directory)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(retained.iter().any(|name| name.starts_with("recovered-")));
    assert!(retained.iter().any(|name| name.starts_with("rollback-")));
    drop(recovered);
    std::fs::remove_dir_all(temp_dir).unwrap();
}

#[tokio::test]
async fn confirmed_restore_recovers_rollback_before_opening_missing_database() {
    let temp_dir = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let active_path = temp_dir.join("active.sqlite3");
    let source_path = temp_dir.join("source.sqlite3");
    let restore_directory = temp_dir.join("restore");

    let active = Store::open(active_path.clone()).unwrap();
    active.set_max_concurrent_downloads(3, 40).await.unwrap();
    drop(active);
    let source = Store::open(source_path.clone()).unwrap();
    source.set_max_concurrent_downloads(8, 41).await.unwrap();
    drop(source);
    Store::stage_restore(source_path, restore_directory.clone()).await.unwrap();

    let rollback =
        super::super::backup::create_rollback_snapshot(&active_path, &restore_directory).unwrap();
    let journal = restore_directory.join("restore-transaction.txt");
    super::super::backup::write_restore_journal(&journal, Some(&rollback)).unwrap();
    let pending = restore_directory.join("pending.sqlite3");
    let applied = super::super::backup::apply_candidate_database(&active_path, &pending).unwrap();
    drop(applied);
    super::super::backup::write_restore_confirmation(
        &restore_directory.join("restore-confirmed"),
        &restore_directory,
        Some(&rollback),
    )
    .unwrap();
    std::fs::remove_file(&active_path).unwrap();

    let (recovered, notice) =
        Store::open_with_pending_restore(active_path.clone(), restore_directory.clone()).unwrap();
    assert!(active_path.is_file());
    assert_eq!(recovered.load_max_concurrent_downloads().await.unwrap(), 3);
    assert!(
        notice.as_deref().is_some_and(|notice| notice.contains("original database was recovered"))
    );
    drop(recovered);
    std::fs::remove_dir_all(temp_dir).unwrap();
}

#[tokio::test]
async fn backup_does_not_create_a_missing_source_database() {
    let temp_dir = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let db_path = temp_dir.join("missing.sqlite3");
    let backup_path = temp_dir.join("export.sqlite3");
    let store = Store { path: db_path.clone() };

    assert!(store.export_backup(backup_path.clone()).await.is_err());
    assert!(!db_path.exists());
    assert!(!backup_path.exists());
    assert_eq!(std::fs::read_dir(&temp_dir).unwrap().count(), 0);

    std::fs::remove_dir_all(temp_dir).unwrap();
}
