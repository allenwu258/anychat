use anychat_core::{
    CatalogCandidate, CatalogRefreshResult, ModelRecord, ModelTokenLimits, ProviderCheckResult,
    ProviderError, ProviderRecord, ProviderService, ProviderSettings, ProviderWrite,
};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{unix_time_millis, Infrastructure};

use super::provider_transport::{
    list_models as list_upstream_models, normalize_base_url, prepare_chat, send_chat_probe,
    send_prepared_chat, ChatInput, OutputFragment, ProviderCall, ReasoningOptions, StreamDecoder,
    TransportError,
};

const PROVIDER_PROTOCOLS: [&str; 5] = [
    "openai_chat_completions",
    "openai_responses",
    "anthropic_messages",
    "gemini_generate_content",
    "ollama_chat",
];
const PROBE_OUTPUT_TOKENS: u32 = 64;

#[async_trait]
impl ProviderService for Infrastructure {
    async fn list_providers(&self) -> Result<Vec<ProviderRecord>, ProviderError> {
        let ids = sqlx::query_scalar::<_, String>(
            "SELECT id FROM providers WHERE workspace_id = ? AND archived_at IS NULL ORDER BY name COLLATE NOCASE, id",
        )
        .bind(self.workspace_info().id.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(provider_storage)?;
        let mut providers = Vec::with_capacity(ids.len());
        for id in ids {
            providers.push(self.provider_record(parse_uuid(&id)?).await?);
        }
        Ok(providers)
    }

    async fn create_provider(&self, value: ProviderWrite) -> Result<ProviderRecord, ProviderError> {
        let write = validate_provider_write(value)?;
        let id = Uuid::new_v4();
        let now = unix_time_millis().map_err(|error| ProviderError::Storage(error.to_string()))?;
        let mut transaction = self.begin_write().await.map_err(provider_storage)?;
        sqlx::query("INSERT INTO providers (id, workspace_id, preset_id, preset_version, name, protocol, base_url, connection_kind, auth_kind, compat_options_json, enabled, version, execution_revision, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, 1, ?, ?)")
            .bind(id.to_string())
            .bind(self.workspace_info().id.to_string())
            .bind(write.preset_id)
            .bind(write.preset_version)
            .bind(write.name)
            .bind(write.protocol)
            .bind(write.base_url)
            .bind(write.connection_kind)
            .bind(write.auth_kind)
            .bind(write.compat_options.to_string())
            .bind(i64::from(write.enabled))
            .bind(now)
            .bind(now)
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        bump_workspace_data_version(transaction.connection()).await?;
        transaction.commit().await.map_err(provider_storage)?;
        self.provider_record(id).await
    }

    async fn update_provider(
        &self,
        id: Uuid,
        expected_version: i64,
        value: ProviderWrite,
    ) -> Result<ProviderRecord, ProviderError> {
        let write = validate_provider_write(value)?;
        let current = self.load_provider(id).await?;
        if current.record.version != expected_version {
            return Err(ProviderError::VersionConflict);
        }
        let route_changed = current.record.protocol != write.protocol
            || current.record.base_url != write.base_url
            || current.record.connection_kind != write.connection_kind
            || current.record.auth_kind != write.auth_kind
            || current.record.enabled != write.enabled
            || ["includeUsage", "maxTokensField"]
                .into_iter()
                .any(|key| current.record.compat_options.get(key) != write.compat_options.get(key));
        let execution_changed =
            route_changed || current.record.compat_options != write.compat_options;
        let credential_binding_changed = current.record.protocol != write.protocol
            || current.record.base_url != write.base_url
            || current.record.auth_kind != write.auth_kind;
        let next_execution_revision =
            current.record.execution_revision + i64::from(execution_changed);
        let now = unix_time_millis().map_err(|error| ProviderError::Storage(error.to_string()))?;
        let mut transaction = self.begin_write().await.map_err(provider_storage)?;
        let consent_fingerprint = (!route_changed
            && write.connection_kind == "remote"
            && current.record.remote_confirmed)
            .then(|| {
                remote_fingerprint_for(&write.protocol, &write.base_url, next_execution_revision)
            });
        let result = sqlx::query("UPDATE providers SET name = ?, protocol = ?, base_url = ?, connection_kind = ?, auth_kind = ?, compat_options_json = ?, enabled = ?, remote_consent_fingerprint = ?, credential_slot_id = CASE WHEN ? THEN NULL ELSE credential_slot_id END, version = version + 1, execution_revision = ?, updated_at = ? WHERE id = ? AND version = ? AND archived_at IS NULL")
            .bind(write.name)
            .bind(write.protocol)
            .bind(write.base_url)
            .bind(write.connection_kind)
            .bind(write.auth_kind)
            .bind(write.compat_options.to_string())
            .bind(i64::from(write.enabled))
            .bind(consent_fingerprint)
            .bind(credential_binding_changed)
            .bind(next_execution_revision)
            .bind(now)
            .bind(id.to_string())
            .bind(expected_version)
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        if result.rows_affected() == 0 {
            return Err(ProviderError::VersionConflict);
        }
        if credential_binding_changed {
            if let Some(slot_id) = current.credential_slot_id {
                mark_credential_for_cleanup(transaction.connection(), slot_id, now).await?;
            }
        }
        if route_changed {
            sqlx::query("UPDATE models SET routing_state = 'needs_review', route_revision = route_revision + 1, version = version + 1, updated_at = ? WHERE provider_id = ? AND archived_at IS NULL")
                .bind(now)
                .bind(id.to_string())
                .execute(transaction.connection())
                .await
                .map_err(provider_storage)?;
        }
        bump_workspace_data_version(transaction.connection()).await?;
        transaction.commit().await.map_err(provider_storage)?;
        if credential_binding_changed {
            self.clean_queued_credentials(id).await;
        }
        if execution_changed || !write.enabled {
            self.cancel_provider_runs(id).await;
        }
        self.provider_record(id).await
    }

    async fn delete_provider(&self, id: Uuid, expected_version: i64) -> Result<(), ProviderError> {
        let current = self.load_provider(id).await?;
        if current.record.version != expected_version {
            return Err(ProviderError::VersionConflict);
        }
        let now = unix_time_millis().map_err(|error| ProviderError::Storage(error.to_string()))?;
        let mut transaction = self.begin_write().await.map_err(provider_storage)?;
        let result = sqlx::query("UPDATE providers SET archived_at = ?, enabled = 0, remote_consent_fingerprint = NULL, version = version + 1, execution_revision = execution_revision + 1, updated_at = ? WHERE id = ? AND version = ? AND archived_at IS NULL")
            .bind(now)
            .bind(now)
            .bind(id.to_string())
            .bind(expected_version)
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        if result.rows_affected() == 0 {
            return Err(ProviderError::VersionConflict);
        }
        sqlx::query("UPDATE providers SET credential_slot_id = NULL WHERE id = ?")
            .bind(id.to_string())
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        sqlx::query("UPDATE models SET enabled = 0, archived_at = ?, version = version + 1, route_revision = route_revision + 1, updated_at = ? WHERE provider_id = ? AND archived_at IS NULL")
            .bind(now)
            .bind(now)
            .bind(id.to_string())
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        sqlx::query("UPDATE settings SET default_model_id = NULL, version = version + 1, updated_at = ? WHERE default_model_id IN (SELECT id FROM models WHERE provider_id = ?)")
            .bind(now)
            .bind(id.to_string())
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        queue_provider_credentials(transaction.connection(), id, now).await?;
        bump_workspace_data_version(transaction.connection()).await?;
        transaction.commit().await.map_err(provider_storage)?;
        self.cancel_provider_runs(id).await;
        self.clean_queued_credentials(id).await;
        Ok(())
    }

    async fn put_credential(
        &self,
        id: Uuid,
        expected_version: i64,
        secret: String,
    ) -> Result<ProviderRecord, ProviderError> {
        let secret = secret.trim();
        if secret.is_empty()
            || secret.len() > 8 * 1024
            || secret.bytes().any(|byte| byte.is_ascii_control())
        {
            return Err(ProviderError::InvalidInput);
        }
        let current = self.load_provider(id).await?;
        if current.record.version != expected_version {
            return Err(ProviderError::VersionConflict);
        }
        if current.record.auth_kind == "none" {
            return Err(ProviderError::InvalidInput);
        }
        let slot_id = Uuid::new_v4();
        let binding = credential_binding(&current.record);
        let now = unix_time_millis().map_err(|error| ProviderError::Storage(error.to_string()))?;
        let mut transaction = self.begin_write().await.map_err(provider_storage)?;
        sqlx::query("INSERT INTO credential_slots (id, provider_id, binding_fingerprint, status, created_at, changed_at) VALUES (?, ?, ?, 'pending', ?, ?)")
            .bind(slot_id.to_string())
            .bind(id.to_string())
            .bind(binding)
            .bind(now)
            .bind(now)
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        transaction.commit().await.map_err(provider_storage)?;
        let switched = self
            .activate_credential(
                id,
                expected_version,
                slot_id,
                current.credential_slot_id,
                now,
                secret,
            )
            .await;
        if let Err(error) = switched {
            if self.remove_credential(slot_id) {
                let _ =
                    sqlx::query("DELETE FROM credential_slots WHERE id = ? AND status = 'pending'")
                        .bind(slot_id.to_string())
                        .execute(&self.pool)
                        .await;
            }
            return Err(error);
        }
        self.cancel_provider_runs(id).await;
        self.clean_queued_credentials(id).await;
        self.provider_record(id).await
    }

    async fn clear_credential(
        &self,
        id: Uuid,
        expected_version: i64,
    ) -> Result<ProviderRecord, ProviderError> {
        let current = self.load_provider(id).await?;
        if current.record.version != expected_version {
            return Err(ProviderError::VersionConflict);
        }
        let now = current_time()?;
        let mut transaction = self.begin_write().await.map_err(provider_storage)?;
        if let Some(slot_id) = current.credential_slot_id {
            mark_credential_for_cleanup(transaction.connection(), slot_id, now).await?;
        }
        let result = sqlx::query("UPDATE providers SET credential_slot_id = NULL, remote_consent_fingerprint = NULL, version = version + 1, execution_revision = execution_revision + 1, updated_at = ? WHERE id = ? AND version = ? AND archived_at IS NULL")
            .bind(now)
            .bind(id.to_string())
            .bind(expected_version)
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        if result.rows_affected() == 0 {
            return Err(ProviderError::VersionConflict);
        }
        bump_workspace_data_version(transaction.connection()).await?;
        transaction.commit().await.map_err(provider_storage)?;
        self.cancel_provider_runs(id).await;
        self.clean_queued_credentials(id).await;
        self.provider_record(id).await
    }

    async fn confirm_remote(
        &self,
        id: Uuid,
        expected_execution_revision: i64,
    ) -> Result<ProviderRecord, ProviderError> {
        let current = self.load_provider(id).await?;
        if current.record.execution_revision != expected_execution_revision {
            return Err(ProviderError::VersionConflict);
        }
        if current.record.connection_kind != "remote" {
            return Err(ProviderError::InvalidInput);
        }
        let mut transaction = self.begin_write().await.map_err(provider_storage)?;
        let remote_enabled = sqlx::query_scalar::<_, i64>(
            "SELECT remote_enabled FROM settings WHERE workspace_id = ?",
        )
        .bind(self.workspace_info().id.to_string())
        .fetch_one(transaction.connection())
        .await
        .map_err(provider_storage)?;
        if remote_enabled == 0 {
            return Err(ProviderError::RemoteDisabled);
        }
        let fingerprint = remote_fingerprint(&current.record);
        let now = unix_time_millis().map_err(|error| ProviderError::Storage(error.to_string()))?;
        let result = sqlx::query("UPDATE providers SET remote_consent_fingerprint = ?, version = version + 1, updated_at = ? WHERE id = ? AND execution_revision = ? AND archived_at IS NULL")
            .bind(fingerprint)
            .bind(now)
            .bind(id.to_string())
            .bind(expected_execution_revision)
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        if result.rows_affected() == 0 {
            return Err(ProviderError::VersionConflict);
        }
        bump_workspace_data_version(transaction.connection()).await?;
        transaction.commit().await.map_err(provider_storage)?;
        self.provider_record(id).await
    }

    async fn set_remote_enabled(&self, enabled: bool) -> Result<(), ProviderError> {
        let now = unix_time_millis().map_err(|error| ProviderError::Storage(error.to_string()))?;
        let mut transaction = self.begin_write().await.map_err(provider_storage)?;
        sqlx::query("UPDATE settings SET remote_enabled = ?, version = version + 1, updated_at = ? WHERE workspace_id = ?")
            .bind(i64::from(enabled))
            .bind(now)
            .bind(self.workspace_info().id.to_string())
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        if !enabled {
            sqlx::query("UPDATE providers SET remote_consent_fingerprint = NULL, version = version + 1, execution_revision = execution_revision + 1, updated_at = ? WHERE workspace_id = ? AND connection_kind = 'remote' AND archived_at IS NULL AND remote_consent_fingerprint IS NOT NULL")
                .bind(now)
                .bind(self.workspace_info().id.to_string())
                .execute(transaction.connection())
                .await
                .map_err(provider_storage)?;
        }
        bump_workspace_data_version(transaction.connection()).await?;
        transaction.commit().await.map_err(provider_storage)?;
        if !enabled {
            let ids = sqlx::query_scalar::<_, String>(
                "SELECT id FROM providers WHERE workspace_id = ? AND connection_kind = 'remote'",
            )
            .bind(self.workspace_info().id.to_string())
            .fetch_all(&self.pool)
            .await
            .map_err(provider_storage)?;
            for id in ids {
                if let Ok(id) = Uuid::parse_str(&id) {
                    self.cancel_provider_runs(id).await;
                }
            }
        }
        Ok(())
    }

    async fn provider_settings(&self) -> Result<ProviderSettings, ProviderError> {
        let row = sqlx::query(
            "SELECT remote_enabled, default_model_id FROM settings WHERE workspace_id = ?",
        )
        .bind(self.workspace_info().id.to_string())
        .fetch_one(&self.pool)
        .await
        .map_err(provider_storage)?;
        let default_model_id: Option<String> = row.try_get(1).map_err(provider_storage)?;
        Ok(ProviderSettings {
            remote_enabled: row.try_get::<i64, _>(0).map_err(provider_storage)? != 0,
            default_model_id: default_model_id.as_deref().map(parse_uuid).transpose()?,
        })
    }

    async fn default_model_id(&self) -> Result<Option<Uuid>, ProviderError> {
        let value = sqlx::query_scalar::<_, Option<String>>(
            "SELECT default_model_id FROM settings WHERE workspace_id = ?",
        )
        .bind(self.workspace_info().id.to_string())
        .fetch_one(&self.pool)
        .await
        .map_err(provider_storage)?;
        value.map(|id| parse_uuid(&id)).transpose()
    }

    async fn set_default_model(&self, model_id: Option<Uuid>) -> Result<(), ProviderError> {
        let mut transaction = self.begin_write().await.map_err(provider_storage)?;
        if let Some(model_id) = model_id {
            let valid = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM models m JOIN providers p ON p.id = m.provider_id WHERE m.id = ? AND m.workspace_id = ? AND m.enabled = 1 AND m.archived_at IS NULL AND m.routing_state = 'ready' AND m.chat_mode IN ('supported', 'manual_unverified') AND p.enabled = 1 AND p.archived_at IS NULL")
                .bind(model_id.to_string())
                .bind(self.workspace_info().id.to_string())
                .fetch_one(transaction.connection())
                .await
                .map_err(provider_storage)?;
            if valid == 0 {
                return Err(ProviderError::NotFound);
            }
        }
        let now = unix_time_millis().map_err(|error| ProviderError::Storage(error.to_string()))?;
        sqlx::query("UPDATE settings SET default_model_id = ?, version = version + 1, updated_at = ? WHERE workspace_id = ?")
            .bind(model_id.map(|id| id.to_string()))
            .bind(now)
            .bind(self.workspace_info().id.to_string())
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        bump_workspace_data_version(transaction.connection()).await?;
        transaction.commit().await.map_err(provider_storage)
    }

    async fn list_models(&self, provider_id: Uuid) -> Result<Vec<ModelRecord>, ProviderError> {
        self.load_provider(provider_id).await?;
        let rows = sqlx::query("SELECT id, provider_id, upstream_id, display_name, alias, source, catalog_presence, routing_state, chat_mode, capabilities_json, enabled, version, route_revision FROM models WHERE provider_id = ? AND archived_at IS NULL ORDER BY display_name COLLATE NOCASE, upstream_id")
            .bind(provider_id.to_string())
            .fetch_all(&self.pool)
            .await
            .map_err(provider_storage)?;
        rows.iter().map(model_record).collect()
    }

    async fn add_model(
        &self,
        provider_id: Uuid,
        expected_provider_version: i64,
        upstream_id: String,
        display_name: String,
    ) -> Result<ModelRecord, ProviderError> {
        if upstream_id.trim().is_empty()
            || upstream_id.len() > 512
            || display_name.trim().is_empty()
            || display_name.len() > 256
        {
            return Err(ProviderError::InvalidInput);
        }
        let provider = self.load_provider(provider_id).await?;
        if provider.record.version != expected_provider_version {
            return Err(ProviderError::VersionConflict);
        }
        let upstream_id = if provider.record.protocol == "gemini_generate_content" {
            super::provider_transport::normalize_gemini_model_id(&upstream_id)
                .map_err(|_| ProviderError::InvalidInput)?
        } else {
            upstream_id.trim().to_owned()
        };
        let candidates = sqlx::query_scalar::<_, String>("SELECT items_json FROM provider_catalog_snapshots WHERE provider_id = ? AND execution_revision = ?")
            .bind(provider_id.to_string())
            .bind(provider.record.execution_revision)
            .fetch_optional(&self.pool)
            .await
            .map_err(provider_storage)?
            .and_then(|json| serde_json::from_str::<Vec<CatalogCandidate>>(&json).ok())
            .unwrap_or_default();
        let candidate = candidates
            .iter()
            .find(|candidate| candidate.upstream_id == upstream_id);
        let source = if candidate.is_some() {
            "discovered"
        } else {
            "manual"
        };
        let presence = if candidate.is_some() {
            "listed"
        } else {
            "unknown"
        };
        let capabilities = candidate
            .map(|candidate| candidate.capabilities.clone())
            .unwrap_or_else(|| json!({}));
        let id = Uuid::new_v4();
        let now = unix_time_millis().map_err(|error| ProviderError::Storage(error.to_string()))?;
        let mut transaction = self.begin_write().await.map_err(provider_storage)?;
        sqlx::query("INSERT INTO models (id, workspace_id, provider_id, upstream_id, display_name, source, catalog_presence, routing_state, chat_mode, capabilities_json, enabled, version, route_revision, created_at, updated_at) SELECT ?, workspace_id, ?, ?, ?, ?, ?, 'ready', 'manual_unverified', ?, 1, 1, 1, ?, ? FROM providers WHERE id = ? AND version = ? AND enabled = 1 AND archived_at IS NULL")
            .bind(id.to_string())
            .bind(provider_id.to_string())
            .bind(&upstream_id)
            .bind(display_name.trim())
            .bind(source)
            .bind(presence)
            .bind(capabilities.to_string())
            .bind(now)
            .bind(now)
            .bind(provider_id.to_string())
            .bind(expected_provider_version)
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        let stored = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM models WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(transaction.connection())
            .await
            .map_err(provider_storage)?;
        if stored == 0 {
            return Err(ProviderError::VersionConflict);
        }
        let has_default = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM settings WHERE workspace_id = ? AND default_model_id IS NOT NULL",
        )
        .bind(self.workspace_info().id.to_string())
        .fetch_one(transaction.connection())
        .await
        .map_err(provider_storage)?;
        if has_default == 0 {
            sqlx::query("UPDATE settings SET default_model_id = ?, version = version + 1, updated_at = ? WHERE workspace_id = ?")
                .bind(id.to_string())
                .bind(now)
                .bind(self.workspace_info().id.to_string())
                .execute(transaction.connection())
                .await
                .map_err(provider_storage)?;
        }
        bump_workspace_data_version(transaction.connection()).await?;
        transaction.commit().await.map_err(provider_storage)?;
        self.load_model(id).await
    }

