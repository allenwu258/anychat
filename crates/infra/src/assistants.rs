use anychat_core::{
    Assistant, AssistantCreate, AssistantModelUpdate, AssistantSummary, AssistantUpdate,
    WorkspaceError,
};
use sqlx::{sqlite::SqliteRow, Row, SqliteConnection};
use uuid::Uuid;

use crate::{
    chat::{preset, valid_text},
    runs::bump_data_version,
    unix_time_millis,
    workspace::{clean_label, name_key, storage},
    Infrastructure,
};

pub(crate) const COLUMNS: &str =
    "id, name, model_id, model_revision, version, is_default, legacy_path_json";

impl Infrastructure {
    pub(crate) async fn insert_assistant(
        &self,
        input: AssistantCreate,
    ) -> Result<Assistant, WorkspaceError> {
        let name = clean_label(&input.name, 100)?;
        let workspace = self.workspace_info().id;
        let mut write = self.begin_write().await.map_err(storage)?;
        let template =
            match input.preset_id {
                Some(id) => Some(preset(write.connection(), workspace, id).await.map_err(
                    |error| match error {
                        anychat_core::RunError::NotFound => WorkspaceError::NotFound,
                        other => storage(other),
                    },
                )?),
                None => None,
            };
        let system_prompt = input.system_prompt.unwrap_or_else(|| {
            template
                .as_ref()
                .map(|value| value.system_prompt.clone())
                .unwrap_or_default()
        });
        if !valid_text(&system_prompt) {
            return Err(WorkspaceError::InvalidInput);
        }
        let params = template
            .as_ref()
            .map(|value| value.params)
            .unwrap_or_default();
        let model_id = input
            .model_id
            .unwrap_or_else(|| template.and_then(|value| value.default_model_id));
        validate_assistant_model(write.connection(), workspace, model_id).await?;
        let id = Uuid::new_v4();
        let now = unix_time_millis().map_err(storage)?;
        sqlx::query("INSERT INTO assistants (id, workspace_id, name, name_key, system_prompt, params_json, model_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(id.to_string()).bind(workspace.to_string()).bind(&name).bind(name_key(&name))
            .bind(&system_prompt).bind(serde_json::to_string(&params).map_err(storage)?).bind(model_id.map(|value| value.to_string())).bind(now).bind(now)
            .execute(write.connection()).await.map_err(storage)?;
        let result = load_assistant(write.connection(), workspace, id).await?;
        bump_data_version(write.connection())
            .await
            .map_err(storage)?;
        write.commit().await.map_err(storage)?;
        Ok(result)
    }

    pub(crate) async fn edit_assistant(
        &self,
        id: Uuid,
        input: AssistantUpdate,
    ) -> Result<Assistant, WorkspaceError> {
        let workspace = self.workspace_info().id;
        let mut write = self.begin_write().await.map_err(storage)?;
        let current = load_assistant(write.connection(), workspace, id).await?;
        if current.summary.version != input.expected_version {
            return Err(WorkspaceError::VersionConflict);
        }
        let name = input
            .name
            .as_deref()
            .map(|name| clean_label(name, 100))
            .transpose()?
            .unwrap_or_else(|| current.summary.name.clone());
        let system_prompt = input
            .system_prompt
            .unwrap_or_else(|| current.system_prompt.clone());
        if !valid_text(&system_prompt) {
            return Err(WorkspaceError::InvalidInput);
        }
        if name == current.summary.name && system_prompt == current.system_prompt {
            return Ok(current);
        }
        let now = unix_time_millis().map_err(storage)?;
        sqlx::query("UPDATE assistants SET name = ?, name_key = ?, system_prompt = ?, version = version + 1, updated_at = ? WHERE id = ?")
            .bind(&name).bind(name_key(&name)).bind(system_prompt).bind(now).bind(id.to_string())
            .execute(write.connection()).await.map_err(storage)?;
        let result = load_assistant(write.connection(), workspace, id).await?;
        bump_data_version(write.connection())
            .await
            .map_err(storage)?;
        write.commit().await.map_err(storage)?;
        Ok(result)
    }

    pub(crate) async fn change_assistant_model(
        &self,
        id: Uuid,
        input: AssistantModelUpdate,
    ) -> Result<AssistantSummary, WorkspaceError> {
        let workspace = self.workspace_info().id;
        let mut write = self.begin_write().await.map_err(storage)?;
        let current = load_assistant(write.connection(), workspace, id).await?;
        if current.summary.model_revision != input.expected_model_revision {
            return Err(WorkspaceError::VersionConflict);
        }
        if current.summary.model_id == input.model_id {
            return Ok(current.summary);
        }
        validate_assistant_model(write.connection(), workspace, input.model_id).await?;
        let now = unix_time_millis().map_err(storage)?;
        sqlx::query("UPDATE assistants SET model_id = ?, model_revision = model_revision + 1, version = version + 1, updated_at = ? WHERE id = ?")
            .bind(input.model_id.map(|value| value.to_string())).bind(now).bind(id.to_string())
            .execute(write.connection()).await.map_err(storage)?;
        let result = load_assistant(write.connection(), workspace, id)
            .await?
            .summary;
        bump_data_version(write.connection())
            .await
            .map_err(storage)?;
        write.commit().await.map_err(storage)?;
        Ok(result)
    }
}

pub(crate) async fn default_assistant_id(
    connection: &mut SqliteConnection,
    workspace: Uuid,
) -> Result<Uuid, WorkspaceError> {
    let id: String =
        sqlx::query_scalar("SELECT id FROM assistants WHERE workspace_id = ? AND is_default = 1")
            .bind(workspace.to_string())
            .fetch_one(connection)
            .await
            .map_err(storage)?;
    Uuid::parse_str(&id).map_err(storage)
}

pub(crate) async fn load_assistant(
    connection: &mut SqliteConnection,
    workspace: Uuid,
    id: Uuid,
) -> Result<Assistant, WorkspaceError> {
    let row = sqlx::query(&format!(
        "SELECT {COLUMNS}, system_prompt, params_json FROM assistants WHERE workspace_id = ? AND id = ?"
    ))
    .bind(workspace.to_string())
    .bind(id.to_string())
    .fetch_optional(connection)
    .await
    .map_err(storage)?
    .ok_or(WorkspaceError::NotFound)?;
    Ok(Assistant {
        summary: assistant_summary(&row)?,
        system_prompt: row.try_get("system_prompt").map_err(storage)?,
        params: serde_json::from_str(row.try_get("params_json").map_err(storage)?)
            .map_err(storage)?,
    })
}

pub(crate) fn assistant_summary(row: &SqliteRow) -> Result<AssistantSummary, WorkspaceError> {
    let path: Option<String> = row.try_get("legacy_path_json").map_err(storage)?;
    let model: Option<String> = row.try_get("model_id").map_err(storage)?;
    Ok(AssistantSummary {
        id: Uuid::parse_str(row.try_get("id").map_err(storage)?).map_err(storage)?,
        name: row.try_get("name").map_err(storage)?,
        model_id: model
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(storage)?,
        model_revision: row.try_get("model_revision").map_err(storage)?,
        version: row.try_get("version").map_err(storage)?,
        is_default: row.try_get("is_default").map_err(storage)?,
        legacy_path: path
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(storage)?,
    })
}

async fn validate_assistant_model(
    connection: &mut SqliteConnection,
    workspace: Uuid,
    model: Option<Uuid>,
) -> Result<(), WorkspaceError> {
    let Some(id) = model else {
        return Ok(());
    };
    let valid: bool = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM models m JOIN providers p ON p.id = m.provider_id
            JOIN settings s ON s.workspace_id = m.workspace_id
            WHERE m.id = ? AND m.workspace_id = ? AND m.enabled = 1 AND m.archived_at IS NULL
            AND m.routing_state = 'ready' AND m.chat_mode IN ('supported', 'manual_unverified')
            AND p.enabled = 1 AND p.archived_at IS NULL
            AND (p.auth_kind = 'none' OR p.credential_slot_id IS NOT NULL)
            AND (p.connection_kind = 'local' OR (s.remote_enabled = 1 AND p.remote_consent_fingerprint IS NOT NULL))
        )",
    ).bind(id.to_string()).bind(workspace.to_string()).fetch_one(connection).await.map_err(storage)?;
    if valid {
        Ok(())
    } else {
        Err(WorkspaceError::ModelUnavailable)
    }
}
