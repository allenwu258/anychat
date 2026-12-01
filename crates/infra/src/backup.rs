mod format;
#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    io::{Seek, SeekFrom},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anychat_core::{
    BackupCounts, BackupDownload, BackupError, BackupService, BackupUpload, RestoreCommit,
    RestorePreview, RestoreResult, RestoreSession, BACKUP_FORMAT_VERSION, BACKUP_MAX_BYTES,
};
use async_trait::async_trait;
use futures_util::TryStreamExt;
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
use tempfile::TempDir;
use tokio::{
    io::{AsyncSeekExt, AsyncWriteExt, BufWriter},
    sync::{mpsc, Mutex},
    time::Instant,
};
use uuid::Uuid;

use crate::{search::rebuild_search_projection, unix_time_millis, Infrastructure, MIGRATOR};
use format::TABLES;

const PREVIEW_LIFETIME: Duration = Duration::from_secs(10 * 60);
const MAX_PENDING_PREVIEWS: usize = 4;

#[derive(Debug, Default)]
pub(crate) struct BackupState {
    export: Mutex<()>,
    upload: Mutex<()>,
    pending: Mutex<HashMap<Uuid, PendingRestore>>,
}

#[derive(Debug)]
struct PendingRestore {
    _directory: TempDir,
    path: PathBuf,
    owner: RestoreSession,
    data_version: u64,
    counts: BackupCounts,
    expires: Instant,
}

#[async_trait]
impl BackupService for Infrastructure {
    async fn export_backup(&self) -> Result<BackupDownload, BackupError> {
        let _export = self
            .backups
            .export
            .try_lock()
            .map_err(|_| BackupError::Busy)?;
        let mut transaction = self.pool.begin().await.map_err(storage)?;
        let mut output = BufWriter::new(temp_file().await?);
        let timestamp = unix_time_millis().map_err(storage)?;
        let prefix = format!("{{\"formatVersion\":{BACKUP_FORMAT_VERSION},\"exportedAt\":{timestamp},\"workspace\":{{");
        let mut length = 0;
        write_backup(&mut output, &mut length, prefix.as_bytes()).await?;
        for (index, table) in TABLES.iter().enumerate() {
            let array = table.name != "settings";
            let header = format!(
                "{}\"{}\":{}",
                if index == 0 { "" } else { "," },
                table.key,
                if array { "[" } else { "" }
            );
            write_backup(&mut output, &mut length, header.as_bytes()).await?;
            let sql = table.export_sql();
            let mut rows = sqlx::query_scalar::<_, String>(&sql).fetch(&mut *transaction);
            let mut first = true;
            while let Some(row) = rows.try_next().await.map_err(storage)? {
                if !first {
                    write_backup(&mut output, &mut length, b",").await?;
                }
                write_backup(&mut output, &mut length, row.as_bytes()).await?;
                first = false;
            }
            if array {
                write_backup(&mut output, &mut length, b"]").await?;
            }
        }
        write_backup(&mut output, &mut length, b"}}\n").await?;
        transaction.commit().await.map_err(storage)?;
        output.flush().await.map_err(storage)?;
        let mut file = output.into_inner();
        file.seek(SeekFrom::Start(0)).await.map_err(storage)?;
        Ok(BackupDownload {
            length,
            reader: Box::pin(file),
        })
    }

    async fn preview_restore(
        &self,
        owner: RestoreSession,
        upload: BackupUpload,
    ) -> Result<RestorePreview, BackupError> {
        let _upload = self
            .backups
            .upload
            .try_lock()
            .map_err(|_| BackupError::Busy)?;
        let file = tokio::time::timeout(Duration::from_secs(120), receive_upload(upload))
            .await
            .map_err(|_| BackupError::Upload)??;
        let directory = tempfile::Builder::new()
            .prefix("anychat-restore-")
            .tempdir()
            .map_err(storage)?;
        let path = directory.path().join("validated.sqlite3");
        let (format_version, counts) =
            prepare_restore(&path, file, self.workspace_info().id).await?;
        let (epoch, data_version) =
            workspace_watermark(&mut *self.pool.acquire().await.map_err(storage)?).await?;
        if owner.epoch != epoch {
            return Err(BackupError::PreviewChanged);
        }
        let restore_id = Uuid::new_v4();
        let expires = Instant::now() + PREVIEW_LIFETIME;
        let expires_at = unix_time_millis().map_err(storage)? + PREVIEW_LIFETIME.as_millis() as i64;
        let mut pending = self.backups.pending.lock().await;
        pending
            .retain(|_, preview| preview.expires > Instant::now() && preview.owner.id != owner.id);
        if pending.len() >= MAX_PENDING_PREVIEWS {
            return Err(BackupError::Busy);
        }
        pending.insert(
            restore_id,
            PendingRestore {
                _directory: directory,
                path,
                owner,
                data_version,
                counts: counts.clone(),
                expires,
            },
        );
        let state = Arc::downgrade(&self.backups);
        tokio::spawn(async move {
            tokio::time::sleep_until(expires).await;
            if let Some(state) = state.upgrade() {
                state.pending.lock().await.remove(&restore_id);
            }
        });
        Ok(RestorePreview {
            restore_id,
            format_version,
            counts,
            workspace_data_version: data_version,
            expires_at,
        })
    }