    async fn update_model(
        &self,
        model_id: Uuid,
        expected_version: i64,
        alias: Option<String>,
        enabled: bool,
        chat_mode: String,
    ) -> Result<ModelRecord, ProviderError> {
        if alias.as_ref().is_some_and(|alias| alias.len() > 256)
            || !matches!(
                chat_mode.as_str(),
                "supported" | "manual_unverified" | "unsupported" | "unknown"
            )
        {
            return Err(ProviderError::InvalidInput);
        }
        let current = self.load_model(model_id).await?;
        if current.version != expected_version {
            return Err(ProviderError::VersionConflict);
        }
        let route_changed = current.enabled != enabled || current.chat_mode != chat_mode;
        let now = unix_time_millis().map_err(|error| ProviderError::Storage(error.to_string()))?;
        let mut transaction = self.begin_write().await.map_err(provider_storage)?;
        let result = sqlx::query("UPDATE models SET alias = ?, enabled = ?, chat_mode = ?, version = version + 1, route_revision = route_revision + ?, updated_at = ? WHERE id = ? AND version = ? AND archived_at IS NULL")
            .bind(alias.filter(|value| !value.trim().is_empty()))
            .bind(i64::from(enabled))
            .bind(chat_mode)
            .bind(i64::from(route_changed))
            .bind(now)
            .bind(model_id.to_string())
            .bind(expected_version)
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        if result.rows_affected() == 0 {
            return Err(ProviderError::VersionConflict);
        }
        if !enabled {
            sqlx::query("UPDATE settings SET default_model_id = NULL, version = version + 1, updated_at = ? WHERE default_model_id = ?")
                .bind(now)
                .bind(model_id.to_string())
                .execute(transaction.connection())
                .await
                .map_err(provider_storage)?;
        }
        bump_workspace_data_version(transaction.connection()).await?;
        transaction.commit().await.map_err(provider_storage)?;
        if route_changed {
            self.cancel_model_runs(model_id).await;
        }
        self.load_model(model_id).await
    }

