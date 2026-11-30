use std::collections::HashSet;

use anychat_core::{
    ActiveRun, ConversationCreate, ConversationListQuery, ConversationSummary, Folder,
    FolderDeletePreview, FolderDeleteRequest, FolderDetails, FolderListQuery, FolderUpdate,
    FolderWrite, Page, PageQuery, RunSnapshot, TurnListQuery, TurnPage, WorkspaceError,
    WorkspaceService,
};
use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use serde::{de::DeserializeOwned, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{sqlite::SqliteRow, Row, SqliteConnection};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::{runs::bump_data_version, unix_time_millis, Infrastructure};

const FOLDERS: &str =
    "SELECT id, parent_id, name, name_key, version, created_at, updated_at FROM folders";
const CONVERSATIONS: &str = "SELECT c.id, c.title, c.version, c.created_at, c.updated_at, c.last_activity_at, c.folder_id, c.model_id, c.preset_id, c.pinned, c.archived_at, r.id AS active_id, r.state AS active_state, r.revision AS active_revision FROM conversations c LEFT JOIN runs r ON r.conversation_id = c.id AND r.state IN ('queued','running')";
const DELETE_PREVIEW_MS: i64 = 5 * 60 * 1000;

#[async_trait]
impl WorkspaceService for Infrastructure {
    async fn list_folders(&self, query: FolderListQuery) -> Result<Page<Folder>, WorkspaceError> {
        let workspace = self.workspace_info().id;
        let limit = page_limit(query.limit)?;
        let scope = format!("folders:{:?}", query.parent_id);
        let (name, id): (Option<String>, Option<String>) = self
            .read_cursor(&scope, query.cursor.as_deref())?
            .unwrap_or_default();
        let mut read = self.pool.begin().await.map_err(storage)?;
        require_folder(&mut read, workspace, query.parent_id).await?;
        let rows = sqlx::query(&format!("{FOLDERS} WHERE workspace_id = ? AND parent_id IS ? AND (? IS NULL OR (name_key, id) > (?, ?)) ORDER BY name_key, id LIMIT ?"))
            .bind(workspace.to_string()).bind(id_text(query.parent_id)).bind(&name).bind(&name).bind(id)
            .bind(limit as i64 + 1).fetch_all(&mut *read).await.map_err(storage)?;
        make_page(rows, limit, folder_row, |row| {
            self.token(
                &scope,
                &(
                    row.try_get::<String, _>("name_key").map_err(storage)?,
                    id_at(row, "id")?.to_string(),
                ),
            )
        })
    }

    async fn get_folder(&self, id: Uuid) -> Result<FolderDetails, WorkspaceError> {
        let workspace = self.workspace_info().id;
        let mut read = self.pool.begin().await.map_err(storage)?;
        let folder = load_folder(&mut read, workspace, id).await?;
        let mut breadcrumbs = Vec::new();
        let mut seen = HashSet::from([id]);
        let mut next = folder.parent_id;
        while let Some(parent) = next {
            if !seen.insert(parent) {
                return Err(WorkspaceError::FolderCycle);
            }
            let item = load_folder(&mut read, workspace, parent).await?;
            next = item.parent_id;
            breadcrumbs.push(item);
        }
        breadcrumbs.reverse();
        breadcrumbs.push(folder.clone());
        Ok(FolderDetails {
            folder,
            breadcrumbs,
        })
    }

    async fn create_folder(&self, input: FolderWrite) -> Result<Folder, WorkspaceError> {
        let name = clean_label(&input.name, 160)?;
        let workspace = self.workspace_info().id;
        let mut write = self.begin_write().await.map_err(storage)?;
        require_folder(write.connection(), workspace, input.parent_id).await?;
        let id = Uuid::new_v4();
        let now = now()?;
        sqlx::query("INSERT INTO folders (id, workspace_id, parent_id, name, name_key, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)")
            .bind(id.to_string()).bind(workspace.to_string()).bind(id_text(input.parent_id))
            .bind(&name).bind(name_key(&name)).bind(now).bind(now)
            .execute(write.connection()).await.map_err(folder_write_error)?;
        bump_data_version(write.connection())
            .await
            .map_err(storage)?;
        write.commit().await.map_err(storage)?;
        Ok(Folder {
            id,
            parent_id: input.parent_id,
            name,
            version: 1,
            created_at: now,
            updated_at: now,
        })
    }

    async fn update_folder(&self, id: Uuid, input: FolderUpdate) -> Result<Folder, WorkspaceError> {
        let workspace = self.workspace_info().id;
        let mut write = self.begin_write().await.map_err(storage)?;
        let mut folder = load_folder(write.connection(), workspace, id).await?;
        if folder.version != input.expected_version {
            return Err(WorkspaceError::VersionConflict);
        }
        let name = input
            .name
            .as_deref()
            .map(|name| clean_label(name, 160))
            .transpose()?
            .unwrap_or(folder.name.clone());
        let parent = input.parent_id.unwrap_or(folder.parent_id);
        if parent != folder.parent_id {
            require_folder(write.connection(), workspace, parent).await?;
            let cycle: bool = sqlx::query_scalar("WITH RECURSIVE ancestors(id) AS (SELECT ? WHERE ? IS NOT NULL UNION SELECT f.parent_id FROM folders f JOIN ancestors a ON f.id = a.id WHERE f.workspace_id = ? AND f.parent_id IS NOT NULL) SELECT EXISTS(SELECT 1 FROM ancestors WHERE id = ?)")
                .bind(id_text(parent)).bind(id_text(parent)).bind(workspace.to_string()).bind(id.to_string())
                .fetch_one(write.connection()).await.map_err(storage)?;
            if cycle {
                return Err(WorkspaceError::FolderCycle);
            }
        }
        if name != folder.name || parent != folder.parent_id {
            folder.updated_at = now()?;
            sqlx::query("UPDATE folders SET parent_id = ?, name = ?, name_key = ?, version = version + 1, updated_at = ? WHERE id = ?")
                .bind(id_text(parent)).bind(&name).bind(name_key(&name)).bind(folder.updated_at).bind(id.to_string())
                .execute(write.connection()).await.map_err(folder_write_error)?;
            bump_data_version(write.connection())
                .await
                .map_err(storage)?;
            folder.version += 1;
            folder.name = name;
            folder.parent_id = parent;
        }
        write.commit().await.map_err(storage)?;
        Ok(folder)
    }

    async fn folder_delete_preview(&self, id: Uuid) -> Result<FolderDeletePreview, WorkspaceError> {
        let mut read = self.pool.begin().await.map_err(storage)?;
        let folder = load_folder(&mut read, self.workspace_info().id, id).await?;
        let (folders, conversations) = folder_contents(&mut read, id).await?;
        let confirmation_token = self.token(
            "delete-folder",
            &(
                id,
                folder.version,
                folder.parent_id,
                contents_hash(&folders, &conversations),
                now()? + DELETE_PREVIEW_MS,
            ),
        )?;
        Ok(FolderDeletePreview {
            folder_id: id,
            version: folder.version,
            parent_id: folder.parent_id,
            child_folder_count: folders.len(),
            conversation_count: conversations.len(),
            confirmation_token,
        })
    }

    async fn delete_folder(
        &self,
        id: Uuid,
        input: FolderDeleteRequest,
    ) -> Result<(), WorkspaceError> {
        let (target, version, parent, digest, expires): (Uuid, i64, Option<Uuid>, String, i64) =
            self.read_cursor("delete-folder", Some(&input.confirmation_token))
                .map_err(|_| WorkspaceError::ConfirmationInvalid)?
                .ok_or(WorkspaceError::ConfirmationInvalid)?;
        if target != id || input.expected_version != version || expires <= now()? {
            return Err(WorkspaceError::ConfirmationInvalid);
        }
        let workspace = self.workspace_info().id;
        let mut write = self.begin_write().await.map_err(storage)?;
        let folder = load_folder(write.connection(), workspace, id).await?;
        let (folders, conversations) = folder_contents(write.connection(), id).await?;
        if folder.version != version
            || folder.parent_id != parent
            || contents_hash(&folders, &conversations) != digest
        {
            return Err(WorkspaceError::ConfirmationInvalid);
        }
        let parent = id_text(parent);
        let id = id.to_string();
        let updated_at = now()?;
        // The directory remains present until its references have been moved. Park its unique name key within this transaction.
        sqlx::query("UPDATE folders SET name_key = ? WHERE id = ?")
            .bind(format!("\u{1}{id}"))
            .bind(&id)
            .execute(write.connection())
            .await
            .map_err(storage)?;
        sqlx::query("UPDATE folders SET parent_id = ?, version = version + 1, updated_at = ? WHERE parent_id = ?")
            .bind(&parent).bind(updated_at).bind(&id).execute(write.connection()).await.map_err(folder_write_error)?;
        sqlx::query("UPDATE conversations SET folder_id = ?, version = version + 1, updated_at = ? WHERE folder_id = ?")
            .bind(&parent).bind(updated_at).bind(&id).execute(write.connection()).await.map_err(storage)?;
        sqlx::query("DELETE FROM folders WHERE id = ?")
            .bind(id)
            .execute(write.connection())
            .await
            .map_err(storage)?;
        bump_data_version(write.connection())
            .await
            .map_err(storage)?;
        write.commit().await.map_err(storage)
    }

    async fn list_conversations_page(
        &self,
        query: ConversationListQuery,
    ) -> Result<Page, WorkspaceError> {
        let is_all = match (query.scope.as_deref(), query.folder_id) {
            (None | Some("all"), None) => true,
            (Some("root"), None) | (Some("folder") | None, Some(_)) => false,
            _ => return Err(WorkspaceError::InvalidInput),
        };
        let limit = page_limit(query.limit)?;
        let archived = query.archived.unwrap_or(false);
        let scope = format!("conversations:{is_all}:{:?}:{archived}", query.folder_id);
        let (pinned, activity, id): (Option<bool>, Option<i64>, Option<Uuid>) = self
            .read_cursor(&scope, query.cursor.as_deref())?
            .unwrap_or_default();
        let workspace = self.workspace_info().id;
        let mut read = self.pool.begin().await.map_err(storage)?;
        require_folder(&mut read, workspace, query.folder_id).await?;
        let folder_clause = if is_all { "" } else { "AND c.folder_id IS ?" };
        let statement = format!("{CONVERSATIONS} WHERE c.workspace_id = ? AND (c.archived_at IS NOT NULL) = ? {folder_clause} AND (? IS NULL OR (c.pinned, c.last_activity_at, c.id) < (?, ?, ?)) ORDER BY c.pinned DESC, c.last_activity_at DESC, c.id DESC LIMIT ?");
        let mut select = sqlx::query(&statement)
            .bind(workspace.to_string())
            .bind(archived);
        if !is_all {
            select = select.bind(id_text(query.folder_id));
        }
        let rows = select
            .bind(id_text(id))
            .bind(pinned)
            .bind(activity)
            .bind(id_text(id))
            .bind(limit as i64 + 1)
            .fetch_all(&mut *read)
            .await
            .map_err(storage)?;
        make_page(rows, limit, summary_row, |row| {
            self.token(
                &scope,
                &(
                    row.try_get::<bool, _>("pinned").map_err(storage)?,
                    row.try_get::<i64, _>("last_activity_at").map_err(storage)?,
                    id_at(row, "id")?,
                ),
            )
        })
    }

    async fn get_conversation(&self, id: Uuid) -> Result<ConversationSummary, WorkspaceError> {
        let mut read = self.pool.acquire().await.map_err(storage)?;
        load_conversation(&mut read, self.workspace_info().id, id).await
    }

    async fn create_conversation_in(
        &self,
        input: ConversationCreate,
    ) -> Result<ConversationSummary, WorkspaceError> {
        let workspace = self.workspace_info().id;
        let id = Uuid::new_v4();
        let mut write = self.begin_write().await.map_err(storage)?;
        require_folder(write.connection(), workspace, input.folder_id).await?;
        let model = match input.model_id {
            Some(value) => {
                crate::chat::validate_model(write.connection(), workspace, value)
                    .await
                    .map_err(|error| match error {
                        anychat_core::RunError::ModelUnavailable => WorkspaceError::NotFound,
                        other => storage(other),
                    })?;
                id_text(value)
            }
            None => {
                sqlx::query_scalar("SELECT default_model_id FROM settings WHERE workspace_id = ?")
                    .bind(workspace.to_string())
                    .fetch_one(write.connection())
                    .await
                    .map_err(storage)?
            }
        };
        let title_source = if input.title.is_some() {
            "manual"
        } else {
            "placeholder"
        };
        let title = clean_label(input.title.as_deref().unwrap_or("新对话"), 200)?;
        let now = now()?;
        sqlx::query("INSERT INTO conversations (id, workspace_id, folder_id, title, title_source, model_id, created_at, updated_at, last_activity_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(id.to_string()).bind(workspace.to_string()).bind(id_text(input.folder_id))
            .bind(&title).bind(title_source).bind(model).bind(now).bind(now).bind(now)
            .execute(write.connection()).await.map_err(storage)?;
        write_title_index(write.connection(), id, &title, now).await?;
        bump_data_version(write.connection())
            .await
            .map_err(storage)?;
        let value = load_conversation(write.connection(), workspace, id).await?;
        write.commit().await.map_err(storage)?;
        Ok(value)
    }

    async fn delete_conversation(
        &self,
        id: Uuid,
        expected_version: i64,
    ) -> Result<(), WorkspaceError> {
        let mut write = self.begin_write().await.map_err(storage)?;
        let current = load_conversation(write.connection(), self.workspace_info().id, id).await?;
        if current.version != expected_version {
            return Err(WorkspaceError::VersionConflict);
        }
        if current.active_run.is_some() {
            return Err(WorkspaceError::RunActive);
        }
        sqlx::query("DELETE FROM conversations WHERE id = ?")
            .bind(id.to_string())
            .execute(write.connection())
            .await
            .map_err(storage)?;
        bump_data_version(write.connection())
            .await
            .map_err(storage)?;
        write.commit().await.map_err(storage)
    }

    async fn page_turns(&self, id: Uuid, query: TurnListQuery) -> Result<TurnPage, WorkspaceError> {
        self.history_turns(id, query).await
    }

    async fn page_turn_runs(
        &self,
        id: Uuid,
        query: PageQuery,
    ) -> Result<Page<RunSnapshot>, WorkspaceError> {
        self.history_runs(id, query).await
    }
}

pub(crate) async fn load_conversation(
    connection: &mut SqliteConnection,
    workspace: Uuid,
    id: Uuid,
) -> Result<ConversationSummary, WorkspaceError> {
    let row = sqlx::query(&format!(
        "{CONVERSATIONS} WHERE c.workspace_id = ? AND c.id = ?"
    ))
    .bind(workspace.to_string())
    .bind(id.to_string())
    .fetch_optional(connection)
    .await
    .map_err(storage)?
    .ok_or(WorkspaceError::NotFound)?;
    summary_row(&row)
}

fn summary_row(row: &SqliteRow) -> Result<ConversationSummary, WorkspaceError> {
    let active_run = optional_id(row, "active_id")?
        .map(|run_id| {
            Ok::<_, WorkspaceError>(ActiveRun {
                run_id,
                state: row.try_get("active_state").map_err(storage)?,
                revision: row.try_get("active_revision").map_err(storage)?,
            })
        })
        .transpose()?;
    Ok(ConversationSummary {
        id: id_at(row, "id")?,
        title: row.try_get("title").map_err(storage)?,
        version: row.try_get("version").map_err(storage)?,
        created_at: row.try_get("created_at").map_err(storage)?,
        updated_at: row.try_get("updated_at").map_err(storage)?,
        last_activity_at: row.try_get("last_activity_at").map_err(storage)?,
        folder_id: optional_id(row, "folder_id")?,
        model_id: optional_id(row, "model_id")?,
        preset_id: optional_id(row, "preset_id")?,
        pinned: row.try_get("pinned").map_err(storage)?,
        archived: row
            .try_get::<Option<i64>, _>("archived_at")
            .map_err(storage)?
            .is_some(),
        active_run,
    })
}

fn folder_row(row: &SqliteRow) -> Result<Folder, WorkspaceError> {
    Ok(Folder {
        id: id_at(row, "id")?,
        parent_id: optional_id(row, "parent_id")?,
        name: row.try_get("name").map_err(storage)?,
        version: row.try_get("version").map_err(storage)?,
        created_at: row.try_get("created_at").map_err(storage)?,
        updated_at: row.try_get("updated_at").map_err(storage)?,
    })
}

async fn load_folder(
    connection: &mut SqliteConnection,
    workspace: Uuid,
    id: Uuid,
) -> Result<Folder, WorkspaceError> {
    let row = sqlx::query(&format!("{FOLDERS} WHERE workspace_id = ? AND id = ?"))
        .bind(workspace.to_string())
        .bind(id.to_string())
        .fetch_optional(connection)
        .await
        .map_err(storage)?
        .ok_or(WorkspaceError::NotFound)?;
    folder_row(&row)
}

pub(crate) async fn require_folder(
    connection: &mut SqliteConnection,
    workspace: Uuid,
    id: Option<Uuid>,
) -> Result<(), WorkspaceError> {
    if let Some(id) = id {
        load_folder(connection, workspace, id).await?;
    }
    Ok(())
}

async fn folder_contents(
    connection: &mut SqliteConnection,
    id: Uuid,
) -> Result<(Vec<String>, Vec<String>), WorkspaceError> {
    let id = id.to_string();
    let folders = sqlx::query_scalar("SELECT id FROM folders WHERE parent_id = ? ORDER BY id")
        .bind(&id)
        .fetch_all(&mut *connection)
        .await
        .map_err(storage)?;
    let conversations =
        sqlx::query_scalar("SELECT id FROM conversations WHERE folder_id = ? ORDER BY id")
            .bind(id)
            .fetch_all(connection)
            .await
            .map_err(storage)?;
    Ok((folders, conversations))
}

fn contents_hash(folders: &[String], conversations: &[String]) -> String {
    let mut hash = Sha256::new();
    hash.update(folders.len().to_be_bytes());
    for id in folders.iter().chain(conversations) {
        hash.update(id.as_bytes());
    }
    URL_SAFE_NO_PAD.encode(hash.finalize())
}

pub(crate) async fn write_title_index(
    connection: &mut SqliteConnection,
    id: Uuid,
    title: &str,
    activity: i64,
) -> Result<(), WorkspaceError> {
    sqlx::query("INSERT INTO search_documents (conversation_id, kind, normalized_text, activity_at) VALUES (?, 'title', ?, ?) ON CONFLICT(conversation_id) WHERE kind = 'title' DO UPDATE SET normalized_text = excluded.normalized_text, activity_at = excluded.activity_at")
        .bind(id.to_string()).bind(crate::search::normalize_search(title)).bind(activity).execute(connection).await.map_err(storage)?;
    Ok(())
}

pub(crate) fn page_limit(limit: Option<usize>) -> Result<usize, WorkspaceError> {
    match limit.unwrap_or(30) {
        limit @ 1..=100 => Ok(limit),
        _ => Err(WorkspaceError::InvalidInput),
    }
}

fn make_page<T>(
    rows: Vec<SqliteRow>,
    limit: usize,
    decode: impl Fn(&SqliteRow) -> Result<T, WorkspaceError>,
    cursor: impl Fn(&SqliteRow) -> Result<String, WorkspaceError>,
) -> Result<Page<T>, WorkspaceError> {
    let next_cursor = (rows.len() > limit)
        .then(|| cursor(&rows[limit - 1]))
        .transpose()?;
    let items = rows
        .iter()
        .take(limit)
        .map(decode)
        .collect::<Result<_, _>>()?;
    Ok(Page { items, next_cursor })
}

impl Infrastructure {
    pub(crate) fn token(
        &self,
        scope: &str,
        value: &impl Serialize,
    ) -> Result<String, WorkspaceError> {
        let data = serde_json::to_vec(value).map_err(storage)?;
        let mut mac = self.page_mac(scope);
        mac.update(&data);
        Ok(format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(&data),
            URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
        ))
    }

    pub(crate) fn read_cursor<T: DeserializeOwned>(
        &self,
        scope: &str,
        cursor: Option<&str>,
    ) -> Result<Option<T>, WorkspaceError> {
        let Some(cursor) = cursor else {
            return Ok(None);
        };
        if cursor.len() > 2048 {
            return Err(WorkspaceError::InvalidCursor);
        }
        let (data, tag) = cursor
            .split_once('.')
            .ok_or(WorkspaceError::InvalidCursor)?;
        let data = URL_SAFE_NO_PAD
            .decode(data)
            .map_err(|_| WorkspaceError::InvalidCursor)?;
        let tag = URL_SAFE_NO_PAD
            .decode(tag)
            .map_err(|_| WorkspaceError::InvalidCursor)?;
        let mut mac = self.page_mac(scope);
        mac.update(&data);
        mac.verify_slice(&tag)
            .map_err(|_| WorkspaceError::InvalidCursor)?;
        serde_json::from_slice(&data)
            .map(Some)
            .map_err(|_| WorkspaceError::InvalidCursor)
    }

    fn page_mac(&self, scope: &str) -> Hmac<Sha256> {
        let mut mac =
            Hmac::new_from_slice(self.page_key.as_bytes()).expect("HMAC accepts a UUID key");
        mac.update(self.workspace_info().epoch.as_bytes());
        mac.update(scope.as_bytes());
        mac.update(&[0]);
        mac
    }
}

pub(crate) fn clean_label(value: &str, max_chars: usize) -> Result<String, WorkspaceError> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > max_chars || value.chars().any(char::is_control)
    {
        return Err(WorkspaceError::InvalidInput);
    }
    Ok(value.to_owned())
}

