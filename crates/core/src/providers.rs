use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderProtocol {
    pub id: String,
    pub name: String,
    pub default_base_url: String,
    pub default_connection_kind: String,
    pub auth_kind: String,
    pub supports_model_discovery: bool,
    pub supports_streaming: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderPreset {
    pub id: String,
    pub version: i64,
    pub name: String,
    pub protocol: String,
    pub base_url: String,
    pub connection_kind: String,
    pub auth_kind: String,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderWrite {
    #[serde(default)]
    pub preset_id: Option<String>,
    #[serde(default)]
    pub preset_version: Option<i64>,
    pub name: String,
    pub protocol: String,
    pub base_url: String,
    pub connection_kind: String,
    pub auth_kind: String,
    #[serde(default)]
    pub compat_options: Value,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRecord {
    pub id: Uuid,
    pub preset_id: Option<String>,
    pub name: String,
    pub protocol: String,
    pub base_url: String,
    pub connection_kind: String,
    pub auth_kind: String,
    pub credential_status: String,
    pub enabled: bool,
    pub version: i64,
    pub execution_revision: i64,
    pub remote_confirmed: bool,
    pub compat_options: Value,
    pub last_check: Option<ProviderCheckResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelRecord {
    pub id: Uuid,
    pub provider_id: Uuid,
    pub upstream_id: String,
    pub display_name: String,
    pub alias: Option<String>,
    pub source: String,
    pub catalog_presence: String,
    pub routing_state: String,
    pub chat_mode: String,
    pub capabilities: Value,
    pub enabled: bool,
    pub version: i64,
    pub route_revision: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCheckResult {
    pub status: String,
    pub checked_at: i64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogRefreshResult {
    pub fetched_at: i64,
    pub models: Vec<ModelRecord>,
    pub candidates: Vec<CatalogCandidate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSettings {
    pub remote_enabled: bool,
    pub default_model_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogCandidate {
    pub upstream_id: String,
    pub display_name: String,
    pub capabilities: Value,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("provider request is invalid")]
    InvalidInput,
    #[error("provider or model was not found")]
    NotFound,
    #[error("provider configuration changed")]
    VersionConflict,
    #[error("remote connections are disabled in workspace settings")]
    RemoteDisabled,
    #[error("the remote endpoint has not been confirmed")]
    RemoteConfirmationRequired,
    #[error("provider credential is missing")]
    CredentialMissing,
    #[error("the requested operation is not supported by this protocol")]
    UnsupportedOperation,
    #[error("upstream provider request failed: {0}")]
    Upstream(String),
    #[error("provider storage failed: {0}")]
    Storage(String),
}

#[async_trait]
pub trait ProviderService: Send + Sync {
    async fn list_providers(&self) -> Result<Vec<ProviderRecord>, ProviderError>;
    async fn create_provider(&self, value: ProviderWrite) -> Result<ProviderRecord, ProviderError>;
    async fn update_provider(
        &self,
        id: Uuid,
        expected_version: i64,
        value: ProviderWrite,
    ) -> Result<ProviderRecord, ProviderError>;
    async fn delete_provider(&self, id: Uuid, expected_version: i64) -> Result<(), ProviderError>;
    async fn put_credential(
        &self,
        id: Uuid,
        expected_version: i64,
        secret: String,
    ) -> Result<ProviderRecord, ProviderError>;
    async fn clear_credential(
        &self,
        id: Uuid,
        expected_version: i64,
    ) -> Result<ProviderRecord, ProviderError>;
    async fn confirm_remote(
        &self,
        id: Uuid,
        expected_execution_revision: i64,
    ) -> Result<ProviderRecord, ProviderError>;
    async fn set_remote_enabled(&self, enabled: bool) -> Result<(), ProviderError>;
    async fn provider_settings(&self) -> Result<ProviderSettings, ProviderError>;
    async fn default_model_id(&self) -> Result<Option<Uuid>, ProviderError>;
    async fn set_default_model(&self, model_id: Option<Uuid>) -> Result<(), ProviderError>;
    async fn list_models(&self, provider_id: Uuid) -> Result<Vec<ModelRecord>, ProviderError>;
    async fn add_model(
        &self,
        provider_id: Uuid,
        expected_provider_version: i64,
        upstream_id: String,
        display_name: String,
    ) -> Result<ModelRecord, ProviderError>;
    async fn update_model(
        &self,
        model_id: Uuid,
        expected_version: i64,
        alias: Option<String>,
        enabled: bool,
        chat_mode: String,
    ) -> Result<ModelRecord, ProviderError>;
    async fn delete_model(
        &self,
        model_id: Uuid,
        expected_version: i64,
    ) -> Result<(), ProviderError>;
    async fn test_connection(
        &self,
        provider_id: Uuid,
    ) -> Result<ProviderCheckResult, ProviderError>;
    async fn refresh_models(
        &self,
        provider_id: Uuid,
    ) -> Result<CatalogRefreshResult, ProviderError>;
    async fn test_model(&self, model_id: Uuid) -> Result<ProviderCheckResult, ProviderError>;
}

pub fn provider_protocols() -> Vec<ProviderProtocol> {
    vec![
        ProviderProtocol {
            id: "openai_chat_completions".into(),
            name: "OpenAI Chat Completions".into(),
            default_base_url: "https://api.openai.com/v1".into(),
            default_connection_kind: "remote".into(),
            auth_kind: "bearer".into(),
            supports_model_discovery: true,
            supports_streaming: true,
        },
        ProviderProtocol {
            id: "openai_responses".into(),
            name: "OpenAI Responses".into(),
            default_base_url: "https://api.openai.com/v1".into(),
            default_connection_kind: "remote".into(),
            auth_kind: "bearer".into(),
            supports_model_discovery: true,
            supports_streaming: true,
        },
        ProviderProtocol {
            id: "anthropic_messages".into(),
            name: "Anthropic Messages".into(),
            default_base_url: "https://api.anthropic.com/v1".into(),
            default_connection_kind: "remote".into(),
            auth_kind: "bearer".into(),
            supports_model_discovery: true,
            supports_streaming: true,
        },
        ProviderProtocol {
            id: "gemini_generate_content".into(),
            name: "Gemini GenerateContent".into(),
            default_base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
            default_connection_kind: "remote".into(),
            auth_kind: "gemini_api_key".into(),
            supports_model_discovery: true,
            supports_streaming: true,
        },
        ProviderProtocol {
            id: "ollama_chat".into(),
            name: "Ollama".into(),
            default_base_url: "http://127.0.0.1:11434/api".into(),
            default_connection_kind: "local".into(),
            auth_kind: "none".into(),
            supports_model_discovery: true,
            supports_streaming: true,
        },
    ]
}

pub fn provider_presets() -> Vec<ProviderPreset> {
    vec![
        ProviderPreset {
            id: "openai".into(),
            version: 1,
            name: "OpenAI".into(),
            protocol: "openai_chat_completions".into(),
            base_url: "https://api.openai.com/v1".into(),
            connection_kind: "remote".into(),
            auth_kind: "bearer".into(),
            models: vec!["gpt-4.1-mini".into()],
        },
        ProviderPreset {
            id: "ollama".into(),
            version: 1,
            name: "Ollama".into(),
            protocol: "ollama_chat".into(),
            base_url: "http://127.0.0.1:11434/api".into(),
            connection_kind: "local".into(),
            auth_kind: "none".into(),
            models: Vec::new(),
        },
    ]
}