    async fn delete_model(
        &self,
        model_id: Uuid,
        expected_version: i64,
    ) -> Result<(), ProviderError> {
        let current = self.load_model(model_id).await?;
        if current.version != expected_version {
            return Err(ProviderError::VersionConflict);
        }
        let now = unix_time_millis().map_err(|error| ProviderError::Storage(error.to_string()))?;
        let mut transaction = self.begin_write().await.map_err(provider_storage)?;
        let result = sqlx::query("UPDATE models SET archived_at = ?, enabled = 0, version = version + 1, route_revision = route_revision + 1, updated_at = ? WHERE id = ? AND version = ? AND archived_at IS NULL")
            .bind(now)
            .bind(now)
            .bind(model_id.to_string())
            .bind(expected_version)
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        if result.rows_affected() == 0 {
            return Err(ProviderError::VersionConflict);
        }
        sqlx::query("UPDATE settings SET default_model_id = NULL, version = version + 1, updated_at = ? WHERE default_model_id = ?")
            .bind(now)
            .bind(model_id.to_string())
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        bump_workspace_data_version(transaction.connection()).await?;
        transaction.commit().await.map_err(provider_storage)?;
        self.cancel_model_runs(model_id).await;
        Ok(())
    }

    async fn test_connection(
        &self,
        provider_id: Uuid,
    ) -> Result<ProviderCheckResult, ProviderError> {
        let call = self.provider_call(provider_id, None).await?;
        let cancellation = CancellationToken::new();
        let check = match self.credential_for_call(&call) {
            Err(_) => ProviderCheckResult {
                status: "failed".into(),
                checked_at: current_time()?,
                message: "请为此 Provider 配置凭据。".into(),
            },
            Ok(credential) => match list_upstream_models(
                &self.provider_http,
                &call,
                credential.as_deref(),
                &cancellation,
            )
            .await
            {
                Ok(models) => ProviderCheckResult {
                    status: "passed".into(),
                    checked_at: current_time()?,
                    message: format!("目录接口可访问，发现 {} 个模型。", models.len()),
                },
                Err(error) => ProviderCheckResult {
                    status: "failed".into(),
                    checked_at: current_time()?,
                    message: transport_message(&error),
                },
            },
        };
        let mut transaction = self.begin_write().await.map_err(provider_storage)?;
        save_check(transaction.connection(), &call, None, &check).await?;
        transaction.commit().await.map_err(provider_storage)?;
        Ok(check)
    }

    async fn refresh_models(
        &self,
        provider_id: Uuid,
    ) -> Result<CatalogRefreshResult, ProviderError> {
        let call = self.provider_call(provider_id, None).await?;
        let credential = self.credential_for_call(&call)?;
        let candidates = list_upstream_models(
            &self.provider_http,
            &call,
            credential.as_deref(),
            &CancellationToken::new(),
        )
        .await
        .map_err(|error| ProviderError::Upstream(transport_message(&error)))?;
        let fetched_at = current_time()?;
        let mut transaction = self.begin_write().await.map_err(provider_storage)?;
        let current_revision = sqlx::query_scalar::<_, i64>(
            "SELECT execution_revision FROM providers WHERE id = ? AND archived_at IS NULL",
        )
        .bind(provider_id.to_string())
        .fetch_optional(transaction.connection())
        .await
        .map_err(provider_storage)?
        .ok_or(ProviderError::NotFound)?;
        if current_revision != call.provider_revision {
            return Err(ProviderError::VersionConflict);
        }
        sqlx::query("INSERT INTO provider_catalog_snapshots (provider_id, execution_revision, fetched_at, items_json) VALUES (?, ?, ?, ?) ON CONFLICT(provider_id) DO UPDATE SET execution_revision = excluded.execution_revision, fetched_at = excluded.fetched_at, items_json = excluded.items_json")
            .bind(provider_id.to_string())
            .bind(call.provider_revision)
            .bind(fetched_at)
            .bind(serde_json::to_string(&candidates).map_err(|error| ProviderError::Storage(error.to_string()))?)
            .execute(transaction.connection())
            .await
            .map_err(provider_storage)?;
        let existing = sqlx::query("SELECT id, upstream_id, catalog_presence, capabilities_json, source FROM models WHERE provider_id = ? AND archived_at IS NULL")
            .bind(provider_id.to_string())
            .fetch_all(transaction.connection())
            .await
            .map_err(provider_storage)?;
        for row in existing {
            let model_id: String = row.try_get(0).map_err(provider_storage)?;
            let upstream_id: String = row.try_get(1).map_err(provider_storage)?;
            let old_presence: String = row.try_get(2).map_err(provider_storage)?;
            let old_capabilities: String = row.try_get(3).map_err(provider_storage)?;
            let source: String = row.try_get(4).map_err(provider_storage)?;
            let candidate = candidates
                .iter()
                .find(|candidate| candidate.upstream_id == upstream_id);
            let new_presence = if candidate.is_some() {
                "listed"
            } else if source == "manual" {
                "unknown"
            } else {
                "missing"
            };
            let capabilities = candidate
                .map(|candidate| candidate.capabilities.to_string())
                .unwrap_or(old_capabilities.clone());
            let capability_changed = candidate.is_some_and(|_| capabilities != old_capabilities);
            if old_presence != new_presence || capability_changed {
                sqlx::query("UPDATE models SET catalog_presence = ?, capabilities_json = ?, route_revision = route_revision + ?, version = version + 1, updated_at = ? WHERE id = ?")
                    .bind(new_presence)
                    .bind(capabilities)
                    .bind(i64::from(capability_changed))
                    .bind(fetched_at)
                    .bind(model_id)
                    .execute(transaction.connection())
                    .await
                    .map_err(provider_storage)?;
            }
        }
        bump_workspace_data_version(transaction.connection()).await?;
        transaction.commit().await.map_err(provider_storage)?;
        let models = self.list_models(provider_id).await?;
        Ok(CatalogRefreshResult {
            fetched_at,
            models,
            candidates,
        })
    }

