use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anychat_core::RunEvent;
use sqlx::{
    migrate::{MigrateError, Migrator},
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
    Pool, Row, Sqlite, SqliteConnection, Transaction,
};
use tokio::sync::{broadcast, Mutex, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod assistants;
mod backup;
mod chat;
mod history;
mod migrations;
mod provider_transport;
mod providers;
mod runs;
mod search;
mod workspace;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

const DATABASE_FILE_NAME: &str = "anychat.sqlite3";
const BUILTIN_ASSISTANT_NAME: &str = "通用助手";
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RUN_TEXT_BYTES: usize = 256 * 1024;
const MAX_ACTIVE_RUNS: i64 = 3;
const RUN_EVENT_CAPACITY: usize = 64;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct WorkspaceInfo {
    pub id: Uuid,
    pub epoch: Uuid,
    pub data_version: i64,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct WorkspaceSettings {
    pub remote_enabled: bool,
    pub default_model_id: Option<Uuid>,
    pub theme: String,
    pub send_shortcut: String,
    pub version: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct WorkspaceSnapshot {
    pub info: WorkspaceInfo,
    pub settings: WorkspaceSettings,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RunSnapshotRecord {
    pub run_id: Uuid,
    pub state: String,
    pub revision: i64,
    pub body: Option<String>,
    pub chunks: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum InfrastructureError {
    #[error("cannot create workspace directory {path}: {source}")]
    CreateWorkspaceDirectory {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("SQLite workspace initialization failed: {0}")]
    Sqlite(#[from] sqlx::Error),
    #[error("SQLite migration failed: {0}")]
    Migration(#[from] MigrateError),
    #[error("workspace {workspace} uses SQLite schema v{found}. This application supports up to v{supported}. Open the workspace with a newer AnyChat release")]
    NewerWorkspaceSchema {
        workspace: PathBuf,
        found: i64,
        supported: i64,
    },
    #[error("workspace {0} has missing or inconsistent SQLite migration history")]
    InvalidMigrationHistory(PathBuf),
    #[error("could not create an upgrade backup in {directory}: {reason}")]
    MigrationBackup { directory: PathBuf, reason: String },
    #[error("workspace upgrade failed: {source}\nPre-upgrade database: {backup}")]
    UpgradeFailed {
        backup: PathBuf,
        #[source]
        source: Box<InfrastructureError>,
    },
    #[error("SQLite does not provide a required capability: {0}")]
    MissingCapability(String),
    #[error("SQLite workspace has a foreign-key violation in table {table} at row {rowid:?}")]
    ForeignKeyViolation { table: String, rowid: Option<i64> },
    #[error("workspace record is invalid: {0}")]
    InvalidWorkspaceRecord(String),
    #[error("workspace record contains an invalid UUID")]
    InvalidUuid(#[from] uuid::Error),
    #[error("system clock is before the Unix epoch")]
    InvalidSystemClock,
    #[error("provider HTTP client initialization failed: {0}")]
    ProviderTransport(String),
}

#[derive(Debug, Clone)]
pub struct Infrastructure {
    workspace_root: PathBuf,
    database_path: PathBuf,
    pool: Pool<Sqlite>,
    write_gate: Arc<Mutex<()>>,
    workspace_info: Arc<RwLock<WorkspaceInfo>>,
    backups: Arc<backup::BackupState>,
    run_events: Arc<StdMutex<HashMap<Uuid, broadcast::Sender<RunEvent>>>>,
    run_cancellations: Arc<StdMutex<HashMap<Uuid, RunCancellation>>>,
    run_output: Arc<StdMutex<HashMap<Uuid, runs::ActiveOutput>>>,
    provider_http: reqwest::Client,
    credential_cache: Arc<StdMutex<HashMap<Uuid, String>>>,
    page_key: Uuid,
}

#[derive(Debug, Clone)]
struct RunCancellation {
    token: CancellationToken,
    stopped_by_user: Arc<std::sync::atomic::AtomicBool>,
    provider_changed: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Debug)]
pub struct WriteTransaction {
    transaction: Option<Transaction<'static, Sqlite>>,
    _write_guard: OwnedMutexGuard<()>,
}

impl Infrastructure {
    pub async fn open(workspace_root: &Path) -> Result<Self, InfrastructureError> {
        fs::create_dir_all(workspace_root).map_err(|source| {
            InfrastructureError::CreateWorkspaceDirectory {
                path: workspace_root.to_path_buf(),
                source,
            }
        })?;
        let workspace_root = fs::canonicalize(workspace_root).map_err(|source| {
            InfrastructureError::CreateWorkspaceDirectory {
                path: workspace_root.to_path_buf(),
                source,
            }
        })?;
        let database_path = workspace_root.join(DATABASE_FILE_NAME);
        let options = SqliteConnectOptions::new()
            .filename(&database_path)
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full)
            .busy_timeout(BUSY_TIMEOUT);
        let pool = SqlitePoolOptions::new()
            .min_connections(1)
            .max_connections(5)
            .acquire_timeout(BUSY_TIMEOUT)
            .after_connect(|connection, _| {
                Box::pin(async move {
                    sqlx::query("PRAGMA synchronous = FULL")
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect_with(options)
            .await?;

        validate_sqlite_capabilities(&pool).await?;
        migrations::run(&pool, &workspace_root, &MIGRATOR).await?;
        validate_foreign_keys(&pool).await?;
        let workspace_info = initialize_workspace(&pool).await?;
        let provider_http = provider_transport::provider_http_client_builder()
            .build()
            .map_err(|error| InfrastructureError::ProviderTransport(error.to_string()))?;

        let infrastructure = Self {
            workspace_root,
            database_path,
            pool,
            write_gate: Arc::new(Mutex::new(())),
            workspace_info: Arc::new(RwLock::new(workspace_info)),
            backups: Arc::new(backup::BackupState::default()),
            run_events: Arc::new(StdMutex::new(HashMap::new())),
            run_cancellations: Arc::new(StdMutex::new(HashMap::new())),
            run_output: Arc::new(StdMutex::new(HashMap::new())),
            provider_http,
            credential_cache: Arc::new(StdMutex::new(HashMap::new())),
            page_key: Uuid::new_v4(),
        };
        infrastructure.recover_interrupted_runs().await?;
        infrastructure.initialize_search_projection().await?;
        infrastructure.clean_startup_credential_queue().await;
        Ok(infrastructure)
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn database_path(&self) -> &Path {
        &self.database_path
    }

    pub fn workspace_info(&self) -> WorkspaceInfo {
        self.workspace_info
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn pool(&self) -> &Pool<Sqlite> {
        &self.pool
    }

    pub async fn begin_write(&self) -> Result<WriteTransaction, sqlx::Error> {
        let write_guard = self.write_gate.clone().lock_owned().await;
        let transaction = self.pool.begin().await?;
        Ok(WriteTransaction {
            transaction: Some(transaction),
            _write_guard: write_guard,
        })
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }

    pub async fn snapshot(&self) -> Result<WorkspaceSnapshot, InfrastructureError> {
        let mut transaction = self.pool.begin().await?;
        let row = sqlx::query_as::<_, (String, String, i64, i64)>(
            "SELECT id, epoch, data_version, created_at FROM workspaces WHERE singleton = 1",
        )
        .fetch_one(&mut *transaction)
        .await?;
        let settings = sqlx::query_as::<_, (i64, Option<String>, String, String, i64, i64)>(
            "SELECT s.remote_enabled, a.model_id, s.theme, s.send_shortcut, s.version, s.updated_at FROM settings s JOIN assistants a ON a.workspace_id = s.workspace_id AND a.is_default = 1 WHERE s.workspace_id = ?",
        )
        .bind(&row.0)
        .fetch_one(&mut *transaction)
        .await?;
        transaction.commit().await?;

        Ok(WorkspaceSnapshot {
            info: WorkspaceInfo {
                id: Uuid::parse_str(&row.0)?,
                epoch: Uuid::parse_str(&row.1)?,
                data_version: row.2,
            },
            settings: WorkspaceSettings {
                remote_enabled: settings.0 != 0,
                default_model_id: settings.1.map(|id| Uuid::parse_str(&id)).transpose()?,
                theme: settings.2,
                send_shortcut: settings.3,
                version: settings.4,
                updated_at: settings.5,
            },
        })
    }

    pub async fn read_run_snapshot(
        &self,
        run_id: Uuid,
    ) -> Result<Option<RunSnapshotRecord>, InfrastructureError> {
        let mut transaction = self.pool.begin().await?;
        let record = sqlx::query_as::<_, (String, String, i64, Option<String>)>(
            "SELECT id, state, revision, body FROM runs WHERE id = ?",
        )
        .bind(run_id.to_string())
        .fetch_optional(&mut *transaction)
        .await?;
        let Some((id, state, revision, body)) = record else {
            transaction.commit().await?;
            return Ok(None);
        };
        let chunks = sqlx::query_scalar::<_, String>(
            "SELECT text_delta FROM run_chunks WHERE run_id = ? ORDER BY revision",
        )
        .bind(&id)
        .fetch_all(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(Some(RunSnapshotRecord {
            run_id: Uuid::parse_str(&id)?,
            state,
            revision,
            body,
            chunks,
        }))
    }
}

impl WriteTransaction {
    pub fn connection(&mut self) -> &mut SqliteConnection {
        self.transaction
            .as_mut()
            .expect("a write transaction remains present before completion")
    }

    pub async fn commit(mut self) -> Result<(), sqlx::Error> {
        self.transaction
            .take()
            .expect("a write transaction can only be completed once")
            .commit()
            .await
    }

    pub async fn rollback(mut self) -> Result<(), sqlx::Error> {
        self.transaction
            .take()
            .expect("a write transaction can only be completed once")
            .rollback()
            .await
    }
}

async fn validate_foreign_keys(pool: &Pool<Sqlite>) -> Result<(), InfrastructureError> {
    let mut connection = pool.acquire().await?;
    check_foreign_keys(&mut connection).await
}

async fn check_foreign_keys(connection: &mut SqliteConnection) -> Result<(), InfrastructureError> {
    let violation = sqlx::query("PRAGMA foreign_key_check")
        .fetch_optional(connection)
        .await?;
    if let Some(violation) = violation {
        return Err(InfrastructureError::ForeignKeyViolation {
            table: violation.try_get("table")?,
            rowid: violation.try_get("rowid")?,
        });
    }
    Ok(())
}

async fn validate_sqlite_capabilities(pool: &Pool<Sqlite>) -> Result<(), InfrastructureError> {
    let mut connection = pool.acquire().await?;
    let version = sqlx::query_scalar::<_, String>("SELECT sqlite_version()")
        .fetch_one(&mut *connection)
        .await?;
    let json_valid = sqlx::query_scalar::<_, i64>("SELECT json_valid('{}')")
        .fetch_one(&mut *connection)
        .await?;
    if json_valid != 1 {
        return Err(InfrastructureError::MissingCapability(
            "SQLite JSON functions".into(),
        ));
    }

    sqlx::query("CREATE VIRTUAL TABLE temp.anychat_fts5_probe USING fts5(content)")
        .execute(&mut *connection)
        .await
        .map_err(|error| {
            InfrastructureError::MissingCapability(format!("SQLite FTS5 ({error})"))
        })?;
    sqlx::query("DROP TABLE temp.anychat_fts5_probe")
        .execute(&mut *connection)
        .await?;
    sqlx::query(
        "CREATE VIRTUAL TABLE temp.anychat_trigram_probe USING fts5(content, tokenize='trigram')",
    )
    .execute(&mut *connection)
    .await
    .map_err(|error| {
        InfrastructureError::MissingCapability(format!("SQLite FTS5 trigram tokenizer ({error})"))
    })?;
    sqlx::query("DROP TABLE temp.anychat_trigram_probe")
        .execute(&mut *connection)
        .await?;

    if compare_sqlite_version(&version, (3, 37, 0)) == std::cmp::Ordering::Less {
        return Err(InfrastructureError::MissingCapability(format!(
            "SQLite 3.37 or newer for STRICT tables (found {version})"
        )));
    }
    Ok(())
}

async fn initialize_workspace(pool: &Pool<Sqlite>) -> Result<WorkspaceInfo, InfrastructureError> {
    let mut transaction = pool.begin().await?;
    let existing = sqlx::query_as::<_, (String, String, i64)>(
        "SELECT id, epoch, data_version FROM workspaces WHERE singleton = 1",
    )
    .fetch_optional(&mut *transaction)
    .await?;
    let info = if let Some((id, epoch, data_version)) = existing {
        let id = Uuid::parse_str(&id)?;
        sqlx::query("UPDATE assistant_presets SET builtin = 1 WHERE id = ? AND workspace_id = ? AND NOT EXISTS (SELECT 1 FROM assistant_presets WHERE workspace_id = ? AND builtin = 1)")
            .bind(chat::builtin_preset_id(id).to_string())
            .bind(id.to_string())
            .bind(id.to_string())
            .execute(&mut *transaction)
            .await?;
        WorkspaceInfo {
            id,
            epoch: Uuid::parse_str(&epoch)?,
            data_version,
        }
    } else {
        let now = unix_time_millis()?;
        let id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO workspaces (id, epoch, data_version, created_at) VALUES (?, ?, 1, ?)",
        )
        .bind(id.to_string())
        .bind(epoch.to_string())
        .bind(now)
        .execute(&mut *transaction)
        .await?;
        sqlx::query("INSERT INTO settings (workspace_id, updated_at) VALUES (?, ?)")
            .bind(id.to_string())
            .bind(now)
            .execute(&mut *transaction)
            .await?;
        sqlx::query("INSERT INTO assistants (id, workspace_id, name, name_key, is_default, created_at, updated_at) VALUES (?, ?, ?, ?, 1, ?, ?)")
            .bind(id.to_string()).bind(id.to_string())
            .bind("默认助手").bind("默认助手").bind(now).bind(now)
            .execute(&mut *transaction).await?;
        let preset_id = chat::builtin_preset_id(id);
        sqlx::query(
            "INSERT INTO assistant_presets (id, workspace_id, name, system_prompt, params_json, version, created_at, updated_at, builtin) VALUES (?, ?, ?, '', '{}', 1, ?, ?, 1)",
        )
        .bind(preset_id.to_string())
        .bind(id.to_string())
        .bind(BUILTIN_ASSISTANT_NAME)
        .bind(now)
        .bind(now)
        .execute(&mut *transaction)
        .await?;
        WorkspaceInfo {
            id,
            epoch,
            data_version: 1,
        }
    };
    transaction.commit().await?;
    Ok(info)
}

fn unix_time_millis() -> Result<i64, InfrastructureError> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| InfrastructureError::InvalidSystemClock)?;
    i64::try_from(duration.as_millis())
        .map_err(|_| InfrastructureError::InvalidWorkspaceRecord("timestamp exceeds i64".into()))
}

fn compare_sqlite_version(version: &str, minimum: (u32, u32, u32)) -> std::cmp::Ordering {
    let mut parts = version
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let found = (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    );
    found.cmp(&minimum)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn new_workspace_runs_migrations_and_seeds_defaults() {
        let temporary = tempfile::tempdir().unwrap();
        let infrastructure = Infrastructure::open(&temporary.path().join("workspace"))
            .await
            .unwrap();

        assert_eq!(
            infrastructure.database_path().file_name().unwrap(),
            DATABASE_FILE_NAME
        );
        assert!(infrastructure.database_path().is_file());
        let snapshot = infrastructure.snapshot().await.unwrap();
        assert_eq!(snapshot.info, infrastructure.workspace_info());
        assert_eq!(snapshot.info.data_version, 1);
        assert!(!snapshot.settings.remote_enabled);
        assert_eq!(snapshot.settings.theme, "system");
        assert_eq!(snapshot.settings.send_shortcut, "enter");
        let migration_version = sqlx::query_scalar::<_, i64>(
            "SELECT max(version) FROM _sqlx_migrations WHERE success = 1",
        )
        .fetch_one(infrastructure.pool())
        .await
        .unwrap();
        assert_eq!(migration_version, 5);

        let preset_count = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM assistant_presets WHERE workspace_id = ? AND name = ?",
        )
        .bind(snapshot.info.id.to_string())
        .bind(BUILTIN_ASSISTANT_NAME)
        .fetch_one(infrastructure.pool())
        .await
        .unwrap();
        assert_eq!(preset_count, 1);
    }

    #[tokio::test]
    async fn reopening_a_workspace_preserves_identity_and_does_not_duplicate_seed_data() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("workspace");
        let first = Infrastructure::open(&root).await.unwrap();
        let first_snapshot = first.snapshot().await.unwrap();
        let database_path = first.database_path().to_path_buf();
        first.pool.close().await;

        let second = Infrastructure::open(&root).await.unwrap();
        let second_snapshot = second.snapshot().await.unwrap();
        assert_eq!(first_snapshot.info, second_snapshot.info);
        assert_eq!(database_path, second.database_path());
        let preset_count = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM assistant_presets WHERE workspace_id = ? AND name = ?",
        )
        .bind(second_snapshot.info.id.to_string())
        .bind(BUILTIN_ASSISTANT_NAME)
        .fetch_one(second.pool())
        .await
        .unwrap();
        assert_eq!(preset_count, 1);
    }

    #[tokio::test]
    async fn every_connection_enables_foreign_keys_and_full_synchronous_wal() {
        let temporary = tempfile::tempdir().unwrap();
        let infrastructure = Infrastructure::open(&temporary.path().join("workspace"))
            .await
            .unwrap();
        let mut connections = Vec::new();
        for _ in 0..5 {
            connections.push(infrastructure.pool.acquire().await.unwrap());
        }
        for connection in &mut connections {
            let foreign_keys = sqlx::query_scalar::<_, i64>("PRAGMA foreign_keys")
                .fetch_one(&mut **connection)
                .await
                .unwrap();
            let synchronous = sqlx::query_scalar::<_, i64>("PRAGMA synchronous")
                .fetch_one(&mut **connection)
                .await
                .unwrap();
            assert_eq!(foreign_keys, 1);
            assert_eq!(synchronous, 2);
        }
        let journal_mode = sqlx::query_scalar::<_, String>("PRAGMA journal_mode")
            .fetch_one(&mut **connections.first_mut().unwrap())
            .await
            .unwrap();
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    }

    #[tokio::test]
    async fn schema_features_include_strict_json_foreign_keys_and_trigram_fts() {
        let temporary = tempfile::tempdir().unwrap();
        let infrastructure = Infrastructure::open(&temporary.path().join("workspace"))
            .await
            .unwrap();
        let strict = sqlx::query_scalar::<_, i64>(
            "SELECT strict FROM pragma_table_list WHERE name = 'workspaces'",
        )
        .fetch_one(infrastructure.pool())
        .await
        .unwrap();
        assert_eq!(strict, 1);
        let fts_objects = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM sqlite_master WHERE name IN ('search_fts', 'search_documents_insert', 'search_documents_delete', 'search_documents_update')",
        )
        .fetch_one(infrastructure.pool())
        .await
        .unwrap();
        assert_eq!(fts_objects, 4);
        let json_valid = sqlx::query_scalar::<_, i64>("SELECT json_valid('{\"ok\":true}')")
            .fetch_one(infrastructure.pool())
            .await
            .unwrap();
        assert_eq!(json_valid, 1);

        let conversation_id = Uuid::new_v4();
        let now = unix_time_millis().unwrap();
        let mut transaction = infrastructure.begin_write().await.unwrap();
        sqlx::query("INSERT INTO conversations (id, workspace_id, assistant_id, title, created_at, updated_at, last_activity_at) VALUES (?1, ?2, ?2, 'Search fixture', ?3, ?4, ?5)")
            .bind(conversation_id.to_string())
            .bind(infrastructure.workspace_info().id.to_string())
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(transaction.connection())
            .await
            .unwrap();
        sqlx::query("INSERT INTO search_documents (conversation_id, kind, normalized_text, activity_at) VALUES (?, 'title', 'a unique searchable phrase', ?)")
            .bind(conversation_id.to_string())
            .bind(now)
            .execute(transaction.connection())
            .await
            .unwrap();
        transaction.commit().await.unwrap();

        let indexed = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM search_fts WHERE search_fts MATCH 'searchable'",
        )
        .fetch_one(infrastructure.pool())
        .await
        .unwrap();
        assert_eq!(indexed, 1);
        sqlx::query("UPDATE search_documents SET normalized_text = 'a replacement indexed phrase' WHERE conversation_id = ? AND kind = 'title'")
            .bind(conversation_id.to_string())
            .execute(infrastructure.pool())
            .await
            .unwrap();
        let old_term_count = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM search_fts WHERE search_fts MATCH 'searchable'",
        )
        .fetch_one(infrastructure.pool())
        .await
        .unwrap();
        let new_term_count = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM search_fts WHERE search_fts MATCH 'replacement'",
        )
        .fetch_one(infrastructure.pool())
        .await
        .unwrap();
        assert_eq!(old_term_count, 0);
        assert_eq!(new_term_count, 1);
    }

    #[tokio::test]
    async fn write_transactions_are_serialized_and_rollback_without_partial_data() {
        let temporary = tempfile::tempdir().unwrap();
        let infrastructure = Infrastructure::open(&temporary.path().join("workspace"))
            .await
            .unwrap();
        let first = infrastructure.begin_write().await.unwrap();
        let second_open =
            tokio::time::timeout(Duration::from_millis(50), infrastructure.begin_write()).await;
        assert!(second_open.is_err());
        first.rollback().await.unwrap();

        let invalid_write = infrastructure.begin_write().await.unwrap();
        drop(invalid_write);
        let version =
            sqlx::query_scalar::<_, i64>("SELECT data_version FROM workspaces WHERE singleton = 1")
                .fetch_one(infrastructure.pool())
                .await
                .unwrap();
        assert_eq!(version, 1);
    }

    #[tokio::test]
    async fn migration_failure_rolls_back_ddl_and_preserves_the_source_file() {
        let temporary = tempfile::tempdir().unwrap();
        let database_path = temporary.path().join("broken.sqlite3");
        let options = SqliteConnectOptions::new()
            .filename(&database_path)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        let migration_directory = temporary.path().join("migrations");
        fs::create_dir_all(&migration_directory).unwrap();
        fs::write(
            migration_directory.join("0001_create_probe.sql"),
            "CREATE TABLE migration_probe (id INTEGER PRIMARY KEY); THIS IS INVALID;",
        )
        .unwrap();
        let migrator = Migrator::new(migration_directory.as_path()).await.unwrap();

        assert!(migrator.run(&pool).await.is_err());
        let user_tables = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'migration_probe'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(user_tables, 0);
        assert!(database_path.is_file());
    }

    #[tokio::test]
    async fn run_snapshot_reads_body_and_chunks_from_a_single_database_snapshot() {
        let temporary = tempfile::tempdir().unwrap();
        let infrastructure = Infrastructure::open(&temporary.path().join("workspace"))
            .await
            .unwrap();
        let run_id = Uuid::new_v4();
        let conversation_id = Uuid::new_v4();
        let turn_id = Uuid::new_v4();
        let now = unix_time_millis().unwrap();
        let mut transaction = infrastructure.begin_write().await.unwrap();
        sqlx::query("INSERT INTO conversations (id, workspace_id, assistant_id, title, created_at, updated_at, last_activity_at) VALUES (?1, ?2, ?2, 'Snapshot test', ?3, ?4, ?5)")
            .bind(conversation_id.to_string())
            .bind(infrastructure.workspace_info().id.to_string())
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(transaction.connection())
            .await
            .unwrap();
        sqlx::query("INSERT INTO turns (id, conversation_id, turn_no, user_text, created_at) VALUES (?, ?, 1, 'hello', ?)")
            .bind(turn_id.to_string())
            .bind(conversation_id.to_string())
            .bind(now)
            .execute(transaction.connection())
            .await
            .unwrap();
        sqlx::query("INSERT INTO runs (id, conversation_id, turn_id, attempt_no, client_request_id, request_kind, request_digest, state, revision, body, prepared_call_json, system_prompt, input_plan_json, created_at, updated_at, finished_at) VALUES (?, ?, ?, 1, ?, 'send', ?, 'interrupted', 3, 'final body', '{}', '', '{}', ?, ?, ?)")
            .bind(run_id.to_string())
            .bind(conversation_id.to_string())
            .bind(turn_id.to_string())
            .bind(Uuid::new_v4().to_string())
            .bind("0".repeat(64))
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(transaction.connection())
            .await
            .unwrap();
        sqlx::query("INSERT INTO run_chunks (run_id, revision, text_delta, created_at) VALUES (?, 1, 'first ', ?), (?, 3, 'chunk', ?)")
            .bind(run_id.to_string())
            .bind(now)
            .bind(run_id.to_string())
            .bind(now)
            .execute(transaction.connection())
            .await
            .unwrap();
        transaction.commit().await.unwrap();

        let snapshot = infrastructure
            .read_run_snapshot(run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.state, "interrupted");
        assert_eq!(snapshot.revision, 3);
        assert_eq!(snapshot.body.as_deref(), Some("final body"));
        assert_eq!(snapshot.chunks, ["first ", "chunk"]);

        let mut read_transaction = infrastructure.pool().begin().await.unwrap();
        let visible_revision =
            sqlx::query_scalar::<_, i64>("SELECT revision FROM runs WHERE id = ?")
                .bind(run_id.to_string())
                .fetch_one(&mut *read_transaction)
                .await
                .unwrap();
        let mut write_transaction = infrastructure.begin_write().await.unwrap();
        sqlx::query("UPDATE runs SET revision = 4 WHERE id = ?")
            .bind(run_id.to_string())
            .execute(write_transaction.connection())
            .await
            .unwrap();
        sqlx::query("INSERT INTO run_chunks (run_id, revision, text_delta, created_at) VALUES (?, 4, 'later', ?)")
            .bind(run_id.to_string())
            .bind(now)
            .execute(write_transaction.connection())
            .await
            .unwrap();
        write_transaction.commit().await.unwrap();

        let stable_revision =
            sqlx::query_scalar::<_, i64>("SELECT revision FROM runs WHERE id = ?")
                .bind(run_id.to_string())
                .fetch_one(&mut *read_transaction)
                .await
                .unwrap();
        let stable_chunks = sqlx::query_scalar::<_, String>(
            "SELECT text_delta FROM run_chunks WHERE run_id = ? ORDER BY revision",
        )
        .bind(run_id.to_string())
        .fetch_all(&mut *read_transaction)
        .await
        .unwrap();
        read_transaction.commit().await.unwrap();
        assert_eq!(visible_revision, 3);
        assert_eq!(stable_revision, 3);
        assert_eq!(stable_chunks, ["first ", "chunk"]);

        let fresh_snapshot = infrastructure
            .read_run_snapshot(run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fresh_snapshot.revision, 4);
        assert_eq!(fresh_snapshot.chunks, ["first ", "chunk", "later"]);
        assert!(infrastructure
            .read_run_snapshot(Uuid::new_v4())
            .await
            .unwrap()
            .is_none());
    }
}
