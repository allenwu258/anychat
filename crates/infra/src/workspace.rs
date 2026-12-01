use anychat_core::{
    ActiveRun, Assistant, AssistantCreate, AssistantModelUpdate, AssistantSummary, AssistantUpdate,
    ConversationCreate, ConversationListQuery, ConversationSummary, Page, PageQuery, RunSnapshot,
    TurnListQuery, TurnPage, WorkspaceError, WorkspaceService,
};
use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use serde::{de::DeserializeOwned, Serialize};
use sha2::Sha256;
use sqlx::{sqlite::SqliteRow, Row, SqliteConnection};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::{runs::bump_data_version, unix_time_millis, Infrastructure};

use crate::assistants::{assistant_summary, load_assistant, COLUMNS};

const CONVERSATIONS: &str = "SELECT c.id, c.title, c.version, c.created_at, c.updated_at, c.last_activity_at, c.assistant_id, c.preset_id, c.pinned, c.archived_at,
    a.name AS assistant_name, a.model_id AS assistant_model_id, a.model_revision AS assistant_model_revision, a.version AS assistant_version, a.is_default AS assistant_default, a.legacy_path_json AS assistant_path,
    r.id AS active_id, r.state AS active_state, r.revision AS active_revision
    FROM conversations c JOIN assistants a ON a.workspace_id = c.workspace_id AND a.id = c.assistant_id
    LEFT JOIN runs r ON r.conversation_id = c.id AND r.state IN ('queued','running')";

#[async_trait]
impl WorkspaceService for Infrastructure {
    async fn list_assistants(
        &self,
        query: PageQuery,
    ) -> Result<Page<AssistantSummary>, WorkspaceError> {
        let limit = page_limit(query.limit)?;
        let cursor: Option<(bool, String, String)> =
            self.read_cursor("assistants", query.cursor.as_deref())?;
        let (is_default, key, id) = cursor.unwrap_or((true, String::new(), String::new()));
        let rows = sqlx::query(&format!(
            "SELECT {COLUMNS}, name_key FROM assistants WHERE workspace_id = ?
             AND (-is_default, name_key, id) > (?, ?, ?)
             ORDER BY is_default DESC, name_key, id LIMIT ?"
        ))
        .bind(self.workspace_info().id.to_string())
        .bind(-i64::from(is_default))
        .bind(key)
        .bind(id)
        .bind(limit as i64 + 1)
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?;
        make_page(rows, limit, assistant_summary, |row| {
            self.token(
                "assistants",
                &(
                    row.try_get::<bool, _>("is_default").map_err(storage)?,
                    row.try_get::<&str, _>("name_key").map_err(storage)?,
                    row.try_get::<&str, _>("id").map_err(storage)?,
                ),
            )
        })
    }

    async fn get_assistant(&self, id: Uuid) -> Result<Assistant, WorkspaceError> {
        load_assistant(
            &mut *self.pool.acquire().await.map_err(storage)?,
            self.workspace_info().id,
            id,
        )
        .await
    }

    async fn create_assistant(&self, input: AssistantCreate) -> Result<Assistant, WorkspaceError> {
        self.insert_assistant(input).await
    }

    async fn update_assistant(
        &self,
        id: Uuid,
        input: AssistantUpdate,
    ) -> Result<Assistant, WorkspaceError> {
        self.edit_assistant(id, input).await
    }

    async fn set_assistant_model(
        &self,
        id: Uuid,
        input: AssistantModelUpdate,
    ) -> Result<AssistantSummary, WorkspaceError> {
        self.change_assistant_model(id, input).await
    }