    async fn test_model(&self, model_id: Uuid) -> Result<ProviderCheckResult, ProviderError> {
        let model = self.load_model(model_id).await?;
        let call = self
            .provider_call(model.provider_id, Some(model_id))
            .await?;
        let credential = self.credential_for_call(&call)?;
        let cancellation = CancellationToken::new();
        let result = async {
            let options = ReasoningOptions::parse(&call.protocol, &call.compat_options)
                .ok_or(TransportError::InvalidTarget)?;
            let default_limit =
                if options.requested() || call.compat_options.get("reasoningEffort").is_some() {
                    anychat_core::DEFAULT_OUTPUT_TOKENS
                } else {
                    PROBE_OUTPUT_TOKENS
                };
            let max_output_tokens = options
                .output_limit(None, call.token_limits)
                .map_err(|_| TransportError::InvalidTarget)?
                .unwrap_or(default_limit);
            let response = send_chat_probe(
                &self.provider_http,
                &call,
                credential.as_deref(),
                &ChatInput {
                    system_prompt: "只用简短中文回答。".into(),
                    current_user: "请回复：连接成功".into(),
                    history: Vec::new(),
                    max_output_tokens: Some(max_output_tokens),
                    temperature: None,
                },
                &cancellation,
            )
            .await?;
            let mut stream = response.bytes_stream();
            let mut decoder = StreamDecoder::new(&call.protocol, options);
            while let Some(chunk) = tokio::select! {
                _ = cancellation.cancelled() => return Err(TransportError::Cancelled),
                chunk = stream.next() => chunk,
            } {
                let chunk = chunk.map_err(|error| {
                    if error.is_timeout() {
                        TransportError::Timeout
                    } else {
                        TransportError::Network
                    }
                })?;
                decoder.push(&chunk);
                if let Some(error) = decoder.take_frame_error() {
                    return Err(error);
                }
            }
            decoder.finish().1?;
            Ok::<(), TransportError>(())
        }
        .await;
        let check = match result {
            Ok(()) => ProviderCheckResult {
                status: "passed".into(),
                checked_at: current_time()?,
                message: "模型文本生成探针通过。".into(),
            },
            Err(error) => ProviderCheckResult {
                status: "failed".into(),
                checked_at: current_time()?,
                message: transport_message(&error),
            },
        };
        let mut transaction = self.begin_write().await.map_err(provider_storage)?;
        let mut route_revision = call.model_route_revision;
        let consent = call.remote_confirmed.then(|| {
            remote_fingerprint_for(&call.protocol, &call.base_url, call.provider_revision)
        });
        let still_current = sqlx::query_scalar::<_, i64>("SELECT EXISTS(SELECT 1 FROM models m JOIN providers p ON p.id = m.provider_id JOIN settings s ON s.workspace_id = p.workspace_id WHERE m.id = ? AND m.route_revision = ? AND m.enabled = 1 AND m.archived_at IS NULL AND p.execution_revision = ? AND p.archived_at IS NULL AND (p.connection_kind = 'local' OR (s.remote_enabled = 1 AND p.remote_consent_fingerprint = ?)))")
            .bind(&call.model_id).bind(route_revision).bind(call.provider_revision).bind(consent)
            .fetch_one(transaction.connection()).await.map_err(provider_storage)? != 0;
        if still_current && check.status == "passed" {
            let update = sqlx::query("UPDATE models SET chat_mode = 'supported', routing_state = 'ready', route_revision = route_revision + 1, version = version + 1, updated_at = ? WHERE id = ? AND (chat_mode <> 'supported' OR routing_state <> 'ready')")
                .bind(check.checked_at).bind(&call.model_id)
                .execute(transaction.connection()).await.map_err(provider_storage)?;
            route_revision += update.rows_affected() as i64;
            if update.rows_affected() != 0 {
                bump_workspace_data_version(transaction.connection()).await?;
            }
        }
        save_check(
            transaction.connection(),
            &call,
            Some(route_revision),
            &check,
        )
        .await?;
        transaction.commit().await.map_err(provider_storage)?;
        if !still_current {
            return Err(ProviderError::VersionConflict);
        }
        Ok(check)
    }
}

#[derive(Debug)]
struct StoredProvider {
    record: ProviderRecord,
    credential_slot_id: Option<Uuid>,
}

impl Infrastructure {
    async fn activate_credential(
        &self,
        id: Uuid,
        expected_version: i64,
        slot_id: Uuid,
        old_slot: Option<Uuid>,
        now: i64,
        secret: &str,
    ) -> Result<(), ProviderError> {
        let mut transaction = self.begin_write().await.map_err(provider_storage)?;
        let result = sqlx::query("UPDATE providers SET credential_slot_id = ?, remote_consent_fingerprint = NULL, version = version + 1, execution_revision = execution_revision + 1, updated_at = ? WHERE id = ? AND version = ? AND archived_at IS NULL")
            .bind(slot_id.to_string()).bind(now).bind(id.to_string()).bind(expected_version)
            .execute(transaction.connection()).await.map_err(provider_storage)?;
        if result.rows_affected() == 0 {
            return Err(ProviderError::VersionConflict);
        }
        if let Some(old_slot) = old_slot {
            mark_credential_for_cleanup(transaction.connection(), old_slot, now).await?;
        }
        let result = sqlx::query("UPDATE credential_slots SET status = 'active', changed_at = ? WHERE id = ? AND provider_id = ? AND status = 'pending'")
            .bind(now).bind(slot_id.to_string()).bind(id.to_string())
            .execute(transaction.connection()).await.map_err(provider_storage)?;
        if result.rows_affected() == 0 {
            return Err(ProviderError::VersionConflict);
        }
        bump_workspace_data_version(transaction.connection()).await?;
        self.store_credential(slot_id, secret);
        transaction.commit().await.map_err(provider_storage)
    }