pub(crate) fn name_key(name: &str) -> String {
    name.nfc().case_fold().nfc().collect()
}
fn id_text(id: Option<Uuid>) -> Option<String> {
    id.map(|id| id.to_string())
}
fn id_at(row: &SqliteRow, column: &str) -> Result<Uuid, WorkspaceError> {
    Uuid::parse_str(row.try_get::<&str, _>(column).map_err(storage)?).map_err(storage)
}
fn optional_id(row: &SqliteRow, column: &str) -> Result<Option<Uuid>, WorkspaceError> {
    row.try_get::<Option<&str>, _>(column)
        .map_err(storage)?
        .map(Uuid::parse_str)
        .transpose()
        .map_err(storage)
}
fn now() -> Result<i64, WorkspaceError> {
    unix_time_millis().map_err(storage)
}
pub(crate) fn storage(error: impl std::fmt::Display) -> WorkspaceError {
    WorkspaceError::Storage(error.to_string())
}
fn folder_write_error(error: sqlx::Error) -> WorkspaceError {
    if error
        .as_database_error()
        .is_some_and(|error| error.is_unique_violation())
    {
        WorkspaceError::NameConflict
    } else {
        storage(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anychat_core::{ConversationRouteUpdate, RunError, RunRequest, RunService};

    async fn folder(service: &Infrastructure, name: &str, parent_id: Option<Uuid>) -> Folder {
        service
            .create_folder(FolderWrite {
                name: name.into(),
                parent_id,
            })
            .await
            .unwrap()
    }

    fn deletion(preview: FolderDeletePreview) -> FolderDeleteRequest {
        FolderDeleteRequest {
            expected_version: preview.version,
            confirmation_token: preview.confirmation_token,
        }
    }

    #[tokio::test]
    async fn folder_moves_and_deletion_preserve_children_across_conflicts() {
        let temp = tempfile::tempdir().unwrap();
        let service = Infrastructure::open(temp.path()).await.unwrap();
        let a = folder(&service, "Café", None).await;
        assert!(matches!(
            service
                .create_folder(FolderWrite {
                    name: "CAFE\u{301}".into(),
                    parent_id: None
                })
                .await,
            Err(WorkspaceError::NameConflict)
        ));
        let b = folder(&service, "Child", Some(a.id)).await;
        let c = folder(&service, "Nested", Some(b.id)).await;
        let duplicate = folder(&service, "child", None).await;
        let detail = service.get_folder(c.id).await.unwrap();
        assert_eq!(
            detail
                .breadcrumbs
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            vec![a.id, b.id, c.id]
        );
        assert!(matches!(
            service
                .update_folder(
                    a.id,
                    FolderUpdate {
                        expected_version: a.version,
                        parent_id: Some(Some(c.id)),
                        name: None
                    }
                )
                .await,
            Err(WorkspaceError::FolderCycle)
        ));
        let first = service
            .create_conversation_in(ConversationCreate {
                folder_id: Some(a.id),
                ..Default::default()
            })
            .await
            .unwrap();
        let preview = service.folder_delete_preview(a.id).await.unwrap();
        assert_eq!(
            (preview.child_folder_count, preview.conversation_count),
            (1, 1)
        );
        assert!(matches!(
            service.delete_folder(a.id, deletion(preview.clone())).await,
            Err(WorkspaceError::NameConflict)
        ));
        assert_eq!(
            service.get_conversation(first.id).await.unwrap().folder_id,
            Some(a.id)
        );
        let changed = service
            .set_conversation_route(
                first.id,
                ConversationRouteUpdate {
                    expected_version: first.version,
                    folder_id: Some(None),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let second = service
            .create_conversation_in(ConversationCreate {
                folder_id: Some(a.id),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(matches!(
            service.delete_folder(a.id, deletion(preview)).await,
            Err(WorkspaceError::ConfirmationInvalid)
        ));
        service
            .update_folder(
                duplicate.id,
                FolderUpdate {
                    expected_version: duplicate.version,
                    name: Some("Other".into()),
                    parent_id: None,
                },
            )
            .await
            .unwrap();
        service
            .delete_folder(
                a.id,
                deletion(service.folder_delete_preview(a.id).await.unwrap()),
            )
            .await
            .unwrap();
        assert_eq!(
            service.get_folder(b.id).await.unwrap().folder.parent_id,
            None
        );
        assert_eq!(
            service.get_folder(c.id).await.unwrap().folder.parent_id,
            Some(b.id)
        );
        let moved = service.get_conversation(second.id).await.unwrap();
        assert_eq!(moved.folder_id, None);
        assert_eq!(moved.last_activity_at, second.last_activity_at);
        assert_eq!(changed.last_activity_at, first.last_activity_at);
    }

    #[tokio::test]
    async fn conversation_management_updates_index_and_honors_activity_and_pagination() {
        let temp = tempfile::tempdir().unwrap();
        let service = Infrastructure::open(temp.path()).await.unwrap();
        let folder = folder(&service, "资料", None).await;
        let first = service
            .create_conversation_in(ConversationCreate::default())
            .await
            .unwrap();
        let second = service
            .create_conversation_in(ConversationCreate {
                title: Some("分析".into()),
                folder_id: Some(folder.id),
                ..Default::default()
            })
            .await
            .unwrap();
        let first = service
            .set_conversation_route(
                first.id,
                ConversationRouteUpdate {
                    expected_version: first.version,
                    pinned: Some(true),
                    title: Some("报告".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let get_page = |scope: &str, cursor| ConversationListQuery {
            scope: Some(scope.into()),
            limit: Some(1),
            cursor,
            ..Default::default()
        };
        let page = service
            .list_conversations_page(get_page("all", None))
            .await
            .unwrap();
        assert_eq!(page.items[0].id, first.id);
        assert!(matches!(
            service
                .list_conversations_page(get_page("root", page.next_cursor.clone()))
                .await,
            Err(WorkspaceError::InvalidCursor)
        ));
        let next = service
            .list_conversations_page(get_page("all", page.next_cursor))
            .await
            .unwrap();
        assert_eq!(next.items[0].id, second.id);
        let run = service
            .accept_run(
                first.id,
                RunRequest {
                    kind: "send".into(),
                    client_request_id: Uuid::new_v4(),
                    expected_conversation_version: first.version,
                    expected_provider_revision: None,
                    expected_model_route_revision: None,
                    model_id: None,
                    draft_version: None,
                    text: Some("测试活动任务".into()),
                    turn_id: None,
                },
            )
            .await
            .unwrap();
        let active = service.get_conversation(first.id).await.unwrap();
        assert!(matches!(
            service.delete_conversation(first.id, active.version).await,
            Err(WorkspaceError::RunActive)
        ));
        assert!(matches!(
            service
                .set_conversation_route(
                    first.id,
                    ConversationRouteUpdate {
                        expected_version: active.version,
                        archived: Some(true),
                        ..Default::default()
                    }
                )
                .await,
            Err(RunError::RunActive)
        ));
        service.stop_run(run.run_id).await.unwrap();
        let current = service.get_conversation(first.id).await.unwrap();
        let archived = service
            .set_conversation_route(
                first.id,
                ConversationRouteUpdate {
                    expected_version: current.version,
                    archived: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(archived.title, "报告");
        assert!(archived.archived);
        assert_eq!(
            service
                .page_turns(first.id, TurnListQuery::default())
                .await
                .unwrap()
                .page
                .items
                .len(),
            1
        );
        let title: String = sqlx::query_scalar("SELECT normalized_text FROM search_documents WHERE conversation_id = ? AND kind = 'title'").bind(first.id.to_string()).fetch_one(&service.pool).await.unwrap();
        assert_eq!(title, "报告");
        service
            .delete_conversation(first.id, archived.version)
            .await
            .unwrap();
        let artifacts: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM search_documents WHERE conversation_id = ?")
                .bind(first.id.to_string())
                .fetch_one(&service.pool)
                .await
                .unwrap();
        assert_eq!(artifacts, 0);
        assert!(matches!(
            service.get_conversation(first.id).await,
            Err(WorkspaceError::NotFound)
        ));
    }
}
