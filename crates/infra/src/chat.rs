use anychat_core::{
    AssistantPreset, ChatPreferences, ChatPreferencesUpdate, ConversationRoute,
    ConversationRouteUpdate, Draft, DraftUpdate, GenerationParams, PresetUpdate, RunError,
};
use sqlx::{sqlite::SqliteRow, Row, SqliteConnection};
use uuid::Uuid;

use crate::workspace::{clean_label, load_conversation, require_folder, write_title_index};
use crate::{
    runs::{bump_data_version, read_optional_id, run_storage_error},
    unix_time_millis, Infrastructure, MAX_RUN_TEXT_BYTES,
};
use anychat_core::WorkspaceError;

fn workspace_error(error: WorkspaceError) -> RunError {
    match error {
        WorkspaceError::NotFound => RunError::NotFound,
        WorkspaceError::InvalidInput => RunError::InvalidRequest,
        other => run_storage_error(other),
    }
}

const PRESET_COLUMNS: &str = "id, name, system_prompt, default_model_id, params_json, version";

pub(crate) fn builtin_preset_id(workspace_id: Uuid) -> Uuid {
    Uuid::new_v5(&workspace_id, b"anychat:builtin-assistant:general:v1")
}

impl Infrastructure {
    pub(crate) async fn read_chat_draft(&self, id: Uuid) -> Result<Draft, RunError> {
        let mut read = self.pool.acquire().await.map_err(run_storage_error)?;
        draft(&mut read, self.workspace_info().id, id, true).await
    }

    pub(crate) async fn write_chat_draft(
        &self,
        id: Uuid,
        update: DraftUpdate,
    ) -> Result<Draft, RunError> {
        if update.expected_version < 0 || !valid_text(&update.body) {
            return Err(RunError::InvalidRequest);
        }
        let mut write = self.begin_write().await.map_err(run_storage_error)?;
        let current = draft(write.connection(), self.workspace_info().id, id, false).await?;
        if current.version != update.expected_version {
            return Err(RunError::DraftConflict(current));
        }
        let now = unix_time_millis().map_err(run_storage_error)?;
        sqlx::query("INSERT INTO drafts (conversation_id, body, version, updated_at) VALUES (?, ?, 1, ?) ON CONFLICT(conversation_id) DO UPDATE SET body = excluded.body, version = drafts.version + 1, updated_at = excluded.updated_at")
            .bind(id.to_string()).bind(&update.body).bind(now)
            .execute(write.connection()).await.map_err(run_storage_error)?;
        bump_data_version(write.connection()).await?;
        write.commit().await.map_err(run_storage_error)?;
        Ok(Draft {
            conversation_id: id,
            body: update.body,
            version: current.version + 1,
            updated_at: Some(now),
        })
    }

    pub(crate) async fn assistant_presets(&self) -> Result<Vec<AssistantPreset>, RunError> {
        let workspace = self.workspace_info().id;
        let query = format!("SELECT {PRESET_COLUMNS} FROM assistant_presets WHERE workspace_id = ? ORDER BY (id = ?) DESC, name COLLATE NOCASE, id");
        sqlx::query(&query)
            .bind(workspace.to_string())
            .bind(builtin_preset_id(workspace).to_string())
            .fetch_all(&self.pool)
            .await
            .map_err(run_storage_error)?
            .iter()
            .map(|row| preset_from_row(row, workspace))
            .collect()
    }

