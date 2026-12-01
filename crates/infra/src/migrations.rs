use std::{
    borrow::Cow,
    ffi::CStr,
    fs,
    path::{Path, PathBuf},
};

use libsqlite3_sys as sqlite;
use sha2::{Digest, Sha384};
use sqlx::{
    migrate::{AppliedMigration, Migrate, Migrator},
    sqlite::SqliteConnectOptions,
    Connection, Pool, Sqlite,
};
use uuid::Uuid;

use crate::{check_foreign_keys, InfrastructureError};

type BackupFailure = Box<dyn std::error::Error + Send + Sync>;

pub(super) async fn run(
    pool: &Pool<Sqlite>,
    workspace: &Path,
    migrator: &Migrator,
) -> Result<(), InfrastructureError> {
    let mut connection = sqlx::SqliteConnection::connect_with(&pool.connect_options()).await?;
    let (has_data, has_history): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'),
                EXISTS(SELECT 1 FROM sqlite_schema WHERE name = '_sqlx_migrations' AND type = 'table')",
    )
    .fetch_one(&mut connection)
    .await?;
    let applied = if has_history {
        if let Some(version) = connection.dirty_version().await? {
            return Err(sqlx::migrate::MigrateError::Dirty(version).into());
        }
        connection.list_applied_migrations().await?
    } else {
        Vec::new()
    };
    let expected: Vec<_> = migrator
        .iter()
        .filter(|migration| !migration.migration_type.is_down_migration())
        .map(|migration| migration.version)
        .collect();
    let supported = expected.last().copied().unwrap_or(0);
    if let Some(entry) = applied.last().filter(|entry| entry.version > supported) {
        return Err(InfrastructureError::NewerWorkspaceSchema {
            found: entry.version,
            supported,
            workspace: workspace.to_path_buf(),
        });
    }
    if (has_data && !has_history)
        || !applied
            .iter()
            .map(|entry| entry.version)
            .eq(expected.iter().copied().take(applied.len()))
    {
        return Err(InfrastructureError::InvalidMigrationHistory(
            workspace.to_path_buf(),
        ));
    }
    let pending = applied.len() < expected.len();
    let backup = if has_data && pending {
        let previous = applied.iter().map(|entry| entry.version).max().unwrap_or(0);
        Some(save_upgrade_backup(pool, workspace, previous).await?)
    } else {
        None
    };

    let compatible = compatible_checksums(migrator, &applied);
    let migrator = compatible.as_ref().unwrap_or(migrator);
    let rebuild =
        pending && applied.last().is_none_or(|entry| entry.version < 5) && expected.contains(&5);
    let result = apply(&mut connection, migrator, rebuild).await;
    match (result, backup) {
        (Err(source), Some(backup)) => Err(InfrastructureError::UpgradeFailed {
            backup,
            source: Box::new(source),
        }),
        (result, _) => result,
    }
}

/// The table rebuild requires a private connection. Validate foreign keys
/// before committing, then restore enforcement before reusing that connection.
pub(super) async fn apply(
    connection: &mut sqlx::SqliteConnection,
    migrator: &Migrator,
    rebuild: bool,
) -> Result<(), InfrastructureError> {
    if rebuild {
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *connection)
            .await?;
    }
    let result = async {
        let mut transaction = connection.begin().await?;
        if let Err(error) = migrator.run_direct(&mut *transaction).await {
            transaction.rollback().await?;
            return Err(error.into());
        }
        if let Err(error) = check_foreign_keys(&mut transaction).await {
            transaction.rollback().await?;
            return Err(error);
        }
        transaction.commit().await?;
        Ok(())
    }
    .await;
    if rebuild {
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&mut *connection)
            .await?;
    }
    result
}

pub(super) fn legacy_backup_migrator(migrator: &Migrator) -> Migrator {
    Migrator {
        migrations: Cow::Owned(
            migrator
                .iter()
                .filter(|migration| migration.version <= 4)
                .cloned()
                .collect(),
        ),
        ignore_missing: migrator.ignore_missing,
        locking: migrator.locking,
        no_tx: migrator.no_tx,
    }
}