    pub(crate) async fn clean_startup_credential_queue(&self) {
        if let (Ok(now), Ok(mut transaction)) = (current_time(), self.begin_write().await) {
            let pending = sqlx::query_scalar::<_, String>(
                "SELECT id FROM credential_slots WHERE status = 'pending'",
            )
            .fetch_all(transaction.connection())
            .await
            .unwrap_or_default();
            for slot_id in pending
                .into_iter()
                .filter_map(|id| Uuid::parse_str(&id).ok())
            {
                let _ = mark_credential_for_cleanup(transaction.connection(), slot_id, now).await;
            }
            let _ = transaction.commit().await;
        }
        let provider_ids = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT provider_id FROM credential_slots WHERE status = 'delete_pending'",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        for provider_id in provider_ids {
            if let Ok(provider_id) = Uuid::parse_str(&provider_id) {
                self.clean_queued_credentials(provider_id).await;
            }
        }
        self.clean_orphaned_credentials().await;
    }

    pub(crate) async fn clean_orphaned_credentials(&self) {
        let Ok(slots) = sqlx::query_scalar::<_, String>(
            "SELECT slot_id FROM credential_cleanup WHERE slot_id NOT IN (SELECT id FROM credential_slots)",
        )
        .fetch_all(&self.pool)
        .await else {
            return;
        };
        for slot in slots {
            if Uuid::parse_str(&slot).is_ok_and(|id| self.remove_credential(id)) {
                if let Ok(mut write) = self.begin_write().await {
                    if sqlx::query("DELETE FROM credential_cleanup WHERE slot_id = ? AND slot_id NOT IN (SELECT id FROM credential_slots)")
                        .bind(slot)
                        .execute(write.connection())
                        .await
                        .is_ok()
                    {
                        let _ = write.commit().await;
                    }
                }
            }
        }
    }

    async fn load_provider(&self, id: Uuid) -> Result<StoredProvider, ProviderError> {
        let row = sqlx::query("SELECT id, preset_id, name, protocol, base_url, connection_kind, auth_kind, credential_slot_id, enabled, version, execution_revision, remote_consent_fingerprint, compat_options_json FROM providers WHERE id = ? AND workspace_id = ? AND archived_at IS NULL")
            .bind(id.to_string())
            .bind(self.workspace_info().id.to_string())
            .fetch_optional(&self.pool)
            .await
            .map_err(provider_storage)?
            .ok_or(ProviderError::NotFound)?;
        let slot = row
            .try_get::<Option<String>, _>(7)
            .map_err(provider_storage)?;
        let credential_slot_id = slot.as_deref().map(parse_uuid).transpose()?;
        let compat_options: String = row.try_get(12).map_err(provider_storage)?;
        let execution_revision: i64 = row.try_get(10).map_err(provider_storage)?;
        let last_check = sqlx::query("SELECT status, checked_at, result_json FROM provider_checks WHERE provider_id = ? AND kind = 'connection' AND execution_revision = ? ORDER BY checked_at DESC, id DESC LIMIT 1")
            .bind(id.to_string())
            .bind(execution_revision)
            .fetch_optional(&self.pool)
            .await
            .map_err(provider_storage)?
            .map(|check| {
                let status: String = check.try_get(0).map_err(provider_storage)?;
                let checked_at: i64 = check.try_get(1).map_err(provider_storage)?;
                let result: String = check.try_get(2).map_err(provider_storage)?;
                let message = serde_json::from_str::<Value>(&result).ok().and_then(|value| value.get("message").and_then(Value::as_str).map(str::to_owned)).unwrap_or_default();
                Ok::<ProviderCheckResult, ProviderError>(ProviderCheckResult { status, checked_at, message })
            })
            .transpose()?;
        let credential_status = match credential_slot_id {
            None if row.try_get::<String, _>(6).map_err(provider_storage)? == "none" => {
                "not_required".to_owned()
            }
            None => "missing".to_owned(),
            Some(slot) => self
                .credential_for_slot(slot)
                .map(|(_, persistent)| {
                    if persistent {
                        "configured"
                    } else {
                        "session_only"
                    }
                })
                .unwrap_or("missing")
                .to_owned(),
        };
        let remote_fingerprint = row
            .try_get::<Option<String>, _>(11)
            .map_err(provider_storage)?;
        let protocol: String = row.try_get(3).map_err(provider_storage)?;
        let base_url: String = row.try_get(4).map_err(provider_storage)?;
        let connection_kind: String = row.try_get(5).map_err(provider_storage)?;
        let remote_confirmed = remote_fingerprint.as_deref().is_some_and(|fingerprint| {
            fingerprint == remote_fingerprint_for(&protocol, &base_url, execution_revision)
        });
        let record = ProviderRecord {
            id: parse_uuid(&row.try_get::<String, _>(0).map_err(provider_storage)?)?,
            preset_id: row.try_get(1).map_err(provider_storage)?,
            name: row.try_get(2).map_err(provider_storage)?,
            protocol,
            base_url: base_url.clone(),
            connection_kind: connection_kind.clone(),
            auth_kind: row.try_get(6).map_err(provider_storage)?,
            credential_status,
            enabled: row.try_get::<i64, _>(8).map_err(provider_storage)? != 0,
            version: row.try_get(9).map_err(provider_storage)?,
            execution_revision,
            remote_confirmed,
            compat_options: serde_json::from_str(&compat_options).unwrap_or_else(|_| json!({})),
            last_check,
        };
        Ok(StoredProvider {
            record,
            credential_slot_id,
        })
    }

    async fn provider_record(&self, id: Uuid) -> Result<ProviderRecord, ProviderError> {
        Ok(self.load_provider(id).await?.record)
    }

    async fn load_model(&self, id: Uuid) -> Result<ModelRecord, ProviderError> {
        let row = sqlx::query("SELECT id, provider_id, upstream_id, display_name, alias, source, catalog_presence, routing_state, chat_mode, capabilities_json, enabled, version, route_revision FROM models WHERE id = ? AND workspace_id = ? AND archived_at IS NULL")
            .bind(id.to_string())
            .bind(self.workspace_info().id.to_string())
            .fetch_optional(&self.pool)
            .await
            .map_err(provider_storage)?
            .ok_or(ProviderError::NotFound)?;
        model_record(&row)
    }

    async fn provider_call(
        &self,
        provider_id: Uuid,
        model_id: Option<Uuid>,
    ) -> Result<ProviderCall, ProviderError> {
        let requested_model_id = model_id.map(|id| id.to_string());
        let row = sqlx::query("SELECT p.id, m.id, m.upstream_id, p.name, COALESCE(m.alias, m.display_name), p.protocol, p.base_url, p.connection_kind, p.auth_kind, p.credential_slot_id, p.execution_revision, m.route_revision, p.remote_consent_fingerprint, p.compat_options_json, p.enabled, m.enabled, m.routing_state, m.chat_mode, m.capabilities_json FROM providers p LEFT JOIN models m ON m.provider_id = p.id AND m.archived_at IS NULL AND (? IS NULL OR m.id = ?) WHERE p.id = ? AND p.workspace_id = ? AND p.archived_at IS NULL ORDER BY m.enabled DESC LIMIT 1")
            .bind(&requested_model_id)
            .bind(&requested_model_id)
            .bind(provider_id.to_string())
            .bind(self.workspace_info().id.to_string())
            .fetch_optional(&self.pool)
            .await
            .map_err(provider_storage)?
            .ok_or(ProviderError::NotFound)?;
        if row.try_get::<i64, _>(14).map_err(provider_storage)? == 0 {
            return Err(ProviderError::NotFound);
        }
        let model_id: Option<String> = row.try_get(1).map_err(provider_storage)?;
        if requested_model_id.is_some() && model_id.is_none() {
            return Err(ProviderError::NotFound);
        }
        if requested_model_id.is_some()
            && (row.try_get::<i64, _>(15).map_err(provider_storage)? == 0
                || row.try_get::<String, _>(17).map_err(provider_storage)? == "unsupported")
        {
            return Err(ProviderError::NotFound);
        }
        let protocol: String = row.try_get(5).map_err(provider_storage)?;
        let base_url: String = row.try_get(6).map_err(provider_storage)?;
        let connection_kind: String = row.try_get(7).map_err(provider_storage)?;
        let provider_revision: i64 = row.try_get(10).map_err(provider_storage)?;
        let remote_fingerprint: Option<String> = row.try_get(12).map_err(provider_storage)?;
        let remote_confirmed = remote_fingerprint.as_deref().is_some_and(|fingerprint| {
            fingerprint == remote_fingerprint_for(&protocol, &base_url, provider_revision)
        });
        if connection_kind == "remote" {
            let remote_enabled = sqlx::query_scalar::<_, i64>(
                "SELECT remote_enabled FROM settings WHERE workspace_id = ?",
            )
            .bind(self.workspace_info().id.to_string())
            .fetch_one(&self.pool)
            .await
            .map_err(provider_storage)?;
            if remote_enabled == 0 {
                return Err(ProviderError::RemoteDisabled);
            }
            if !remote_confirmed {
                return Err(ProviderError::RemoteConfirmationRequired);
            }
        }
        Ok(ProviderCall {
            provider_id: row.try_get(0).map_err(provider_storage)?,
            model_id: model_id.unwrap_or_default(),
            upstream_model_id: row
                .try_get::<Option<String>, _>(2)
                .map_err(provider_storage)?
                .unwrap_or_default(),
            provider_name: row.try_get(3).map_err(provider_storage)?,
            model_name: row
                .try_get::<Option<String>, _>(4)
                .map_err(provider_storage)?
                .unwrap_or_default(),
            protocol,
            base_url,
            connection_kind,
            auth_kind: row.try_get(8).map_err(provider_storage)?,
            credential_slot_id: row.try_get(9).map_err(provider_storage)?,
            provider_revision,
            model_route_revision: row
                .try_get::<Option<i64>, _>(11)
                .map_err(provider_storage)?
                .unwrap_or_default(),
            remote_confirmed,
            token_limits: row
                .try_get::<Option<&str>, _>("capabilities_json")
                .map_err(provider_storage)?
                .map(model_token_limits)
                .transpose()?
                .unwrap_or_default(),
            compat_options: serde_json::from_str(
                &row.try_get::<String, _>(13).map_err(provider_storage)?,
            )
            .unwrap_or_else(|_| json!({})),
        })
    }

    fn credential_for_call(&self, call: &ProviderCall) -> Result<Option<String>, ProviderError> {
        if call.auth_kind == "none" {
            return Ok(None);
        }
        let slot_id = call
            .credential_slot_id
            .as_deref()
            .ok_or(ProviderError::CredentialMissing)?;
        let slot_id = parse_uuid(slot_id)?;
        self.credential_for_slot(slot_id)
            .map(|(secret, _)| Some(secret))
            .ok_or(ProviderError::CredentialMissing)
    }

    pub(crate) fn credential_for_slot(&self, slot_id: Uuid) -> Option<(String, bool)> {
        if let Some(secret) = read_system_credential(slot_id) {
            return Some((secret, true));
        }
        self.credential_cache
            .lock()
            .ok()?
            .get(&slot_id)
            .cloned()
            .map(|secret| (secret, false))
    }

    fn store_credential(&self, slot_id: Uuid, secret: &str) -> bool {
        if write_system_credential(slot_id, secret) {
            if let Ok(mut cache) = self.credential_cache.lock() {
                cache.remove(&slot_id);
            }
            return true;
        }
        if let Ok(mut cache) = self.credential_cache.lock() {
            cache.insert(slot_id, secret.to_owned());
        }
        false
    }

    fn remove_credential(&self, slot_id: Uuid) -> bool {
        let removed = delete_system_credential(slot_id);
        if let Ok(mut cache) = self.credential_cache.lock() {
            cache.remove(&slot_id);
        }
        removed
    }

    async fn cancel_provider_runs(&self, provider_id: Uuid) {
        let run_ids = sqlx::query_scalar::<_, String>(
            "SELECT r.id FROM runs r JOIN providers p ON p.id = r.provider_id WHERE p.id = ? AND r.state IN ('queued', 'running') AND (p.enabled = 0 OR json_extract(r.prepared_call_json, '$.providerRevision') IS NOT p.execution_revision)",
        )
        .bind(provider_id.to_string())
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        self.cancel_run_ids(run_ids);
    }

    async fn cancel_model_runs(&self, model_id: Uuid) {
        let run_ids = sqlx::query_scalar::<_, String>(
            "SELECT r.id FROM runs r JOIN models m ON m.id = r.model_id WHERE m.id = ? AND r.state IN ('queued', 'running') AND json_extract(r.prepared_call_json, '$.modelRouteRevision') IS NOT m.route_revision",
        )
        .bind(model_id.to_string())
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        self.cancel_run_ids(run_ids);
    }

    fn cancel_run_ids(&self, run_ids: Vec<String>) {
        if let Ok(cancellations) = self.run_cancellations.lock() {
            for run_id in run_ids {
                if let Ok(run_id) = Uuid::parse_str(&run_id) {
                    if let Some(control) = cancellations.get(&run_id) {
                        control
                            .provider_changed
                            .store(true, std::sync::atomic::Ordering::Release);
                        control.token.cancel();
                    }
                }
            }
        }
    }

    async fn clean_queued_credentials(&self, provider_id: Uuid) {
        let queued = sqlx::query_as::<_, (String, String)>("SELECT s.id, s.status FROM credential_slots s JOIN credential_cleanup c ON c.slot_id = s.id WHERE s.provider_id = ?")
            .bind(provider_id.to_string())
            .fetch_all(&self.pool)
            .await
            .unwrap_or_default();
        for (id, _) in queued {
            let removed = Uuid::parse_str(&id)
                .map(|slot_id| self.remove_credential(slot_id))
                .unwrap_or(false);
            if !removed {
                continue;
            }
            if let Ok(mut transaction) = self.begin_write().await {
                let _ = sqlx::query("DELETE FROM credential_cleanup WHERE slot_id = ?")
                    .bind(&id)
                    .execute(transaction.connection())
                    .await;
                let _ = sqlx::query("DELETE FROM credential_slots WHERE id = ? AND provider_id = ? AND status = 'delete_pending'")
                    .bind(&id)
                    .bind(provider_id.to_string())
                    .execute(transaction.connection())
                    .await;
                let _ = transaction.commit().await;
            }
        }
    }
}