    pub(crate) async fn write_assistant_preset(
        &self,
        id: Option<Uuid>,
        update: PresetUpdate,
    ) -> Result<AssistantPreset, RunError> {
        let workspace = self.workspace_info().id;
        if id == Some(builtin_preset_id(workspace))
            || update
                .system_prompt
                .as_deref()
                .is_some_and(|text| !valid_text(text))
            || update.params.is_some_and(|params| !params.is_valid())
        {
            return Err(RunError::InvalidRequest);
        }
        let mut write = self.begin_write().await.map_err(run_storage_error)?;
        let mut value = match id {
            Some(id) => {
                let current = preset(write.connection(), workspace, id).await?;
                if update.expected_version != Some(current.version) {
                    return Err(RunError::VersionConflict);
                }
                current
            }
            None => {
                if update.expected_version.is_some() {
                    return Err(RunError::InvalidRequest);
                }
                AssistantPreset {
                    id: Uuid::new_v4(),
                    name: String::new(),
                    system_prompt: String::new(),
                    default_model_id: None,
                    params: GenerationParams::default(),
                    version: 0,
                    builtin: false,
                }
            }
        };
        if let Some(name) = update.name {
            let name = name.trim();
            if name.is_empty() || name.chars().count() > 100 || name.contains('\0') {
                return Err(RunError::InvalidRequest);
            }
            value.name = name.to_owned();
        }
        if value.name.is_empty() {
            return Err(RunError::InvalidRequest);
        }
        if let Some(model) = update.default_model_id {
            validate_model(write.connection(), workspace, model).await?;
            value.default_model_id = model;
        }
        if let Some(system_prompt) = update.system_prompt {
            value.system_prompt = system_prompt;
        }
        if let Some(params) = update.params {
            value.params = params;
        }
        let now = unix_time_millis().map_err(run_storage_error)?;
        value.version += 1;
        sqlx::query("INSERT INTO assistant_presets (id, workspace_id, name, system_prompt, default_model_id, params_json, version, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(id) DO UPDATE SET name = excluded.name, system_prompt = excluded.system_prompt, default_model_id = excluded.default_model_id, params_json = excluded.params_json, version = excluded.version, updated_at = excluded.updated_at")
            .bind(value.id.to_string()).bind(workspace.to_string()).bind(&value.name).bind(&value.system_prompt)
            .bind(value.default_model_id.map(|id| id.to_string())).bind(serde_json::to_string(&value.params).map_err(run_storage_error)?)
            .bind(value.version).bind(now).bind(now).execute(write.connection()).await.map_err(run_storage_error)?;
        bump_data_version(write.connection()).await?;
        write.commit().await.map_err(run_storage_error)?;
        Ok(value)
    }

    pub(crate) async fn remove_assistant_preset(
        &self,
        id: Uuid,
        version: i64,
    ) -> Result<(), RunError> {
        let workspace = self.workspace_info().id;
        if id == builtin_preset_id(workspace) {
            return Err(RunError::InvalidRequest);
        }
        let mut write = self.begin_write().await.map_err(run_storage_error)?;
        if preset(write.connection(), workspace, id).await?.version != version {
            return Err(RunError::VersionConflict);
        }
        sqlx::query("UPDATE conversations SET preset_id = NULL, version = version + 1, updated_at = ? WHERE workspace_id = ? AND preset_id = ?")
            .bind(unix_time_millis().map_err(run_storage_error)?).bind(workspace.to_string()).bind(id.to_string())
            .execute(write.connection()).await.map_err(run_storage_error)?;
        sqlx::query("DELETE FROM assistant_presets WHERE workspace_id = ? AND id = ?")
            .bind(workspace.to_string())
            .bind(id.to_string())
            .execute(write.connection())
            .await
            .map_err(run_storage_error)?;
        bump_data_version(write.connection()).await?;
        write.commit().await.map_err(run_storage_error)
    }

