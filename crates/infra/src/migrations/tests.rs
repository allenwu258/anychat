use sqlx::sqlite::SqlitePoolOptions;

use super::*;
use crate::{Infrastructure, DATABASE_FILE_NAME, MIGRATOR};

#[tokio::test]
async fn an_old_workspace_upgrades_and_its_backup_keeps_committed_wal_data() {
    let workspace = tempfile::tempdir().unwrap();
    let database = workspace.path().join(DATABASE_FILE_NAME);
    let mut legacy = sqlx::SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(&database)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal),
    )
    .await
    .unwrap();
    legacy.ensure_migrations_table().await.unwrap();
    for mut migration in MIGRATOR.iter().take(2).cloned() {
        migration.checksum =
            Cow::Owned(Sha384::digest(migration.sql.replace('\n', "\r\n").as_bytes()).to_vec());
        legacy.apply(&migration).await.unwrap();
    }
    let id = Uuid::new_v4();
    let preset = crate::chat::builtin_preset_id(id);
    sqlx::query("INSERT INTO workspaces(id, epoch, created_at) VALUES (?, ?, 0)")
        .bind(id.to_string())
        .bind(Uuid::new_v4().to_string())
        .execute(&mut legacy)
        .await
        .unwrap();
    sqlx::query("INSERT INTO settings(workspace_id, updated_at) VALUES (?, 0)")
        .bind(id.to_string())
        .execute(&mut legacy)
        .await
        .unwrap();
    sqlx::query("INSERT INTO assistant_presets(id, workspace_id, name, created_at, updated_at) VALUES (?, ?, '通用助手', 0, 0)")
        .bind(preset.to_string()).bind(id.to_string()).execute(&mut legacy).await.unwrap();
    let conversation = Uuid::new_v4();
    sqlx::query("INSERT INTO conversations(id, workspace_id, preset_id, title, created_at, updated_at, last_activity_at) VALUES (?, ?, ?, 'Legacy', 0, 0, 0)")
        .bind(conversation.to_string()).bind(id.to_string()).bind(preset.to_string()).execute(&mut legacy).await.unwrap();
    sqlx::query("INSERT INTO drafts VALUES (?, 'data in WAL', 1, 0)")
        .bind(conversation.to_string())
        .execute(&mut legacy)
        .await
        .unwrap();
    assert!(
        workspace
            .path()
            .join("anychat.sqlite3-wal")
            .metadata()
            .unwrap()
            .len()
            > 0
    );

    let service = Infrastructure::open(workspace.path()).await.unwrap();
    assert_eq!(service.workspace_info().id, id);
    let builtin: bool = sqlx::query_scalar("SELECT builtin FROM assistant_presets WHERE id = ?")
        .bind(preset.to_string())
        .fetch_one(service.pool())
        .await
        .unwrap();
    assert!(builtin);

    let copies: Vec<_> = fs::read_dir(workspace.path().join("migration-backups"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(copies.len(), 1);
    assert!(copies[0]
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("before-v2-"));
    let mut copy = sqlx::SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(&copies[0])
            .read_only(true),
    )
    .await
    .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT max(version) FROM _sqlx_migrations")
            .fetch_one(&mut copy)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT body FROM drafts")
            .fetch_one(&mut copy)
            .await
            .unwrap(),
        "data in WAL"
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("PRAGMA journal_mode")
            .fetch_one(&mut copy)
            .await
            .unwrap(),
        "delete"
    );
    copy.close().await.unwrap();
    legacy.close().await.unwrap();
    service.close().await;
    let reopened = Infrastructure::open(workspace.path()).await.unwrap();
    assert_eq!(
        fs::read_dir(workspace.path().join("migration-backups"))
            .unwrap()
            .count(),
        1
    );
    reopened.close().await;
}

#[tokio::test]
async fn a_failed_upgrade_leaves_the_entire_old_schema_and_a_recovery_copy() {
    let workspace = tempfile::tempdir().unwrap();
    let path = tempfile::tempdir().unwrap();
    fs::write(
        path.path().join("0001_original.sql"),
        "CREATE TABLE notes(body TEXT); INSERT INTO notes VALUES ('original');",
    )
    .unwrap();
    let options = SqliteConnectOptions::new()
        .filename(workspace.path().join(DATABASE_FILE_NAME))
        .create_if_missing(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap();
    let original = Migrator::new(path.path()).await.unwrap();
    run(&pool, workspace.path(), &original).await.unwrap();
    assert!(!workspace.path().join("migration-backups").exists());

    fs::write(
        path.path().join("0002_prepare.sql"),
        "ALTER TABLE notes ADD COLUMN changed INTEGER;",
    )
    .unwrap();
    fs::write(
        path.path().join("0003_fail.sql"),
        "INSERT INTO missing_table VALUES ('failure');",
    )
    .unwrap();
    let upgrade = Migrator::new(path.path()).await.unwrap();
    let fault = workspace.path().join("migration-backups");
    fs::write(&fault, "location unavailable").unwrap();
    assert!(matches!(
        run(&pool, workspace.path(), &upgrade).await,
        Err(InfrastructureError::MigrationBackup { .. })
    ));
    fs::remove_file(&fault).unwrap();
    let error = run(&pool, workspace.path(), &upgrade).await.unwrap_err();
    let InfrastructureError::UpgradeFailed { backup, .. } = error else {
        panic!("{error}")
    };
    assert!(backup.is_file());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT max(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pragma_table_info('notes')")
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT body FROM notes")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "original"
    );
    original.run(&pool).await.unwrap();
    pool.close().await;
}