pub(crate) fn validate_provider_write(
    value: ProviderWrite,
) -> Result<ProviderWrite, ProviderError> {
    let name = value.name.trim();
    if name.is_empty() || name.len() > 128 || !PROVIDER_PROTOCOLS.contains(&value.protocol.as_str())
    {
        return Err(ProviderError::InvalidInput);
    }
    let auth_matches = match value.protocol.as_str() {
        "ollama_chat" => value.auth_kind == "none",
        "anthropic_messages" => matches!(value.auth_kind.as_str(), "bearer" | "anthropic_api_key"),
        "gemini_generate_content" => value.auth_kind == "gemini_api_key",
        "openai_chat_completions" | "openai_responses" if value.connection_kind == "local" => {
            matches!(value.auth_kind.as_str(), "none" | "bearer")
        }
        _ => value.auth_kind == "bearer",
    };
    if !auth_matches
        || !matches!(value.connection_kind.as_str(), "local" | "remote")
        || !value.compat_options.is_object()
        || (value.preset_id.is_some() != value.preset_version.is_some())
        || value.preset_version.is_some_and(|version| version < 1)
    {
        return Err(ProviderError::InvalidInput);
    }
    if let Some(preset_id) = value.preset_id.as_deref() {
        let preset_matches = match preset_id {
            "openai" => {
                value.protocol == "openai_chat_completions" && value.preset_version == Some(1)
            }
            "ollama" => value.protocol == "ollama_chat" && value.preset_version == Some(1),
            _ => false,
        };
        if !preset_matches {
            return Err(ProviderError::InvalidInput);
        }
    }
    let valid_compatibility = match value.protocol.as_str() {
        "openai_chat_completions" => value.compat_options.as_object().is_some_and(|options| {
            options.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "includeUsage" | "maxTokensField" | "reasoningEffort" | "reasoning"
                )
            }) && options.get("includeUsage").is_none_or(Value::is_boolean)
                && options.get("maxTokensField").is_none_or(|value| {
                    matches!(value.as_str(), Some("max_tokens" | "max_completion_tokens"))
                })
                && options.get("reasoningEffort").is_none_or(|value| {
                    matches!(
                        value.as_str(),
                        Some("none" | "minimal" | "low" | "medium" | "high" | "xhigh")
                    )
                })
        }),
        _ => value
            .compat_options
            .as_object()
            .is_some_and(|options| options.keys().all(|key| key == "reasoning")),
    };
    if !valid_compatibility
        || ReasoningOptions::parse(&value.protocol, &value.compat_options).is_none()
    {
        return Err(ProviderError::InvalidInput);
    }
    if value.protocol == "ollama_chat" && value.connection_kind != "local" {
        return Err(ProviderError::InvalidInput);
    }
    let base_url = normalize_base_url(&value.base_url, &value.connection_kind)
        .map_err(|_| ProviderError::InvalidInput)?;
    Ok(ProviderWrite {
        name: name.to_owned(),
        base_url,
        ..value
    })
}

fn model_record(row: &sqlx::sqlite::SqliteRow) -> Result<ModelRecord, ProviderError> {
    let capabilities: String = row.try_get(9).map_err(provider_storage)?;
    Ok(ModelRecord {
        id: parse_uuid(&row.try_get::<String, _>(0).map_err(provider_storage)?)?,
        provider_id: parse_uuid(&row.try_get::<String, _>(1).map_err(provider_storage)?)?,
        upstream_id: row.try_get(2).map_err(provider_storage)?,
        display_name: row.try_get(3).map_err(provider_storage)?,
        alias: row.try_get(4).map_err(provider_storage)?,
        source: row.try_get(5).map_err(provider_storage)?,
        catalog_presence: row.try_get(6).map_err(provider_storage)?,
        routing_state: row.try_get(7).map_err(provider_storage)?,
        chat_mode: row.try_get(8).map_err(provider_storage)?,
        capabilities: serde_json::from_str(&capabilities).unwrap_or_else(|_| json!({})),
        enabled: row.try_get::<i64, _>(10).map_err(provider_storage)? != 0,
        version: row.try_get(11).map_err(provider_storage)?,
        route_revision: row.try_get(12).map_err(provider_storage)?,
    })
}

async fn bump_workspace_data_version(
    connection: &mut SqliteConnection,
) -> Result<(), ProviderError> {
    sqlx::query("UPDATE workspaces SET data_version = data_version + 1 WHERE singleton = 1")
        .execute(connection)
        .await
        .map_err(provider_storage)?;
    Ok(())
}

async fn queue_provider_credentials(
    connection: &mut SqliteConnection,
    provider_id: Uuid,
    now: i64,
) -> Result<(), ProviderError> {
    let slots = sqlx::query_scalar::<_, String>(
        "SELECT id FROM credential_slots WHERE provider_id = ? AND status <> 'delete_pending'",
    )
    .bind(provider_id.to_string())
    .fetch_all(&mut *connection)
    .await
    .map_err(provider_storage)?;
    for id in slots {
        let slot_id = parse_uuid(&id)?;
        mark_credential_for_cleanup(connection, slot_id, now).await?;
    }
    Ok(())
}

async fn mark_credential_for_cleanup(
    connection: &mut SqliteConnection,
    slot_id: Uuid,
    now: i64,
) -> Result<(), ProviderError> {
    sqlx::query(
        "UPDATE credential_slots SET status = 'delete_pending', changed_at = ? WHERE id = ?",
    )
    .bind(now)
    .bind(slot_id.to_string())
    .execute(&mut *connection)
    .await
    .map_err(provider_storage)?;
    sqlx::query("INSERT INTO credential_cleanup (slot_id, queued_at) VALUES (?, ?) ON CONFLICT(slot_id) DO UPDATE SET queued_at = excluded.queued_at")
        .bind(slot_id.to_string())
        .bind(now)
        .execute(&mut *connection)
        .await
        .map_err(provider_storage)?;
    Ok(())
}

fn credential_binding(provider: &ProviderRecord) -> String {
    let mut hash = Sha256::new();
    hash.update(provider.protocol.as_bytes());
    hash.update([0]);
    hash.update(provider.base_url.as_bytes());
    hash.update([0]);
    hash.update(provider.auth_kind.as_bytes());
    format!("{:x}", hash.finalize())
}

fn remote_fingerprint(provider: &ProviderRecord) -> String {
    remote_fingerprint_for(
        &provider.protocol,
        &provider.base_url,
        provider.execution_revision,
    )
}

fn remote_fingerprint_for(protocol: &str, base_url: &str, execution_revision: i64) -> String {
    let mut hash = Sha256::new();
    hash.update(protocol.as_bytes());
    hash.update([0]);
    hash.update(base_url.as_bytes());
    hash.update([0]);
    hash.update(execution_revision.to_be_bytes());
    format!("{:x}", hash.finalize())
}

pub(crate) async fn prepare_run_call(
    connection: &mut SqliteConnection,
    workspace_id: Uuid,
    requested_model_id: Option<Uuid>,
    expected_provider_revision: Option<i64>,
    expected_model_route_revision: Option<i64>,
) -> Result<Option<ProviderCall>, ProviderError> {
    let Some(model_id) = requested_model_id else {
        return Ok(None);
    };
    let row = sqlx::query("SELECT p.id, m.id, m.upstream_id, p.name, COALESCE(m.alias, m.display_name), p.protocol, p.base_url, p.connection_kind, p.auth_kind, p.credential_slot_id, p.execution_revision, m.route_revision, p.remote_consent_fingerprint, p.compat_options_json, p.enabled, m.enabled, m.routing_state, m.chat_mode, m.capabilities_json FROM providers p JOIN models m ON m.provider_id = p.id WHERE m.id = ? AND p.workspace_id = ? AND m.workspace_id = ? AND p.archived_at IS NULL AND m.archived_at IS NULL")
        .bind(model_id.to_string())
        .bind(workspace_id.to_string())
        .bind(workspace_id.to_string())
        .fetch_optional(&mut *connection)
        .await
        .map_err(provider_storage)?
        .ok_or(ProviderError::NotFound)?;
    let provider_revision: i64 = row.try_get(10).map_err(provider_storage)?;
    let route_revision: i64 = row.try_get(11).map_err(provider_storage)?;
    if row.try_get::<i64, _>(14).map_err(provider_storage)? == 0
        || row.try_get::<i64, _>(15).map_err(provider_storage)? == 0
        || row.try_get::<String, _>(16).map_err(provider_storage)? == "needs_review"
        || !matches!(
            row.try_get::<&str, _>(17).map_err(provider_storage)?,
            "supported" | "manual_unverified"
        )
    {
        return Err(ProviderError::NotFound);
    }
    if expected_provider_revision != Some(provider_revision)
        || expected_model_route_revision != Some(route_revision)
    {
        return Err(ProviderError::VersionConflict);
    }
    let protocol: String = row.try_get(5).map_err(provider_storage)?;
    let base_url: String = row.try_get(6).map_err(provider_storage)?;
    let connection_kind: String = row.try_get(7).map_err(provider_storage)?;
    let remote_fingerprint: Option<String> = row.try_get(12).map_err(provider_storage)?;
    let remote_confirmed = remote_fingerprint.as_deref().is_some_and(|fingerprint| {
        fingerprint == remote_fingerprint_for(&protocol, &base_url, provider_revision)
    });
    if connection_kind == "remote" {
        let remote_enabled = sqlx::query_scalar::<_, i64>(
            "SELECT remote_enabled FROM settings WHERE workspace_id = ?",
        )
        .bind(workspace_id.to_string())
        .fetch_one(&mut *connection)
        .await
        .map_err(provider_storage)?;
        if remote_enabled == 0 {
            return Err(ProviderError::RemoteDisabled);
        }
        if !remote_confirmed {
            return Err(ProviderError::RemoteConfirmationRequired);
        }
    }
    let auth_kind: String = row.try_get(8).map_err(provider_storage)?;
    let credential_slot_id: Option<String> = row.try_get(9).map_err(provider_storage)?;
    if auth_kind != "none" && credential_slot_id.is_none() {
        return Err(ProviderError::CredentialMissing);
    }
    Ok(Some(ProviderCall {
        provider_id: row.try_get(0).map_err(provider_storage)?,
        model_id: row.try_get(1).map_err(provider_storage)?,
        upstream_model_id: row.try_get(2).map_err(provider_storage)?,
        provider_name: row.try_get(3).map_err(provider_storage)?,
        model_name: row.try_get(4).map_err(provider_storage)?,
        protocol,
        base_url,
        connection_kind,
        auth_kind,
        credential_slot_id,
        provider_revision,
        model_route_revision: route_revision,
        remote_confirmed,
        token_limits: model_token_limits(
            row.try_get("capabilities_json").map_err(provider_storage)?,
        )?,
        compat_options: serde_json::from_str(
            &row.try_get::<String, _>(13).map_err(provider_storage)?,
        )
        .unwrap_or_else(|_| json!({})),
    }))
}