    pub(crate) async fn write_conversation_route(
        &self,
        id: Uuid,
        update: ConversationRouteUpdate,
    ) -> Result<ConversationRoute, RunError> {
        if update.expected_version < 1
            || (update.preset_id.flatten().is_some()
                && (update.model_id.is_some()
                    || update.system_prompt.is_some()
                    || update.params.is_some()))
            || update.history_turn_limit.is_some_and(|limit| limit > 256)
            || update
                .system_prompt
                .as_deref()
                .is_some_and(|text| !valid_text(text))
            || update.params.is_some_and(|params| !params.is_valid())
        {
            return Err(RunError::InvalidRequest);
        }
        let workspace = self.workspace_info().id;
        let mut write = self.begin_write().await.map_err(run_storage_error)?;
        let current = load_conversation(write.connection(), workspace, id)
            .await
            .map_err(workspace_error)?;
        if current.version != update.expected_version {
            return Err(RunError::VersionConflict);
        }
        if update.archived == Some(true) && current.active_run.is_some() {
            return Err(RunError::RunActive);
        }
        let row = sqlx::query("SELECT system_prompt, params_json, history_turn_limit FROM conversations WHERE workspace_id = ? AND id = ?")
            .bind(workspace.to_string()).bind(id.to_string()).fetch_optional(write.connection()).await
            .map_err(run_storage_error)?.ok_or(RunError::NotFound)?;
        let previous_model = current.model_id;
        let previous_preset = current.preset_id;
        let mut model_id = update.model_id.unwrap_or(previous_model);
        let preset_id = update.preset_id.unwrap_or(previous_preset);
        let old_prompt: String = row.try_get("system_prompt").map_err(run_storage_error)?;
        let old_params: String = row.try_get("params_json").map_err(run_storage_error)?;
        let old_limit: u32 = row
            .try_get("history_turn_limit")
            .map_err(run_storage_error)?;
        let mut system_prompt = update.system_prompt.unwrap_or_else(|| old_prompt.clone());
        let mut params_json = update
            .params
            .map(|params| serde_json::to_string(&params))
            .transpose()
            .map_err(run_storage_error)?
            .unwrap_or_else(|| old_params.clone());
        let applied = if let Some(preset_id) = update.preset_id.flatten() {
            let selected = preset(write.connection(), workspace, preset_id).await?;
            if let Some(default_model_id) = selected.default_model_id {
                model_id = Some(default_model_id);
            }
            system_prompt = selected.system_prompt;
            params_json = serde_json::to_string(&selected.params).map_err(run_storage_error)?;
            true
        } else {
            false
        };
        if model_id != previous_model {
            validate_model(write.connection(), workspace, model_id).await?;
        }
        let title = update
            .title
            .as_deref()
            .map(|title| clean_label(title, 200))
            .transpose()
            .map_err(workspace_error)?
            .unwrap_or(current.title.clone());
        let folder_id = update.folder_id.unwrap_or(current.folder_id);
        if folder_id != current.folder_id {
            require_folder(write.connection(), workspace, folder_id)
                .await
                .map_err(workspace_error)?;
        }
        let pinned = update.pinned.unwrap_or(current.pinned);
        let archived = update.archived.unwrap_or(current.archived);
        let history_limit = update.history_turn_limit.unwrap_or(old_limit);
        let changed = applied
            || model_id != previous_model
            || preset_id != previous_preset
            || folder_id != current.folder_id
            || pinned != current.pinned
            || archived != current.archived
            || update.title.is_some()
            || system_prompt != old_prompt
            || params_json != old_params
            || history_limit != old_limit;
        if changed {
            let now = unix_time_millis().map_err(run_storage_error)?;
            sqlx::query("UPDATE conversations SET model_id = ?, preset_id = ?, system_prompt = ?, params_json = ?, history_turn_limit = ?, title = ?, title_source = CASE WHEN ? THEN 'manual' ELSE title_source END, folder_id = ?, pinned = ?, archived_at = CASE WHEN ? THEN COALESCE(archived_at, ?) ELSE NULL END, version = version + 1, updated_at = ? WHERE id = ?")
                .bind(model_id.map(|id| id.to_string())).bind(preset_id.map(|id| id.to_string()))
                .bind(system_prompt).bind(params_json).bind(history_limit).bind(&title).bind(update.title.is_some())
                .bind(folder_id.map(|id| id.to_string())).bind(pinned).bind(archived).bind(now).bind(now)
                .bind(id.to_string()).execute(write.connection()).await.map_err(run_storage_error)?;
            if title != current.title {
                write_title_index(write.connection(), id, &title, current.last_activity_at)
                    .await
                    .map_err(workspace_error)?;
            }
            bump_data_version(write.connection()).await?;
        }
        let value = load_conversation(write.connection(), workspace, id)
            .await
            .map_err(workspace_error)?;
        write.commit().await.map_err(run_storage_error)?;
        Ok(value)
    }