fn compatible_checksums(migrator: &Migrator, applied: &[AppliedMigration]) -> Option<Migrator> {
    // Older Windows checkouts could compile the same SQL with CRLF. Preserve
    // its recorded hash and let SQLx reject every other mismatch.
    let mut migrations = None;
    for (index, migration) in migrator.iter().enumerate() {
        let Some(entry) = applied
            .iter()
            .find(|entry| entry.version == migration.version)
        else {
            continue;
        };
        if entry.checksum == migration.checksum {
            continue;
        }
        let lf = migration.sql.replace("\r\n", "\n");
        let crlf = lf.replace('\n', "\r\n");
        if [lf, crlf]
            .iter()
            .any(|sql| Sha384::digest(sql.as_bytes()).as_slice() == entry.checksum.as_ref())
        {
            migrations.get_or_insert_with(|| migrator.migrations.to_vec())[index].checksum =
                entry.checksum.clone();
        }
    }
    migrations.map(|migrations| Migrator {
        migrations: Cow::Owned(migrations),
        ignore_missing: migrator.ignore_missing,
        locking: migrator.locking,
        no_tx: migrator.no_tx,
    })
}

async fn save_upgrade_backup(
    pool: &Pool<Sqlite>,
    workspace: &Path,
    previous_version: i64,
) -> Result<PathBuf, InfrastructureError> {
    let directory = workspace.join("migration-backups");
    let destination = directory.join(format!(
        "before-v{previous_version}-{}.sqlite3",
        Uuid::new_v4()
    ));
    let error = |reason| InfrastructureError::MigrationBackup {
        directory: directory.clone(),
        reason,
    };
    let runtime = tokio::runtime::Handle::current();
    let pool = pool.clone();
    let final_path = destination.clone();
    let directory_path = directory.clone();
    tokio::task::spawn_blocking(move || -> Result<(), BackupFailure> {
        fs::create_dir_all(&directory_path)?;
        let temporary = tempfile::Builder::new()
            .prefix(".upgrade-")
            .tempfile_in(directory_path)?;
        runtime.block_on(async {
            let mut source = pool.acquire().await?;
            let options = SqliteConnectOptions::new().filename(temporary.path());
            // Close the SQLite connection on both success and failure so Windows can remove or rename the file.
            let mut copy = sqlx::SqliteConnection::connect_with(&options).await?;
            let result = async {
                {
                    let mut source_handle = source.lock_handle().await?;
                    let mut copy_handle = copy.lock_handle().await?;
                    // Both handles are exclusively locked until sqlite3_backup_finish returns.
                    unsafe {
                        copy_database(
                            source_handle.as_raw_handle().as_ptr(),
                            copy_handle.as_raw_handle().as_ptr(),
                        )?;
                    }
                }
                let journal: String = sqlx::query_scalar("PRAGMA journal_mode = DELETE")
                    .fetch_one(&mut copy)
                    .await?;
                let check: String = sqlx::query_scalar("PRAGMA quick_check(1)")
                    .fetch_one(&mut copy)
                    .await?;
                if !journal.eq_ignore_ascii_case("delete") || check != "ok" {
                    return Err(std::io::Error::other(format!(
                        "invalid standalone SQLite backup ({journal}, {check})"
                    ))
                    .into());
                }
                Ok::<_, BackupFailure>(())
            }
            .await;
            let closed = copy.close().await;
            result?;
            closed?;
            Ok::<_, BackupFailure>(())
        })?;
        temporary.as_file().sync_all()?;
        temporary.persist_noclobber(final_path)?;
        Ok(())
    })
    .await
    .map_err(|failure| error(failure.to_string()))?
    .map_err(|failure| error(failure.to_string()))?;
    Ok(destination)
}

unsafe fn copy_database(
    source: *mut sqlite::sqlite3,
    destination: *mut sqlite::sqlite3,
) -> std::io::Result<()> {
    let backup =
        sqlite::sqlite3_backup_init(destination, c"main".as_ptr(), source, c"main".as_ptr());
    if !backup.is_null() {
        let copied = sqlite::sqlite3_backup_step(backup, -1);
        let finished = sqlite::sqlite3_backup_finish(backup);
        if copied == sqlite::SQLITE_DONE && finished == sqlite::SQLITE_OK {
            return Ok(());
        }
    }
    let message = CStr::from_ptr(sqlite::sqlite3_errmsg(destination)).to_string_lossy();
    Err(std::io::Error::other(message.into_owned()))
}

#[cfg(test)]
mod tests;
