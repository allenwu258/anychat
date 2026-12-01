use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use uuid::Uuid;

mod backup;
mod chat;
mod context;
mod providers;
mod search;
mod workspace;

pub use backup::*;
pub use chat::*;
pub use context::*;
pub use search::*;
pub use workspace::*;

pub use providers::{
    provider_presets, provider_protocols, CatalogCandidate, CatalogRefreshResult, ModelRecord,
    ProviderCheckResult, ProviderError, ProviderPreset, ProviderProtocol, ProviderRecord,
    ProviderService, ProviderSettings, ProviderWrite,
};

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Eq, PartialEq)]
pub enum RuntimeMode {
    Desktop,
    Service,
}

impl RuntimeMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Service => "service",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq)]
pub struct RuntimePlan {
    pub mode: RuntimeMode,
    pub workspace_root: PathBuf,
}

impl RuntimePlan {
    pub fn new(mode: RuntimeMode, workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            mode,
            workspace_root: workspace_root.into(),
        }
    }

    pub fn desktop(workspace_root: impl Into<PathBuf>) -> Self {
        Self::new(RuntimeMode::Desktop, workspace_root)
    }

    pub fn service(workspace_root: impl Into<PathBuf>) -> Self {
        Self::new(RuntimeMode::Service, workspace_root)
    }

    pub fn workspace_path(&self) -> &Path {
        &self.workspace_root
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("invalid runtime plan: {0}")]
    InvalidRuntimePlan(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConversationSummary {
    pub id: Uuid,
    pub title: String,
    pub version: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub active_run: Option<ActiveRun>,
    pub assistant: AssistantSummary,
    #[serde(default)]
    pub preset_id: Option<Uuid>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub archived: bool,
    pub last_activity_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ActiveRun {
    pub run_id: Uuid,
    pub state: String,
    pub revision: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunRequest {
    #[serde(default = "send_request_kind")]
    pub kind: String,
    pub client_request_id: Uuid,
    pub expected_conversation_version: i64,
    pub expected_assistant_id: Option<Uuid>,
    pub expected_assistant_model_revision: Option<i64>,
    pub expected_provider_revision: Option<i64>,
    pub expected_model_route_revision: Option<i64>,
    pub model_id: Option<Uuid>,
    pub draft_version: Option<i64>,
    pub text: Option<String>,
    pub turn_id: Option<Uuid>,
}

fn send_request_kind() -> String {
    "send".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AcceptedRun {
    pub run_id: Uuid,
    pub turn_id: Uuid,
    pub state: String,
    pub revision: i64,
}

mod run_output;
pub use run_output::{ReasoningKind, RunOutputMeta, RunReasoning, MAX_REASONING_BYTES};

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunSnapshot {
    pub run_id: Uuid,
    pub turn_id: Uuid,
    pub conversation_id: Uuid,
    pub attempt_no: i64,
    pub state: String,
    pub dispatch_state: String,
    pub revision: i64,
    pub text: String,
    #[serde(default, flatten)]
    pub output: RunOutputMeta,
    pub error_code: Option<String>,
    pub finish_reason: Option<String>,
    pub usage: Option<RunUsage>,
    #[serde(default)]
    pub model_name: Option<String>,
    #[serde(default)]
    pub provider_name: Option<String>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConversationTurn {
    pub id: Uuid,
    pub turn_no: i64,
    pub user_text: String,
    pub selected_run_id: Option<Uuid>,
    pub runs: Vec<RunSnapshot>,
    pub run_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunEvent {
    pub epoch: Uuid,
    pub run_id: Uuid,
    pub base_revision: i64,
    pub revision: i64,
    pub kind: RunEventKind,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunEventKind {
    Delta {
        text_delta: String,
        reasoning_delta: Option<String>,
        output: RunOutputMeta,
    },
    State {
        state: String,
        dispatch_state: String,
        output: RunOutputMeta,
    },
    Terminal {
        snapshot: Box<RunSnapshot>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("invalid chat request")]
    InvalidRequest,
    #[error("resource was not found")]
    NotFound,
    #[error("resource version does not match")]
    VersionConflict,
    #[error("idempotency key was reused with different input")]
    IdempotencyConflict,
    #[error("the active run limit was reached")]
    RunLimitReached,
    #[error("a run is already active for this conversation")]
    RunActive,
    #[error("workspace storage failed: {0}")]
    Storage(String),
    #[error("the selected model is unavailable")]
    ModelUnavailable,
    #[error("provider or model configuration changed")]
    ProviderChanged,
    #[error("the assistant model changed")]
    AssistantModelChanged,
    #[error("the conversation moved to another assistant")]
    ConversationMoved,
    #[error("only the latest turn can be changed")]
    TurnFrozen,
    #[error("only a successful answer can be selected")]
    AnswerNotSuccessful,
    #[error("the required input exceeds the local context budget")]
    ContextTooLarge,
    #[error("the requested output budget exceeds the model limit")]
    OutputBudgetInvalid,
    #[error("draft version changed")]
    DraftConflict(Draft),
}

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error("invalid or stale cursor")]
    InvalidCursor,
    #[error("workspace resource was not found")]
    NotFound,
    #[error("resource version does not match")]
    VersionConflict,
    #[error("the system default assistant cannot be deleted")]
    DefaultAssistant,
    #[error("the assistant still owns conversations")]
    AssistantInUse,
    #[error("the selected model is unavailable")]
    ModelUnavailable,
    #[error("the request ID was reused with different input")]
    IdempotencyConflict,
    #[error("the conversation has an active run")]
    RunActive,
    #[error("invalid workspace input")]
    InvalidInput,
    #[error("workspace storage failed: {0}")]
    Storage(String),
}

#[async_trait]
pub trait WorkspaceService: Send + Sync {
    async fn list_assistants(
        &self,
        query: PageQuery,
    ) -> Result<Page<AssistantSummary>, WorkspaceError>;
    async fn get_assistant(&self, id: Uuid) -> Result<Assistant, WorkspaceError>;
    async fn create_assistant(&self, input: AssistantCreate) -> Result<Assistant, WorkspaceError>;
    async fn update_assistant(
        &self,
        id: Uuid,
        input: AssistantUpdate,
    ) -> Result<Assistant, WorkspaceError>;
    async fn set_assistant_model(
        &self,
        id: Uuid,
        input: AssistantModelUpdate,
    ) -> Result<AssistantSummary, WorkspaceError>;
    async fn delete_assistant(&self, id: Uuid, expected_version: i64)
        -> Result<(), WorkspaceError>;
    async fn list_conversations_page(
        &self,
        query: ConversationListQuery,
    ) -> Result<Page, WorkspaceError>;
    async fn get_conversation(&self, id: Uuid) -> Result<ConversationSummary, WorkspaceError>;
    async fn create_conversation_in(
        &self,
        assistant_id: Uuid,
        input: ConversationCreate,
    ) -> Result<ConversationSummary, WorkspaceError>;
    async fn page_turns(&self, id: Uuid, query: TurnListQuery) -> Result<TurnPage, WorkspaceError>;
    async fn page_turn_runs(
        &self,
        id: Uuid,
        query: PageQuery,
    ) -> Result<Page<RunSnapshot>, WorkspaceError>;
    async fn delete_conversation(
        &self,
        id: Uuid,
        expected_version: i64,
    ) -> Result<(), WorkspaceError>;
}

#[async_trait]
pub trait RunService: Send + Sync {
    async fn get_draft(&self, id: Uuid) -> Result<Draft, RunError>;
    async fn save_draft(&self, id: Uuid, update: DraftUpdate) -> Result<Draft, RunError>;
    async fn list_presets(&self) -> Result<Vec<AssistantPreset>, RunError>;
    async fn save_preset(
        &self,
        id: Option<Uuid>,
        update: PresetUpdate,
    ) -> Result<AssistantPreset, RunError>;
    async fn delete_preset(&self, id: Uuid, version: i64) -> Result<(), RunError>;
    async fn set_conversation_route(
        &self,
        id: Uuid,
        update: ConversationRouteUpdate,
    ) -> Result<ConversationRoute, RunError>;
    async fn chat_preferences(&self) -> Result<ChatPreferences, RunError>;
    async fn update_chat_preferences(
        &self,
        update: ChatPreferencesUpdate,
    ) -> Result<ChatPreferences, RunError>;
    async fn data_version(&self) -> Result<u64, RunError>;
    async fn select_answer(
        &self,
        turn_id: Uuid,
        request: AnswerSelection,
    ) -> Result<SelectedAnswer, RunError>;
    async fn get_run_context(&self, run_id: Uuid) -> Result<RunContext, RunError>;
    async fn get_conversation_context(&self, id: Uuid) -> Result<ConversationContext, RunError>;
    async fn update_conversation_context(
        &self,
        id: Uuid,
        update: ConversationContextUpdate,
    ) -> Result<ConversationContext, RunError>;
    async fn accept_run(
        &self,
        conversation_id: Uuid,
        request: RunRequest,
    ) -> Result<RunSnapshot, RunError>;
    async fn get_run(&self, run_id: Uuid) -> Result<RunSnapshot, RunError>;
    async fn get_run_by_request(
        &self,
        conversation_id: Uuid,
        client_request_id: Uuid,
    ) -> Result<RunSnapshot, RunError>;
    async fn stop_run(&self, run_id: Uuid) -> Result<RunSnapshot, RunError>;
    fn subscribe(&self, run_id: Uuid) -> Option<broadcast::Receiver<RunEvent>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_modes_have_stable_wire_names() {
        assert_eq!(RuntimeMode::Desktop.as_str(), "desktop");
        assert_eq!(RuntimeMode::Service.as_str(), "service");
    }

    #[test]
    fn runtime_plan_keeps_workspace_path() {
        let plan = RuntimePlan::desktop("data/workspace");
        assert_eq!(plan.workspace_path(), Path::new("data/workspace"));
    }
}