    async fn commit_restore(
        &self,
        owner: RestoreSession,
        command: RestoreCommit,
    ) -> Result<RestoreResult, BackupError> {
        let mut pending = self.backups.pending.lock().await;
        let preview = pending
            .get(&command.restore_id)
            .ok_or(BackupError::PreviewChanged)?;
        if preview.owner.id != owner.id
            || preview.owner.epoch != owner.epoch
            || preview.data_version != command.expected_workspace_data_version
            || preview.expires <= Instant::now()
        {
            return Err(BackupError::PreviewChanged);
        }
        let preview = pending
            .remove(&command.restore_id)
            .expect("preview checked under lock");
        drop(pending);

        let _write = self.write_gate.lock().await;
        let mut connection = SqliteConnection::connect_with(&self.pool.connect_options())
            .await
            .map_err(storage)?;
        sqlx::query("ATTACH DATABASE ? AS incoming")
            .bind(
                preview
                    .path
                    .to_str()
                    .ok_or_else(|| storage("invalid temporary database path"))?,
            )
            .execute(&mut connection)
            .await
            .map_err(storage)?;
        let result = self.replace_workspace(&mut connection, &preview).await;
        // Close the dedicated connection before deleting the attached file on Windows.
        if let Err(error) = connection.close().await {
            if result.is_err() {
                return Err(storage(error));
            }
        }
        let result = result?;
        self.backups.pending.lock().await.clear();
        let infrastructure = self.clone();
        tokio::spawn(async move {
            infrastructure.clean_orphaned_credentials().await;
        });
        Ok(result)
    }
}

impl Infrastructure {
    async fn replace_workspace(
        &self,
        connection: &mut SqliteConnection,
        preview: &PendingRestore,
    ) -> Result<RestoreResult, BackupError> {
        let mut transaction = connection.begin().await.map_err(storage)?;
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE state IN ('queued', 'running'))",
        )
        .fetch_one(&mut *transaction)
        .await
        .map_err(storage)?;
        if active {
            return Err(BackupError::RunActive);
        }
        let (epoch, data_version) = workspace_watermark(&mut transaction).await?;
        if epoch != preview.owner.epoch
            || data_version != preview.data_version
            || preview.expires <= Instant::now()
        {
            return Err(BackupError::PreviewChanged);
        }
        let workspace = self.workspace_info().id.to_string();
        let now = unix_time_millis().map_err(storage)?;
        sqlx::query("PRAGMA defer_foreign_keys = ON")
            .execute(&mut *transaction)
            .await
            .map_err(storage)?;
        sqlx::query("INSERT OR IGNORE INTO credential_cleanup(slot_id, queued_at) SELECT id, ? FROM credential_slots")
            .bind(now).execute(&mut *transaction).await.map_err(storage)?;
        for statement in [
            "DELETE FROM conversation_creations",
            "DELETE FROM conversations",
            "DELETE FROM assistants",
            "DELETE FROM settings",
            "DELETE FROM assistant_presets",
            "DELETE FROM providers",
        ] {
            sqlx::query(statement)
                .execute(&mut *transaction)
                .await
                .map_err(storage)?;
        }
        for table in TABLES {
            let sql = table.copy_sql();
            let mut query = sqlx::query(&sql);
            if table.scoped {
                query = query.bind(&workspace);
            }
            query.execute(&mut *transaction).await.map_err(storage)?;
        }
        rebuild_search_projection(&mut transaction)
            .await
            .map_err(storage)?;
        check_foreign_keys(&mut transaction)
            .await
            .map_err(storage)?;
        let epoch = Uuid::new_v4();
        let version = data_version
            .checked_add(1)
            .filter(|value| i64::try_from(*value).is_ok())
            .ok_or_else(|| storage("workspace version overflow"))?;
        sqlx::query("UPDATE workspaces SET epoch = ?, data_version = ? WHERE singleton = 1")
            .bind(epoch.to_string())
            .bind(version as i64)
            .execute(&mut *transaction)
            .await
            .map_err(storage)?;
        transaction.commit().await.map_err(storage)?;
        {
            let mut info = self
                .workspace_info
                .write()
                .unwrap_or_else(|error| error.into_inner());
            info.epoch = epoch;
            info.data_version = version as i64;
        }
        self.run_events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        Ok(RestoreResult {
            epoch,
            data_version: version,
            counts: preview.counts.clone(),
        })
    }
}