    async fn delete_assistant(
        &self,
        id: Uuid,
        expected_version: i64,
    ) -> Result<(), WorkspaceError> {
        let mut write = self.begin_write().await.map_err(storage)?;
        let current = load_assistant(write.connection(), self.workspace_info().id, id).await?;
        if current.summary.version != expected_version {
            return Err(WorkspaceError::VersionConflict);
        }
        if current.summary.is_default {
            return Err(WorkspaceError::DefaultAssistant);
        }
        let in_use = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM conversations WHERE assistant_id = ?)",
        )
        .bind(id.to_string())
        .fetch_one(write.connection())
        .await
        .map_err(storage)?;
        if in_use {
            return Err(WorkspaceError::AssistantInUse);
        }
        sqlx::query("DELETE FROM assistants WHERE id = ?")
            .bind(id.to_string())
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
        let limit = page_limit(query.limit)?;
        let archived = query.archived.unwrap_or(false);
        let scope = format!("conversations:{:?}:{archived}", query.assistant_id);
        let (pinned, activity, id): (Option<bool>, Option<i64>, Option<Uuid>) = self
            .read_cursor(&scope, query.cursor.as_deref())?
            .unwrap_or_default();
        let workspace = self.workspace_info().id;
        let mut read = self.pool.begin().await.map_err(storage)?;
        if let Some(id) = query.assistant_id {
            load_assistant(&mut read, workspace, id).await?;
        }
        let owner_clause = if query.assistant_id.is_some() {
            "AND c.assistant_id = ?"
        } else {
            ""
        };
        let statement = format!("{CONVERSATIONS} WHERE c.workspace_id = ? AND (c.archived_at IS NOT NULL) = ? {owner_clause} AND (? IS NULL OR (c.pinned, c.last_activity_at, c.id) < (?, ?, ?)) ORDER BY c.pinned DESC, c.last_activity_at DESC, c.id DESC LIMIT ?");
        let mut select = sqlx::query(&statement)
            .bind(workspace.to_string())
            .bind(archived);
        if let Some(id) = query.assistant_id {
            select = select.bind(id.to_string());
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
        assistant_id: Uuid,
        input: ConversationCreate,
    ) -> Result<ConversationSummary, WorkspaceError> {
        let workspace = self.workspace_info().id;
        let id = Uuid::new_v4();
        let mut write = self.begin_write().await.map_err(storage)?;
        if let Some(request_id) = input.client_request_id {
            let prior = sqlx::query_as::<_, (String, String, Option<String>)>(
                "SELECT conversation_id, assistant_id, title FROM conversation_creations WHERE workspace_id = ? AND request_id = ?",
            ).bind(workspace.to_string()).bind(request_id.to_string()).fetch_optional(write.connection()).await.map_err(storage)?;
            if let Some((prior_id, owner, title)) = prior {
                if owner != assistant_id.to_string() || title != input.title {
                    return Err(WorkspaceError::IdempotencyConflict);
                }
                let prior_id = Uuid::parse_str(&prior_id).map_err(storage)?;
                return load_conversation(write.connection(), workspace, prior_id).await;
            }
        }
        let assistant = load_assistant(write.connection(), workspace, assistant_id).await?;
        let title_source = if input.title.is_some() {
            "manual"
        } else {
            "placeholder"
        };
        let title = clean_label(input.title.as_deref().unwrap_or("新对话"), 200)?;
        let now = now()?;
        sqlx::query("INSERT INTO conversations (id, workspace_id, assistant_id, title, title_source, system_prompt, params_json, created_at, updated_at, last_activity_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(id.to_string()).bind(workspace.to_string()).bind(assistant_id.to_string())
            .bind(&title).bind(title_source).bind(assistant.system_prompt).bind(serde_json::to_string(&assistant.params).map_err(storage)?).bind(now).bind(now).bind(now)
            .execute(write.connection()).await.map_err(storage)?;
        if let Some(request_id) = input.client_request_id {
            sqlx::query("INSERT INTO conversation_creations (workspace_id, request_id, conversation_id, assistant_id, title) VALUES (?, ?, ?, ?, ?)")
                .bind(workspace.to_string()).bind(request_id.to_string()).bind(id.to_string()).bind(assistant_id.to_string()).bind(input.title)
                .execute(write.connection()).await.map_err(storage)?;
        }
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
        assistant: AssistantSummary {
            id: id_at(row, "assistant_id")?,
            name: row.try_get("assistant_name").map_err(storage)?,
            model_id: optional_id(row, "assistant_model_id")?,
            model_revision: row.try_get("assistant_model_revision").map_err(storage)?,
            version: row.try_get("assistant_version").map_err(storage)?,
            is_default: row.try_get("assistant_default").map_err(storage)?,
            legacy_path: row
                .try_get::<Option<String>, _>("assistant_path")
                .map_err(storage)?
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(storage)?,
        },
        preset_id: optional_id(row, "preset_id")?,
        pinned: row.try_get("pinned").map_err(storage)?,
        archived: row
            .try_get::<Option<i64>, _>("archived_at")
            .map_err(storage)?
            .is_some(),
        active_run,
    })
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
#[cfg(test)]
mod tests {
    use super::*;
    use anychat_core::{ConversationRouteUpdate, RunError, RunRequest, RunService};

    #[tokio::test]
    async fn assistant_deletion_requires_an_empty_non_default_owner() {
        let temp = tempfile::tempdir().unwrap();
        let service = Infrastructure::open(temp.path()).await.unwrap();
        let assistant = service
            .create_assistant(AssistantCreate {
                name: "研发".into(),
                system_prompt: Some("验证配置".into()),
                model_id: None,
                preset_id: None,
            })
            .await
            .unwrap()
            .summary;
        let conversation = service
            .create_conversation_in(assistant.id, Default::default())
            .await
            .unwrap();
        assert_eq!(conversation.assistant.id, assistant.id);
        assert_eq!(
            service
                .get_conversation_context(conversation.id)
                .await
                .unwrap()
                .system_prompt,
            "验证配置"
        );
        assert!(matches!(
            service
                .delete_assistant(assistant.id, assistant.version)
                .await,
            Err(WorkspaceError::AssistantInUse)
        ));
        let default = service
            .get_assistant(service.workspace_info().id)
            .await
            .unwrap()
            .summary;
        assert!(matches!(
            service.delete_assistant(default.id, default.version).await,
            Err(WorkspaceError::DefaultAssistant)
        ));
        service
            .delete_conversation(conversation.id, conversation.version)
            .await
            .unwrap();
        service
            .delete_assistant(assistant.id, assistant.version)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn conversation_management_updates_index_and_honors_activity_and_pagination() {
        let temp = tempfile::tempdir().unwrap();
        let service = Infrastructure::open(temp.path()).await.unwrap();
        let assistant = service
            .create_assistant(AssistantCreate {
                name: "资料".into(),
                system_prompt: None,
                model_id: None,
                preset_id: None,
            })
            .await
            .unwrap()
            .summary;
        let first = service
            .create_conversation_in(service.workspace_info().id, ConversationCreate::default())
            .await
            .unwrap();
        let second = service
            .create_conversation_in(
                assistant.id,
                ConversationCreate {
                    title: Some("分析".into()),
                    ..Default::default()
                },
            )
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
        let get_page = |assistant_id, cursor| ConversationListQuery {
            assistant_id,
            limit: Some(1),
            cursor,
            ..Default::default()
        };
        let page = service
            .list_conversations_page(get_page(None, None))
            .await
            .unwrap();
        assert_eq!(page.items[0].id, first.id);
        assert!(matches!(
            service
                .list_conversations_page(get_page(Some(assistant.id), page.next_cursor.clone()))
                .await,
            Err(WorkspaceError::InvalidCursor)
        ));
        let next = service
            .list_conversations_page(get_page(None, page.next_cursor))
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
                    expected_assistant_id: None,
                    expected_assistant_model_revision: None,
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