    pub(crate) async fn read_chat_preferences(&self) -> Result<ChatPreferences, RunError> {
        let mut read = self.pool.acquire().await.map_err(run_storage_error)?;
        preferences(&mut read, self.workspace_info().id).await
    }

    pub(crate) async fn write_chat_preferences(
        &self,
        update: ChatPreferencesUpdate,
    ) -> Result<ChatPreferences, RunError> {
        if update
            .theme
            .as_deref()
            .is_some_and(|theme| !matches!(theme, "system" | "light" | "dark"))
            || update
                .send_shortcut
                .as_deref()
                .is_some_and(|shortcut| !matches!(shortcut, "enter" | "ctrl_enter"))
        {
            return Err(RunError::InvalidRequest);
        }
        let workspace = self.workspace_info().id;
        let mut write = self.begin_write().await.map_err(run_storage_error)?;
        let mut current = preferences(write.connection(), workspace).await?;
        if current.version != update.expected_version {
            return Err(RunError::VersionConflict);
        }
        let theme = update.theme.unwrap_or_else(|| current.theme.clone());
        let shortcut = update
            .send_shortcut
            .unwrap_or_else(|| current.send_shortcut.clone());
        if theme != current.theme || shortcut != current.send_shortcut {
            current.updated_at = unix_time_millis().map_err(run_storage_error)?;
            sqlx::query("UPDATE settings SET theme = ?, send_shortcut = ?, version = version + 1, updated_at = ? WHERE workspace_id = ?")
                .bind(&theme).bind(&shortcut).bind(current.updated_at).bind(workspace.to_string()).execute(write.connection()).await.map_err(run_storage_error)?;
            current.version += 1;
            current.theme = theme;
            current.send_shortcut = shortcut;
            bump_data_version(write.connection()).await?;
        }
        write.commit().await.map_err(run_storage_error)?;
        Ok(current)
    }
}

pub(crate) async fn clear_sent_draft(
    connection: &mut SqliteConnection,
    id: Uuid,
    version: i64,
    text: &str,
    now: i64,
) -> Result<(), RunError> {
    let id = id.to_string();
    if version == 0 {
        // A tombstone blocks late saves based on the initial empty draft.
        sqlx::query("INSERT INTO drafts (conversation_id, body, version, updated_at) VALUES (?, '', 1, ?) ON CONFLICT(conversation_id) DO NOTHING")
            .bind(id).bind(now).execute(connection).await.map_err(run_storage_error)?;
    } else {
        sqlx::query("UPDATE drafts SET body = '', version = version + 1, updated_at = ? WHERE conversation_id = ? AND version = ? AND body = ?")
            .bind(now).bind(id).bind(version).bind(text).execute(connection).await.map_err(run_storage_error)?;
    }
    Ok(())
}

async fn draft(
    connection: &mut SqliteConnection,
    workspace: Uuid,
    id: Uuid,
    include_archived: bool,
) -> Result<Draft, RunError> {
    let (body, version, updated_at) = sqlx::query_as::<_, (String, i64, Option<i64>)>("SELECT COALESCE(d.body, ''), COALESCE(d.version, 0), d.updated_at FROM conversations c LEFT JOIN drafts d ON d.conversation_id = c.id WHERE c.workspace_id = ? AND c.id = ? AND (? OR c.archived_at IS NULL)")
        .bind(workspace.to_string()).bind(id.to_string()).bind(include_archived).fetch_optional(connection).await.map_err(run_storage_error)?.ok_or(RunError::NotFound)?;
    Ok(Draft {
        conversation_id: id,
        body,
        version,
        updated_at,
    })
}