async fn temp_file() -> Result<tokio::fs::File, BackupError> {
    let file = tokio::task::spawn_blocking(tempfile::tempfile)
        .await
        .map_err(storage)?
        .map_err(storage)?;
    Ok(tokio::fs::File::from_std(file))
}

async fn receive_upload(mut upload: BackupUpload) -> Result<std::fs::File, BackupError> {
    let mut output = BufWriter::new(temp_file().await?);
    let mut length = 0;
    while let Some(chunk) = upload.try_next().await.map_err(|_| BackupError::Upload)? {
        write_backup(&mut output, &mut length, &chunk).await?;
    }
    output.flush().await.map_err(storage)?;
    let mut file = output.into_inner().into_std().await;
    file.seek(SeekFrom::Start(0)).map_err(storage)?;
    Ok(file)
}

async fn write_backup(
    output: &mut BufWriter<tokio::fs::File>,
    length: &mut u64,
    bytes: &[u8],
) -> Result<(), BackupError> {
    *length += bytes.len() as u64;
    if *length > BACKUP_MAX_BYTES {
        return Err(BackupError::TooLarge);
    }
    output.write_all(bytes).await.map_err(storage)
}

async fn prepare_restore(
    path: &std::path::Path,
    file: std::fs::File,
    workspace: Uuid,
) -> Result<(u32, BackupCounts), BackupError> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .foreign_keys(true);
    let mut connection = SqliteConnection::connect_with(&options)
        .await
        .map_err(storage)?;
    let result = import_records(&mut connection, file, workspace).await;
    connection.close().await.map_err(storage)?;
    result
}

async fn import_records(
    connection: &mut SqliteConnection,
    file: std::fs::File,
    workspace: Uuid,
) -> Result<(u32, BackupCounts), BackupError> {
    let (file, format_version) = tokio::task::spawn_blocking(move || {
        let mut file = file;
        let version = format::version(&mut file)?;
        Ok::<_, BackupError>((file, version))
    })
    .await
    .map_err(storage)??;
    let legacy = format_version < 3;
    let legacy_migrator = crate::migrations::legacy_backup_migrator(&MIGRATOR);
    let import_migrator = if legacy { &legacy_migrator } else { &MIGRATOR };
    crate::migrations::apply(connection, import_migrator, !legacy)
        .await
        .map_err(storage)?;
    let tables = format::tables(format_version);
    let mut transaction = connection.begin().await.map_err(storage)?;
    let workspace = workspace.to_string();
    sqlx::query("INSERT INTO workspaces (id, epoch, created_at) VALUES (?, ?, 0)")
        .bind(&workspace)
        .bind(Uuid::new_v4().to_string())
        .execute(&mut *transaction)
        .await
        .map_err(storage)?;
    sqlx::query("PRAGMA defer_foreign_keys = ON")
        .execute(&mut *transaction)
        .await
        .map_err(storage)?;
    let statements: Vec<_> = tables.iter().map(format::Table::import_sql).collect();
    let (sender, mut rows) = mpsc::channel(2);
    let parser = tokio::task::spawn_blocking(move || format::read(file, sender, format_version));
    let mut counts = [0; 10];
    while let Some(format::Record(index, record)) = rows.recv().await {
        let mut query = sqlx::query(&statements[index]).bind(record);
        if tables[index].scoped {
            query = query.bind(&workspace);
        }
        query
            .execute(&mut *transaction)
            .await
            .map_err(import_error)?;
        counts[index] += 1;
    }
    parser.await.map_err(storage)??;
    check_foreign_keys(&mut transaction).await?;
    validate_relationships(&mut transaction, legacy).await?;
    let migrated_root_conversations = if legacy {
        sqlx::query_scalar("SELECT count(*) FROM conversations WHERE folder_id IS NULL")
            .fetch_one(&mut *transaction)
            .await
            .map_err(storage)?
    } else {
        0
    };
    transaction.commit().await.map_err(import_error)?;
    let [_, providers, models, assistant_presets, owners, conversations, drafts, turns, runs, run_context_items] =
        counts;
    if legacy {
        crate::migrations::apply(connection, &MIGRATOR, true)
            .await
            .map_err(|error| BackupError::Invalid(error.to_string()))?;
    }
    Ok((
        format_version,
        BackupCounts {
            providers,
            models,
            assistant_presets,
            assistants: owners + u64::from(legacy),
            migrated_folders: if legacy { owners } else { 0 },
            migrated_root_conversations,
            conversations,
            drafts,
            turns,
            runs,
            run_context_items,
        },
    ))
}