fn model_token_limits(capabilities_json: &str) -> Result<ModelTokenLimits, ProviderError> {
    let capabilities: Value = serde_json::from_str(capabilities_json).map_err(provider_storage)?;
    let capacity = |key| {
        capabilities
            .get(key)
            .and_then(|value| {
                value
                    .as_u64()
                    .or_else(|| value.get("value").and_then(Value::as_u64))
            })
            .and_then(|value| u32::try_from(value).ok())
            .filter(|limit| *limit > 0)
    };
    Ok(ModelTokenLimits {
        shared: capacity("contextWindowTokens"),
        input: capacity("maxInputTokens").or_else(|| capacity("inputTokenLimit")),
        output: capacity("maxOutputTokens").or_else(|| capacity("outputTokenLimit")),
    })
}

async fn save_check(
    connection: &mut SqliteConnection,
    call: &ProviderCall,
    route_revision: Option<i64>,
    check: &ProviderCheckResult,
) -> Result<(), ProviderError> {
    let kind = if route_revision.is_some() {
        "generation"
    } else {
        "connection"
    };
    let model_id = route_revision.map(|_| call.model_id.as_str());
    let fingerprint =
        remote_fingerprint_for(&call.protocol, &call.base_url, call.provider_revision);
    let signature = format!(
        "{fingerprint}:{kind}:{}:{}:1",
        model_id.unwrap_or_default(),
        route_revision.unwrap_or_default()
    );
    sqlx::query("INSERT INTO provider_checks (id, provider_id, model_id, kind, execution_revision, model_route_revision, probe_version, config_signature, status, result_json, checked_at) VALUES (?, ?, ?, ?, ?, ?, 1, ?, ?, ?, ?)")
        .bind(Uuid::new_v4().to_string())
        .bind(&call.provider_id)
        .bind(model_id)
        .bind(kind)
        .bind(call.provider_revision)
        .bind(route_revision)
        .bind(signature)
        .bind(&check.status)
        .bind(json!({"message":check.message}).to_string())
        .bind(check.checked_at)
        .execute(connection)
        .await
        .map_err(provider_storage)?;
    Ok(())
}

fn current_time() -> Result<i64, ProviderError> {
    unix_time_millis().map_err(|error| ProviderError::Storage(error.to_string()))
}

fn parse_uuid(value: &str) -> Result<Uuid, ProviderError> {
    Uuid::parse_str(value).map_err(|_| ProviderError::Storage("stored UUID is invalid".into()))
}

fn provider_storage(error: impl std::fmt::Display) -> ProviderError {
    ProviderError::Storage(error.to_string())
}

fn transport_message(error: &TransportError) -> String {
    match error {
        TransportError::InvalidTarget | TransportError::ProhibitedAddress => {
            "目标地址未通过出站策略校验。".into()
        }
        TransportError::MissingCredential => "请为此 Provider 配置凭据。".into(),
        TransportError::Cancelled => "探针已取消。".into(),
        TransportError::Timeout => "上游请求超时。".into(),
        TransportError::HttpStatus(status) => format!("上游返回 HTTP {status}。"),
        TransportError::ResponseTooLarge => "上游响应超过大小限制。".into(),
        TransportError::InvalidResponse => "上游响应不符合协议格式。".into(),
        TransportError::Truncated => "上游流在完成标记前结束。".into(),
        TransportError::Upstream => "上游返回错误或拒绝了探针请求。".into(),
        TransportError::Filtered => "上游过滤了响应。".into(),
        TransportError::UnsupportedContent => "上游返回了当前文本模式不支持的内容。".into(),
        TransportError::EmptyResponse => "上游未返回文本。".into(),
        TransportError::Network => "无法连接上游，请检查网络和地址。".into(),
    }
}

impl From<TransportError> for ProviderError {
    fn from(error: TransportError) -> Self {
        ProviderError::Upstream(transport_message(&error))
    }
}

fn write_system_credential(slot_id: Uuid, secret: &str) -> bool {
    #[cfg(windows)]
    {
        windows_credentials::write(slot_id, secret)
    }
    #[cfg(not(windows))]
    {
        let _ = (slot_id, secret);
        false
    }
}

fn read_system_credential(slot_id: Uuid) -> Option<String> {
    #[cfg(windows)]
    {
        windows_credentials::read(slot_id)
    }
    #[cfg(not(windows))]
    {
        let _ = slot_id;
        None
    }
}

fn delete_system_credential(slot_id: Uuid) -> bool {
    #[cfg(windows)]
    {
        windows_credentials::delete(slot_id)
    }
    #[cfg(not(windows))]
    {
        let _ = slot_id;
        true
    }
}

#[cfg(windows)]
mod windows_credentials {
    use std::{ffi::c_void, mem::zeroed, ptr};

    use windows_sys::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
        CRED_TYPE_GENERIC,
    };

    fn target(slot_id: uuid::Uuid) -> Vec<u16> {
        format!("AnyChat.Provider.{}", slot_id)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    }

    pub(super) fn write(slot_id: uuid::Uuid, secret: &str) -> bool {
        let target = target(slot_id);
        let mut secret = secret.as_bytes().to_vec();
        if secret.len() > 5_120 {
            return false;
        }
        let mut credential: CREDENTIALW = unsafe { zeroed() };
        credential.Type = CRED_TYPE_GENERIC;
        credential.TargetName = target.as_ptr() as *mut u16;
        credential.CredentialBlobSize = secret.len() as u32;
        credential.CredentialBlob = secret.as_mut_ptr();
        credential.Persist = CRED_PERSIST_LOCAL_MACHINE;
        let result = unsafe { CredWriteW(&credential, 0) };
        secret.fill(0);
        result != 0
    }

    pub(super) fn read(slot_id: uuid::Uuid) -> Option<String> {
        let target = target(slot_id);
        let mut credential = ptr::null_mut();
        let found = unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) };
        if found == 0 || credential.is_null() {
            return None;
        }
        let record = unsafe { &*credential };
        let bytes = unsafe {
            std::slice::from_raw_parts(record.CredentialBlob, record.CredentialBlobSize as usize)
        };
        let value = String::from_utf8(bytes.to_vec()).ok();
        unsafe {
            CredFree(credential.cast::<c_void>());
        }
        value
    }

    pub(super) fn delete(slot_id: uuid::Uuid) -> bool {
        let target = target(slot_id);
        if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } != 0 {
            return true;
        }
        unsafe { windows_sys::Win32::Foundation::GetLastError() == 1168 }
    }
}

pub(crate) async fn prepare_provider_request(
    infrastructure: &Infrastructure,
    call: &ProviderCall,
    input: &ChatInput,
    cancellation: &CancellationToken,
) -> Result<(reqwest::Client, reqwest::Request), &'static str> {
    let credential = match infrastructure.credential_for_call(call) {
        Ok(credential) => credential,
        Err(_) => return Err("CREDENTIAL_MISSING"),
    };
    prepare_chat(
        &infrastructure.provider_http,
        call,
        credential.as_deref(),
        input,
        cancellation,
    )
    .await
    .map_err(transport_run_code)
}

pub(crate) async fn invoke_provider_for_run(
    infrastructure: &Infrastructure,
    call: &ProviderCall,
    request: (reqwest::Client, reqwest::Request),
    cancellation: &CancellationToken,
    current_revision: i64,
    run_id: Uuid,
) -> Result<(&'static str, Option<anychat_core::RunUsage>), &'static str> {
    let response = send_prepared_chat(request, cancellation)
        .await
        .map_err(transport_run_code)?;
    let mut current_revision = infrastructure
        .observe_provider_response(run_id, current_revision)
        .await
        .map_err(|_| "RUN_STATE_CHANGED")?
        .ok_or("RUN_STATE_CHANGED")?;
    if !response.status().is_success() {
        return Err(transport_run_code(TransportError::HttpStatus(
            response.status().as_u16(),
        )));
    }
    let mut stream = response.bytes_stream();
    let options = ReasoningOptions::parse(&call.protocol, &call.compat_options)
        .ok_or("PROVIDER_TARGET_REJECTED")?;
    let mut decoder = StreamDecoder::new(&call.protocol, options);
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err("CANCELLED"),
            chunk = futures_util::StreamExt::next(&mut stream) => chunk,
        };
        let Some(chunk) = chunk else { break };
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) if error.is_timeout() => return Err("UPSTREAM_TIMEOUT"),
            Err(_) => return Err("UPSTREAM_STREAM_FAILED"),
        };
        current_revision = publish_output(
            infrastructure,
            run_id,
            current_revision,
            decoder.push(&chunk),
        )
        .await?;
        if decoder.has_frame_error() {
            break;
        }
    }
    let (fragments, completion) = decoder.finish();
    publish_output(infrastructure, run_id, current_revision, fragments).await?;
    if cancellation.is_cancelled() {
        return Err("CANCELLED");
    }
    Ok((completion.map_err(transport_run_code)?, decoder.usage()))
}