async fn preset(
    connection: &mut SqliteConnection,
    workspace: Uuid,
    id: Uuid,
) -> Result<AssistantPreset, RunError> {
    let query =
        format!("SELECT {PRESET_COLUMNS} FROM assistant_presets WHERE workspace_id = ? AND id = ?");
    let row = sqlx::query(&query)
        .bind(workspace.to_string())
        .bind(id.to_string())
        .fetch_optional(connection)
        .await
        .map_err(run_storage_error)?
        .ok_or(RunError::NotFound)?;
    preset_from_row(&row, workspace)
}

fn preset_from_row(row: &SqliteRow, workspace: Uuid) -> Result<AssistantPreset, RunError> {
    let id = Uuid::parse_str(row.try_get("id").map_err(run_storage_error)?)
        .map_err(run_storage_error)?;
    Ok(AssistantPreset {
        id,
        builtin: id == builtin_preset_id(workspace),
        name: row.try_get("name").map_err(run_storage_error)?,
        system_prompt: row.try_get("system_prompt").map_err(run_storage_error)?,
        params: serde_json::from_str(row.try_get("params_json").map_err(run_storage_error)?)
            .map_err(run_storage_error)?,
        version: row.try_get("version").map_err(run_storage_error)?,
        default_model_id: read_optional_id(row, "default_model_id")?,
    })
}

async fn preferences(
    connection: &mut SqliteConnection,
    workspace: Uuid,
) -> Result<ChatPreferences, RunError> {
    let row = sqlx::query("SELECT version, theme, send_shortcut, remote_enabled, default_model_id, updated_at FROM settings WHERE workspace_id = ?")
        .bind(workspace.to_string()).fetch_one(connection).await.map_err(run_storage_error)?;
    Ok(ChatPreferences {
        version: row.try_get("version").map_err(run_storage_error)?,
        theme: row.try_get("theme").map_err(run_storage_error)?,
        send_shortcut: row.try_get("send_shortcut").map_err(run_storage_error)?,
        remote_enabled: row.try_get("remote_enabled").map_err(run_storage_error)?,
        default_model_id: read_optional_id(&row, "default_model_id")?,
        updated_at: row.try_get("updated_at").map_err(run_storage_error)?,
    })
}

pub(crate) async fn validate_model(
    connection: &mut SqliteConnection,
    workspace: Uuid,
    model: Option<Uuid>,
) -> Result<(), RunError> {
    if let Some(model) = model {
        let valid = sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM models m JOIN providers p ON p.id = m.provider_id WHERE m.id = ? AND m.workspace_id = ? AND m.enabled = 1 AND m.archived_at IS NULL AND p.enabled = 1 AND p.archived_at IS NULL)")
            .bind(model.to_string()).bind(workspace.to_string()).fetch_one(connection).await.map_err(run_storage_error)?;
        if !valid {
            return Err(RunError::ModelUnavailable);
        }
    }
    Ok(())
}

fn valid_text(value: &str) -> bool {
    value.len() <= MAX_RUN_TEXT_BYTES && !value.contains('\0')
}

#[cfg(test)]
mod tests {
    use super::*;
    use anychat_core::{RunRequest, RunService, WorkspaceService};