async fn validate_relationships(
    connection: &mut SqliteConnection,
    legacy: bool,
) -> Result<(), BackupError> {
    let ownership = if legacy {
        ("folder cycle", "WITH RECURSIVE tree(id) AS (SELECT id FROM folders WHERE parent_id IS NULL UNION ALL SELECT f.id FROM folders f JOIN tree ON f.parent_id = tree.id) SELECT (SELECT count(*) FROM tree) <> (SELECT count(*) FROM folders)")
    } else {
        (
            "missing default assistant",
            "SELECT count(*) <> 1 FROM assistants WHERE is_default = 1",
        )
    };
    let rules = [
        ownership,
        ("selected answer", "SELECT EXISTS(SELECT 1 FROM turns t LEFT JOIN runs r ON r.id = t.selected_run_id WHERE (r.id IS NOT NULL AND r.state <> 'succeeded') OR (t.selected_run_id IS NULL AND EXISTS(SELECT 1 FROM runs successful WHERE successful.turn_id = t.id AND successful.state = 'succeeded')))"),
        ("conversation turn sequence", "SELECT EXISTS(SELECT 1 FROM conversations c WHERE c.next_turn_no <= (SELECT COALESCE(max(t.turn_no), 0) FROM turns t WHERE t.conversation_id = c.id))"),
        ("context order", "SELECT EXISTS(SELECT 1 FROM run_context_items i JOIN runs target ON target.id = i.run_id JOIN turns current ON current.id = target.turn_id JOIN turns source ON source.id = i.source_turn_id JOIN runs answer ON answer.id = i.source_run_id LEFT JOIN run_context_items previous ON previous.run_id = i.run_id AND previous.position = i.position - 1 LEFT JOIN turns preceding ON preceding.id = previous.source_turn_id WHERE answer.state <> 'succeeded' OR source.turn_no >= current.turn_no OR (i.position > 0 AND (preceding.id IS NULL OR preceding.turn_no >= source.turn_no)))"),
        ("context count", "SELECT EXISTS(SELECT 1 FROM runs r WHERE COALESCE(json_extract(r.input_plan_json, '$.selectedTurns'), 0) <> (SELECT count(*) FROM run_context_items i WHERE i.run_id = r.id))"),
        ("model and provider reference", "SELECT EXISTS(SELECT 1 FROM runs r JOIN models m ON m.id = r.model_id WHERE r.provider_id IS NOT NULL AND r.provider_id <> m.provider_id)"),
    ];
    for (reason, sql) in rules {
        if sqlx::query_scalar::<_, bool>(sql)
            .fetch_one(&mut *connection)
            .await
            .map_err(storage)?
        {
            return Err(BackupError::Invalid(reason.into()));
        }
    }
    Ok(())
}

async fn check_foreign_keys(connection: &mut SqliteConnection) -> Result<(), BackupError> {
    if sqlx::query("PRAGMA main.foreign_key_check")
        .fetch_optional(connection)
        .await
        .map_err(storage)?
        .is_some()
    {
        return Err(BackupError::Invalid("foreign key violation".into()));
    }
    Ok(())
}

async fn workspace_watermark(
    connection: &mut SqliteConnection,
) -> Result<(Uuid, u64), BackupError> {
    let (epoch, version): (String, i64) =
        sqlx::query_as("SELECT epoch, data_version FROM workspaces WHERE singleton = 1")
            .fetch_one(connection)
            .await
            .map_err(storage)?;
    Ok((
        Uuid::parse_str(&epoch).map_err(storage)?,
        u64::try_from(version).map_err(storage)?,
    ))
}

fn import_error(error: sqlx::Error) -> BackupError {
    if matches!(&error, sqlx::Error::Database(database) if database.code().is_some_and(|code| code.parse::<i32>().is_ok_and(|code| code & 255 == 19)))
    {
        return BackupError::Invalid(error.to_string());
    }
    storage(error)
}

fn storage(error: impl std::fmt::Display) -> BackupError {
    BackupError::Storage(error.to_string())
}