async fn publish_output(
    infrastructure: &Infrastructure,
    run_id: Uuid,
    mut revision: i64,
    fragments: Vec<OutputFragment>,
) -> Result<i64, &'static str> {
    for fragment in fragments {
        let next = match fragment {
            OutputFragment::Answer(text) => {
                infrastructure
                    .append_run_chunk(run_id, revision, &text)
                    .await
            }
            OutputFragment::Reasoning(kind, text) => infrastructure
                .append_reasoning_chunk(run_id, revision, kind, &text)
                .map(Some),
            OutputFragment::ReasoningEnded => infrastructure
                .end_reasoning(run_id, revision)
                .await
                .map(Some),
        };
        revision = next
            .map_err(|_| "RUN_STATE_CHANGED")?
            .ok_or("RUN_STATE_CHANGED")?;
    }
    Ok(revision)
}

fn transport_run_code(error: TransportError) -> &'static str {
    match error {
        TransportError::Cancelled => "CANCELLED",
        TransportError::InvalidTarget | TransportError::ProhibitedAddress => {
            "PROVIDER_TARGET_REJECTED"
        }
        TransportError::MissingCredential => "CREDENTIAL_MISSING",
        TransportError::HttpStatus(401 | 403) => "UPSTREAM_AUTH_FAILED",
        TransportError::HttpStatus(404) => "UPSTREAM_MODEL_NOT_FOUND",
        TransportError::HttpStatus(429) => "UPSTREAM_RATE_LIMITED",
        TransportError::Timeout => "UPSTREAM_TIMEOUT",
        TransportError::Upstream => "UPSTREAM_REJECTED",
        TransportError::Truncated => "UPSTREAM_TRUNCATED",
        TransportError::Filtered => "UPSTREAM_FILTERED",
        TransportError::UnsupportedContent => "UPSTREAM_UNSUPPORTED_CONTENT",
        TransportError::EmptyResponse => "UPSTREAM_EMPTY_RESPONSE",
        TransportError::ResponseTooLarge => "UPSTREAM_RESPONSE_TOO_LARGE",
        TransportError::InvalidResponse => "UPSTREAM_PROTOCOL_ERROR",
        TransportError::HttpStatus(_) | TransportError::Network => "UPSTREAM_REQUEST_FAILED",
    }
}

pub(crate) async fn revalidate_run_call(
    connection: &mut SqliteConnection,
    call: &ProviderCall,
) -> Result<(), ProviderError> {
    let row = sqlx::query("SELECT p.execution_revision, p.enabled, p.credential_slot_id, p.remote_consent_fingerprint, p.connection_kind, p.protocol, p.base_url, m.route_revision, m.enabled, m.routing_state, s.remote_enabled FROM providers p JOIN models m ON m.provider_id = p.id JOIN settings s ON s.workspace_id = p.workspace_id WHERE p.id = ? AND m.id = ? AND p.archived_at IS NULL AND m.archived_at IS NULL")
        .bind(&call.provider_id)
        .bind(&call.model_id)
        .fetch_optional(connection)
        .await
        .map_err(provider_storage)?
        .ok_or(ProviderError::NotFound)?;
    if row.try_get::<i64, _>(0).map_err(provider_storage)? != call.provider_revision
        || row.try_get::<i64, _>(1).map_err(provider_storage)? == 0
        || row
            .try_get::<Option<String>, _>(2)
            .map_err(provider_storage)?
            != call.credential_slot_id
        || row.try_get::<i64, _>(7).map_err(provider_storage)? != call.model_route_revision
        || row.try_get::<i64, _>(8).map_err(provider_storage)? == 0
        || row.try_get::<String, _>(9).map_err(provider_storage)? == "needs_review"
        || row.try_get::<String, _>(5).map_err(provider_storage)? != call.protocol
        || row.try_get::<String, _>(6).map_err(provider_storage)? != call.base_url
    {
        return Err(ProviderError::VersionConflict);
    }
    if call.connection_kind == "remote" {
        let remote_enabled: i64 = row.try_get("remote_enabled").map_err(provider_storage)?;
        let consent: Option<String> = row.try_get(3).map_err(provider_storage)?;
        if remote_enabled == 0 {
            return Err(ProviderError::RemoteDisabled);
        }
        let expected =
            remote_fingerprint_for(&call.protocol, &call.base_url, call.provider_revision);
        if consent.as_deref() != Some(expected.as_str()) {
            return Err(ProviderError::RemoteConfirmationRequired);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anychat_core::ProviderWrite;

    fn ollama_write(name: &str) -> ProviderWrite {
        ProviderWrite {
            preset_id: Some("ollama".into()),
            preset_version: Some(1),
            name: name.into(),
            protocol: "ollama_chat".into(),
            base_url: "http://127.0.0.1:11434/api".into(),
            connection_kind: "local".into(),
            auth_kind: "none".into(),
            compat_options: json!({}),
            enabled: true,
        }
    }

    fn openai_write() -> ProviderWrite {
        ProviderWrite {
            preset_id: None,
            preset_version: None,
            name: "远程模型".into(),
            protocol: "openai_chat_completions".into(),
            base_url: "https://models.example.com/v1".into(),
            connection_kind: "remote".into(),
            auth_kind: "bearer".into(),
            compat_options: json!({"includeUsage": true}),
            enabled: true,
        }
    }

    #[test]
    fn openai_keyless_configuration_requires_a_local_http_route() {
        for protocol in ["openai_chat_completions", "openai_responses"] {
            let mut write = openai_write();
            write.protocol = protocol.into();
            write.compat_options = json!({});
            write.auth_kind = "none".into();
            assert!(validate_provider_write(write.clone()).is_err());
            write.connection_kind = "local".into();
            write.base_url = "http://192.168.10.101:8080/v1/".into();
            assert_eq!(
                validate_provider_write(write.clone()).unwrap().base_url,
                "http://192.168.10.101:8080/v1"
            );
            write.auth_kind = "bearer".into();
            assert!(validate_provider_write(write).is_ok());
        }
    }

    #[tokio::test]
    async fn provider_and_model_changes_use_versions_and_set_the_initial_default() {
        let temporary = tempfile::tempdir().unwrap();
        let service = Infrastructure::open(&temporary.path().join("workspace"))
            .await
            .unwrap();
        let provider = service
            .create_provider(ollama_write("本机 Ollama"))
            .await
            .unwrap();
        assert_eq!(provider.credential_status, "not_required");
        assert_eq!(provider.base_url, "http://127.0.0.1:11434/api");

        let model = service
            .add_model(
                provider.id,
                provider.version,
                "llama3.2".into(),
                "Llama 3.2".into(),
            )
            .await
            .unwrap();
        assert_eq!(model.source, "manual");
        assert_eq!(model.chat_mode, "manual_unverified");
        assert_eq!(service.default_model_id().await.unwrap(), Some(model.id));

        let stale_write = ollama_write("旧版本");
        assert!(matches!(
            service
                .update_provider(provider.id, provider.version - 1, stale_write)
                .await,
            Err(ProviderError::VersionConflict)
        ));

        let disabled = service
            .update_model(
                model.id,
                model.version,
                None,
                false,
                "manual_unverified".into(),
            )
            .await
            .unwrap();
        assert!(!disabled.enabled);
        assert_eq!(service.default_model_id().await.unwrap(), None);
    }

    #[tokio::test]
    async fn credential_rotation_never_returns_the_secret_and_remote_requires_target_confirmation()
    {
        let temporary = tempfile::tempdir().unwrap();
        let service = Infrastructure::open(&temporary.path().join("workspace"))
            .await
            .unwrap();
        let provider = service.create_provider(openai_write()).await.unwrap();
        let credential = service
            .put_credential(provider.id, provider.version, "test-only-secret".into())
            .await
            .unwrap();
        assert!(matches!(
            credential.credential_status.as_str(),
            "configured" | "session_only"
        ));
        assert!(!serde_json::to_string(&credential)
            .unwrap()
            .contains("test-only-secret"));
        assert!(matches!(
            service
                .confirm_remote(provider.id, credential.execution_revision)
                .await,
            Err(ProviderError::RemoteDisabled)
        ));

        service.set_remote_enabled(true).await.unwrap();
        let confirmed = service
            .confirm_remote(provider.id, credential.execution_revision)
            .await
            .unwrap();
        assert!(confirmed.remote_confirmed);

        let mut reasoning = openai_write();
        reasoning.compat_options["reasoningEffort"] = json!("high");
        let updated = service
            .update_provider(provider.id, confirmed.version, reasoning.clone())
            .await
            .unwrap();
        assert!(updated.remote_confirmed);
        assert_eq!(updated.credential_status, confirmed.credential_status);
        assert_eq!(updated.execution_revision, confirmed.execution_revision + 1);
        assert_eq!(updated.compat_options["reasoningEffort"], "high");
        reasoning.compat_options["reasoningEffort"] = json!("unsupported");
        assert!(matches!(
            service
                .update_provider(provider.id, updated.version, reasoning)
                .await,
            Err(ProviderError::InvalidInput)
        ));

        let cleared = service
            .clear_credential(provider.id, updated.version)
            .await
            .unwrap();
        assert_eq!(cleared.credential_status, "missing");
        assert!(!cleared.remote_confirmed);
    }
}