    #[tokio::test]
    async fn send_clears_only_its_draft_and_replay_preserves_newer_edits() {
        let temporary = tempfile::tempdir().unwrap();
        let service = Infrastructure::open(temporary.path()).await.unwrap();
        let conversation = service
            .create_conversation_in(Default::default())
            .await
            .unwrap();
        let id = conversation.id;
        assert_eq!(service.get_draft(id).await.unwrap().version, 0);
        let save = |expected_version, body: &str| DraftUpdate {
            expected_version,
            body: body.into(),
        };
        let saved = service.save_draft(id, save(0, "保留空格 ")).await.unwrap();
        let request = RunRequest {
            kind: "send".into(),
            client_request_id: Uuid::new_v4(),
            expected_conversation_version: conversation.version,
            expected_provider_revision: None,
            expected_model_route_revision: None,
            model_id: None,
            draft_version: Some(saved.version),
            text: Some(saved.body),
            turn_id: None,
        };
        let first = service.accept_run(id, request.clone()).await.unwrap();
        let cleared = service.get_draft(id).await.unwrap();
        assert_eq!((cleared.version, cleared.body.as_str()), (2, ""));
        assert!(
            matches!(service.save_draft(id, save(1, "迟到的自动保存")).await,
            Err(RunError::DraftConflict(draft)) if draft.version == 2)
        );
        let latest = service
            .save_draft(id, save(2, "另一端的新草稿"))
            .await
            .unwrap();
        assert_eq!(
            service.accept_run(id, request).await.unwrap().run_id,
            first.run_id
        );
        assert_eq!(service.get_draft(id).await.unwrap().body, latest.body);
        service.stop_run(first.run_id).await.unwrap();
        let version = service.get_conversation_context(id).await.unwrap().version;
        let second = service
            .accept_run(
                id,
                RunRequest {
                    kind: "send".into(),
                    client_request_id: Uuid::new_v4(),
                    expected_conversation_version: version,
                    expected_provider_revision: None,
                    expected_model_route_revision: None,
                    model_id: None,
                    draft_version: Some(2),
                    text: Some("旧窗口发送".into()),
                    turn_id: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(service.get_draft(id).await.unwrap().body, latest.body);
        service.stop_run(second.run_id).await.unwrap();
        let empty = service
            .create_conversation_in(Default::default())
            .await
            .unwrap();
        let direct = service
            .accept_run(
                empty.id,
                RunRequest {
                    kind: "send".into(),
                    client_request_id: Uuid::new_v4(),
                    expected_conversation_version: empty.version,
                    expected_provider_revision: None,
                    expected_model_route_revision: None,
                    model_id: None,
                    draft_version: Some(0),
                    text: Some("未保存过".into()),
                    turn_id: None,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(service.save_draft(empty.id, save(0, "初始窗口")).await,
            Err(RunError::DraftConflict(draft)) if draft.version == 1 && draft.body.is_empty())
        );
        service.stop_run(direct.run_id).await.unwrap();
    }

    #[tokio::test]
    async fn applying_a_preset_copies_configuration_and_deletion_only_clears_its_reference() {
        let temporary = tempfile::tempdir().unwrap();
        let service = Infrastructure::open(temporary.path()).await.unwrap();
        assert!(service.list_presets().await.unwrap()[0].builtin);
        let conversation = service
            .create_conversation_in(Default::default())
            .await
            .unwrap();
        let initial = service
            .save_preset(
                None,
                PresetUpdate {
                    expected_version: None,
                    name: Some("文档助手".into()),
                    system_prompt: Some("简洁回答".into()),
                    default_model_id: None,
                    params: Some(GenerationParams {
                        max_output_tokens: Some(512),
                        temperature: Some(0.4),
                    }),
                },
            )
            .await
            .unwrap();
        service
            .set_conversation_route(
                conversation.id,
                ConversationRouteUpdate {
                    expected_version: conversation.version,
                    model_id: None,
                    preset_id: Some(Some(initial.id)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let modified = service
            .save_preset(
                Some(initial.id),
                PresetUpdate {
                    expected_version: Some(initial.version),
                    name: None,
                    system_prompt: Some("详细回答".into()),
                    default_model_id: None,
                    params: None,
                },
            )
            .await
            .unwrap();
        let context = service
            .get_conversation_context(conversation.id)
            .await
            .unwrap();
        assert_eq!(context.system_prompt, "简洁回答");
        assert_eq!(context.params.temperature, Some(0.4));
        service
            .delete_preset(initial.id, modified.version)
            .await
            .unwrap();
        assert_eq!(
            service
                .get_conversation(conversation.id)
                .await
                .unwrap()
                .preset_id,
            None
        );
        assert_eq!(
            service
                .get_conversation_context(conversation.id)
                .await
                .unwrap()
                .system_prompt,
            "简洁回答"
        );
    }
}
