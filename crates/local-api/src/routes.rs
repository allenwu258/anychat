use std::{collections::HashSet, sync::Arc};

use anychat_core::{
    provider_presets, provider_protocols, AcceptedRun, AnswerSelection, ConversationContext,
    ConversationContextUpdate, ModelRecord, ProviderError, ProviderService, ProviderWrite,
    RunContext, RunError, RunEvent, RunEventKind, RunRequest, RunService, RunSnapshot,
    SelectedAnswer,
};
use anychat_core::{
    Assistant, AssistantCreate, AssistantModelUpdate, AssistantSummary, AssistantUpdate,
    ConversationCreate, ConversationListQuery, ConversationSummary, Page, PageQuery, TurnListQuery,
    TurnPage, WorkspaceError, WorkspaceService,
};
use anychat_core::{
    AssistantPreset, ChatPreferences, ChatPreferencesUpdate, ConversationRoute,
    ConversationRouteUpdate, Draft, DraftUpdate, PresetUpdate,
};
use anychat_core::{BackupService, SearchHit, SearchQuery, SearchService};
use async_stream::stream;
use axum::{
    extract::{Extension, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Version},
    middleware::{self, Next},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{convert::Infallible, time::Duration};
use tokio::sync::broadcast;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use crate::{AccessScope, AuthError, AuthService, BootstrapResponse, SessionClaims};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ApiEntry {
    Desktop,
    Backend,
    Frontend,
}

#[derive(Clone)]
pub struct ApiContext {
    pub auth: AuthService,
    pub entry: ApiEntry,
    pub runtime_mode: &'static str,
    pub runs: Option<std::sync::Arc<dyn RunService>>,
    pub providers: Option<std::sync::Arc<dyn ProviderService>>,
    workspace: Option<Arc<dyn WorkspaceService>>,
    search: Option<Arc<dyn SearchService>>,
    backup: Option<Arc<dyn BackupService>>,
    stream_limit: Arc<Semaphore>,
    allowed_origins: HashSet<String>,
    allowed_hosts: HashSet<String>,
    secure_transport: bool,
}

impl ApiContext {
    pub fn new(
        auth: AuthService,
        entry: ApiEntry,
        runtime_mode: &'static str,
        allowed_origins: impl IntoIterator<Item = String>,
    ) -> Self {
        let allowed_origins: HashSet<String> = allowed_origins.into_iter().collect();
        let allowed_hosts = allowed_origins
            .iter()
            .filter_map(|origin| Url::parse(origin).ok())
            .filter_map(|url| url.host_str().map(|host| host_authority(host, url.port())))
            .collect();
        Self {
            auth,
            entry,
            runtime_mode,
            runs: None,
            providers: None,
            workspace: None,
            search: None,
            backup: None,
            stream_limit: Arc::new(Semaphore::new(if entry == ApiEntry::Desktop {
                4
            } else {
                8
            })),
            allowed_origins,
            allowed_hosts,
            secure_transport: false,
        }
    }

    pub fn with_run_service(mut self, runs: std::sync::Arc<dyn RunService>) -> Self {
        self.runs = Some(runs);
        self
    }

    pub fn with_workspace_service(mut self, workspace: Arc<dyn WorkspaceService>) -> Self {
        self.workspace = Some(workspace);
        self
    }

    pub fn with_search_service(mut self, search: Arc<dyn SearchService>) -> Self {
        self.search = Some(search);
        self
    }

    pub fn with_backup_service(mut self, backup: Arc<dyn BackupService>) -> Self {
        self.backup = Some(backup);
        self
    }

    pub fn with_provider_service(mut self, providers: std::sync::Arc<dyn ProviderService>) -> Self {
        self.providers = Some(providers);
        self
    }

    pub fn with_stream_limit(mut self, stream_limit: Arc<Semaphore>) -> Self {
        self.stream_limit = stream_limit;
        self
    }

    pub fn with_secure_transport(mut self, secure_transport: bool) -> Self {
        self.secure_transport = secure_transport;
        self
    }

    pub fn allowed_origins(&self) -> &HashSet<String> {
        &self.allowed_origins
    }

    pub fn scope_for_origin(&self, origin: &str) -> Option<AccessScope> {
        let origin = canonical_origin(origin)?;
        self.allowed_origins.contains(&origin).then_some(
            if self.entry == ApiEntry::Backend || origin_host_is_loopback(&origin) {
                AccessScope::LocalAdmin
            } else {
                AccessScope::LanChat
            },
        )
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BootstrapRequest {
    ticket: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorBody {
    pub code: &'static str,
    pub message: &'static str,
    pub request_id: Uuid,
    pub retryable: bool,
    pub details: Value,
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    body: ErrorBody,
}

impl ApiError {
    fn from_workspace(error: WorkspaceError) -> Self {
        let (status, code, message) = match error {
            WorkspaceError::NotFound => (
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "找不到指定的助手、对话或轮次。",
            ),
            WorkspaceError::VersionConflict => (
                StatusCode::CONFLICT,
                "VERSION_CONFLICT",
                "内容已更新，请刷新后重试。",
            ),
            WorkspaceError::DefaultAssistant => (
                StatusCode::CONFLICT,
                "DEFAULT_ASSISTANT",
                "默认助手不能删除。",
            ),
            WorkspaceError::AssistantInUse => (
                StatusCode::CONFLICT,
                "ASSISTANT_IN_USE",
                "请先移走助手下的所有会话，包括已归档会话。",
            ),
            WorkspaceError::ModelUnavailable => (
                StatusCode::CONFLICT,
                "MODEL_UNAVAILABLE",
                "请选择可用的聊天模型。",
            ),
            WorkspaceError::IdempotencyConflict => (
                StatusCode::CONFLICT,
                "IDEMPOTENCY_CONFLICT",
                "创建请求已用于其他会话。",
            ),
            WorkspaceError::RunActive => {
                (StatusCode::CONFLICT, "RUN_ACTIVE", "请先停止当前生成任务。")
            }
            WorkspaceError::InvalidCursor => (
                StatusCode::BAD_REQUEST,
                "INVALID_CURSOR",
                "分页已失效，请刷新列表。",
            ),
            WorkspaceError::InvalidInput => (
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "助手、对话或分页参数无效。",
            ),
            WorkspaceError::Storage(_) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "STORAGE_UNAVAILABLE",
                "工作区存储暂不可用。",
            ),
        };
        Self::new(status, code, message)
    }
    fn new(status: StatusCode, code: &'static str, message: &'static str) -> Self {
        Self {
            status,
            body: ErrorBody {
                code,
                message,
                request_id: Uuid::new_v4(),
                retryable: false,
                details: json!({}),
            },
        }
    }

    fn from_auth(error: AuthError) -> Self {
        match error {
            AuthError::BootstrapExpired => Self::new(
                StatusCode::UNAUTHORIZED,
                "BOOTSTRAP_EXPIRED",
                "The startup ticket is invalid or has expired.",
            ),
            AuthError::SessionExpired => Self::new(
                StatusCode::UNAUTHORIZED,
                "SESSION_EXPIRED",
                "The session is invalid or has expired.",
            ),
            AuthError::OriginForbidden => Self::new(
                StatusCode::FORBIDDEN,
                "ORIGIN_FORBIDDEN",
                "The request origin is not authorized.",
            ),
            AuthError::WorkspaceChanged => Self::new(
                StatusCode::CONFLICT,
                "WORKSPACE_CHANGED",
                "The workspace runtime has changed.",
            ),
        }
    }

    fn from_run(error: RunError) -> Self {
        match error {
            RunError::DraftConflict(draft) => {
                let mut error = Self::new(
                    StatusCode::CONFLICT,
                    "DRAFT_CONFLICT",
                    "草稿已在另一窗口更新。",
                );
                error.body.details = json!({ "draft": draft });
                error
            }
            RunError::InvalidRequest => Self::new(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "The chat request is invalid.",
            ),
            RunError::NotFound => Self::new(
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "The requested chat resource was not found.",
            ),
            RunError::VersionConflict => Self::new(
                StatusCode::CONFLICT,
                "VERSION_CONFLICT",
                "The conversation has changed. Reload it before sending.",
            ),
            RunError::IdempotencyConflict => Self::new(
                StatusCode::CONFLICT,
                "IDEMPOTENCY_CONFLICT",
                "The request ID was already used with different input.",
            ),
            RunError::RunActive => Self::new(
                StatusCode::CONFLICT,
                "RUN_ACTIVE",
                "This conversation already has an active run.",
            ),
            RunError::RunLimitReached => Self::new(
                StatusCode::TOO_MANY_REQUESTS,
                "RUN_LIMIT_REACHED",
                "The runtime already has the maximum number of active runs.",
            ),
            RunError::Storage(_) => {
                let mut error = Self::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "STORAGE_UNAVAILABLE",
                    "The chat operation could not be completed because storage is unavailable.",
                );
                error.body.retryable = true;
                error
            }
            RunError::ModelUnavailable => Self::new(
                StatusCode::CONFLICT,
                "MODEL_UNAVAILABLE",
                "The selected model is unavailable. Choose an enabled and verified model route.",
            ),
            RunError::ProviderChanged => Self::new(
                StatusCode::CONFLICT,
                "PROVIDER_CHANGED",
                "Provider settings changed. Refresh the model selection and retry.",
            ),
            RunError::AssistantModelChanged => Self::new(
                StatusCode::CONFLICT,
                "ASSISTANT_MODEL_CHANGED",
                "助手模型已更新，请确认新模型后发送。",
            ),
            RunError::ConversationMoved => Self::new(
                StatusCode::CONFLICT,
                "CONVERSATION_MOVED",
                "会话已移动，请确认当前助手后发送。",
            ),
            RunError::TurnFrozen => Self::new(
                StatusCode::CONFLICT,
                "TURN_FROZEN",
                "Only the latest turn can be changed.",
            ),
            RunError::AnswerNotSuccessful => Self::new(
                StatusCode::CONFLICT,
                "ANSWER_NOT_SUCCESSFUL",
                "Only a successful answer can be selected.",
            ),
            RunError::ContextTooLarge => Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "CONTEXT_TOO_LARGE",
                "系统指令和当前消息超出模型输入预算，请缩短内容或选择更大上下文的模型。",
            ),
            RunError::OutputBudgetInvalid => Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "INVALID_INPUT",
                "输出 token 上限超出当前模型的可用范围。",
            ),
        }
    }

    fn from_provider(error: ProviderError) -> Self {
        match error {
            ProviderError::InvalidInput => Self::new(
                StatusCode::BAD_REQUEST,
                "INVALID_PROVIDER",
                "The provider configuration is invalid.",
            ),
            ProviderError::NotFound => Self::new(
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "The provider or model was not found.",
            ),
            ProviderError::VersionConflict => Self::new(
                StatusCode::CONFLICT,
                "PROVIDER_VERSION_CONFLICT",
                "The provider changed. Reload it before saving.",
            ),
            ProviderError::RemoteDisabled => Self::new(
                StatusCode::CONFLICT,
                "REMOTE_DISABLED",
                "Remote connections are disabled in workspace settings.",
            ),
            ProviderError::RemoteConfirmationRequired => Self::new(
                StatusCode::CONFLICT,
                "REMOTE_CONFIRMATION_REQUIRED",
                "Confirm this remote endpoint before connecting.",
            ),
            ProviderError::CredentialMissing => Self::new(
                StatusCode::CONFLICT,
                "CREDENTIAL_MISSING",
                "Configure a credential for this provider.",
            ),
            ProviderError::UnsupportedOperation => Self::new(
                StatusCode::NOT_IMPLEMENTED,
                "PROVIDER_OPERATION_UNAVAILABLE",
                "This operation is unavailable for the provider protocol.",
            ),
            ProviderError::Upstream(_) => Self::new(
                StatusCode::BAD_GATEWAY,
                "UPSTREAM_FAILED",
                "The upstream provider request failed.",
            ),
            ProviderError::Storage(_) => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "STORAGE_UNAVAILABLE",
                "The provider operation could not be completed.",
            ),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(self.body)).into_response();
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response
    }
}

#[path = "backup.rs"]
mod backup;

pub fn routes(context: ApiContext) -> Router {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/bootstrap", post(bootstrap))
        .route("/api/v1/meta", get(meta))
        .route("/api/v1/provider-protocols", get(list_provider_protocols))
        .route("/api/v1/chat-options", get(chat_options))
        .route("/api/v1/provider-presets", get(list_provider_presets))
        .route("/api/v1/provider-settings", get(get_provider_settings))
        .route(
            "/api/v1/provider-settings/remote",
            axum::routing::put(set_remote_enabled),
        )
        .route(
            "/api/v1/provider-settings/default-model",
            axum::routing::put(set_default_model),
        )
        .route(
            "/api/v1/providers",
            get(list_providers).post(create_provider),
        )
        .route(
            "/api/v1/providers/{provider_id}",
            get(get_provider)
                .patch(update_provider)
                .delete(delete_provider),
        )
        .route(
            "/api/v1/providers/{provider_id}/credential",
            axum::routing::put(put_credential).delete(clear_credential),
        )
        .route(
            "/api/v1/providers/{provider_id}/confirm-remote",
            post(confirm_remote),
        )
        .route(
            "/api/v1/providers/{provider_id}/test",
            post(test_connection),
        )
        .route(
            "/api/v1/providers/{provider_id}/models",
            get(list_models).post(add_model),
        )
        .route(
            "/api/v1/providers/{provider_id}/models/refresh",
            post(refresh_models),
        )
        .route(
            "/api/v1/models/{model_id}",
            axum::routing::patch(update_model).delete(delete_model),
        )
        .route("/api/v1/models/{model_id}/test", post(test_model))
        .route("/api/v1/workspace/events", get(workspace_events))
        .route("/api/v1/search", get(search_workspace))
        .route("/api/v1/backup", get(backup::export))
        .route("/api/v1/restore/preview", post(backup::preview))
        .route("/api/v1/restore/commit", post(backup::commit))
        .route(
            "/api/v1/conversations/{conversation_id}/export",
            get(export_conversation),
        )
        .route(
            "/api/v1/assistants",
            get(list_assistants).post(create_assistant),
        )
        .route(
            "/api/v1/assistants/{id}",
            get(get_assistant)
                .patch(update_assistant)
                .delete(delete_assistant),
        )
        .route(
            "/api/v1/assistants/{id}/summary",
            get(get_assistant_summary),
        )
        .route(
            "/api/v1/assistants/{id}/model",
            axum::routing::patch(set_assistant_model),
        )
        .route(
            "/api/v1/assistants/{id}/conversations",
            get(list_assistant_conversations).post(create_conversation),
        )
        .route("/api/v1/conversations", get(list_conversations))
        .route(
            "/api/v1/conversations/{conversation_id}",
            get(get_conversation)
                .patch(set_conversation_route)
                .delete(delete_conversation),
        )
        .route(
            "/api/v1/conversations/{conversation_id}/draft",
            get(get_draft).put(save_draft),
        )
        .route(
            "/api/v1/presets",
            get(list_assistant_presets).post(create_assistant_preset),
        )
        .route(
            "/api/v1/presets/{preset_id}",
            axum::routing::patch(update_assistant_preset).delete(delete_assistant_preset),
        )
        .route(
            "/api/v1/settings",
            get(get_chat_preferences).patch(update_chat_preferences),
        )
        .route(
            "/api/v1/conversations/{conversation_id}/turns",
            get(list_turns),
        )
        .route(
            "/api/v1/conversations/{conversation_id}/runs",
            post(accept_run).get(get_run_by_request),
        )
        .route("/api/v1/runs/{run_id}", get(get_run))
        .route("/api/v1/runs/{run_id}/context", get(get_run_context))
        .route("/api/v1/turns/{turn_id}/runs", get(list_turn_runs))
        .route(
            "/api/v1/turns/{turn_id}/selection",
            axum::routing::patch(select_answer),
        )
        .route(
            "/api/v1/conversations/{conversation_id}/context",
            get(get_conversation_context).patch(update_conversation_context),
        )
        .route("/api/v1/runs/{run_id}/stop", post(stop_run))
        .route("/api/v1/runs/{run_id}/events", get(run_events))
        .with_state(context)
}

pub fn apply_request_guard(router: Router, context: ApiContext) -> Router {
    router.layer(middleware::from_fn_with_state(context, validate_request))
}

async fn health(State(context): State<ApiContext>) -> impl IntoResponse {
    let mut response = Json(json!({
        "status": "ok",
        "apiVersion": "v1",
        "runtimeMode": context.runtime_mode,
    }))
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn bootstrap(
    State(context): State<ApiContext>,
    headers: HeaderMap,
    Json(request): Json<BootstrapRequest>,
) -> Result<Json<BootstrapResponse>, ApiError> {
    let origin = request_origin(&headers).ok_or_else(|| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "ORIGIN_FORBIDDEN",
            "The request must include an authorized origin.",
        )
    })?;
    context
        .auth
        .exchange_ticket(&request.ticket, context.entry, &origin)
        .map(Json)
        .map_err(ApiError::from_auth)
}

async fn meta(
    State(context): State<ApiContext>,
    Extension(claims): Extension<SessionClaims>,
) -> Result<Json<crate::MetaResponse>, ApiError> {
    let data_version = match &context.runs {
        Some(runs) => runs.data_version().await.map_err(ApiError::from_run)?,
        None => context.auth.meta_response(claims.scope).data_version,
    };
    Ok(Json(context.auth.meta_response_with_data_version(
        claims.scope,
        data_version,
    )))
}

async fn list_provider_protocols() -> Json<Vec<anychat_core::ProviderProtocol>> {
    Json(provider_protocols())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChatModelOption {
    id: Uuid,
    display_name: String,
    provider_name: String,
    connection_kind: String,
    provider_revision: i64,
    model_route_revision: i64,
    chat_mode: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChatOptions {
    default_model_id: Option<Uuid>,
    models: Vec<ChatModelOption>,
    theme: String,
    send_shortcut: String,
}

async fn chat_options(State(context): State<ApiContext>) -> Result<Json<ChatOptions>, ApiError> {
    let service = providers_service(&context)?;
    let settings = run_service(&context)?
        .chat_preferences()
        .await
        .map_err(ApiError::from_run)?;
    let providers = service
        .list_providers()
        .await
        .map_err(ApiError::from_provider)?;
    let mut models = Vec::new();
    for provider in providers.into_iter().filter(|provider| {
        provider.enabled
            && provider.credential_status != "missing"
            && (provider.connection_kind == "local"
                || (settings.remote_enabled && provider.remote_confirmed))
    }) {
        let entries = match service.list_models(provider.id).await {
            Ok(entries) => entries,
            Err(ProviderError::NotFound) => continue,
            Err(error) => return Err(ApiError::from_provider(error)),
        };
        models.extend(
            entries
                .into_iter()
                .filter(|model| {
                    model.enabled
                        && model.routing_state == "ready"
                        && matches!(model.chat_mode.as_str(), "supported" | "manual_unverified")
                })
                .map(|model| ChatModelOption {
                    id: model.id,
                    display_name: model.alias.unwrap_or(model.display_name),
                    provider_name: provider.name.clone(),
                    connection_kind: provider.connection_kind.clone(),
                    provider_revision: provider.execution_revision,
                    model_route_revision: model.route_revision,
                    chat_mode: model.chat_mode,
                }),
        );
    }
    Ok(Json(ChatOptions {
        default_model_id: settings.default_model_id,
        models,
        theme: settings.theme,
        send_shortcut: settings.send_shortcut,
    }))
}

async fn list_provider_presets() -> Json<Vec<anychat_core::ProviderPreset>> {
    Json(provider_presets())
}

async fn get_provider_settings(
    State(context): State<ApiContext>,
) -> Result<Json<anychat_core::ProviderSettings>, ApiError> {
    providers_service(&context)?
        .provider_settings()
        .await
        .map(Json)
        .map_err(ApiError::from_provider)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RemoteSettingsRequest {
    enabled: bool,
}

async fn set_remote_enabled(
    State(context): State<ApiContext>,
    Json(request): Json<RemoteSettingsRequest>,
) -> Result<StatusCode, ApiError> {
    providers_service(&context)?
        .set_remote_enabled(request.enabled)
        .await
        .map_err(ApiError::from_provider)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DefaultModelRequest {
    model_id: Option<Uuid>,
}

async fn set_default_model(
    State(context): State<ApiContext>,
    Json(request): Json<DefaultModelRequest>,
) -> Result<StatusCode, ApiError> {
    providers_service(&context)?
        .set_default_model(request.model_id)
        .await
        .map_err(ApiError::from_provider)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_providers(
    State(context): State<ApiContext>,
) -> Result<Json<Vec<anychat_core::ProviderRecord>>, ApiError> {
    providers_service(&context)?
        .list_providers()
        .await
        .map(Json)
        .map_err(ApiError::from_provider)
}

async fn create_provider(
    State(context): State<ApiContext>,
    Json(request): Json<ProviderWrite>,
) -> Result<(StatusCode, Json<anychat_core::ProviderRecord>), ApiError> {
    let provider = providers_service(&context)?
        .create_provider(request)
        .await
        .map_err(ApiError::from_provider)?;
    Ok((StatusCode::CREATED, Json(provider)))
}

async fn get_provider(
    State(context): State<ApiContext>,
    Path(provider_id): Path<Uuid>,
) -> Result<Json<anychat_core::ProviderRecord>, ApiError> {
    providers_service(&context)?
        .list_providers()
        .await
        .map_err(ApiError::from_provider)?
        .into_iter()
        .find(|provider| provider.id == provider_id)
        .map(Json)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "The provider was not found.",
            )
        })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExpectedVersionRequest {
    expected_version: i64,
}

async fn update_provider(
    State(context): State<ApiContext>,
    Path(provider_id): Path<Uuid>,
    Json(request): Json<ProviderVersionedWrite>,
) -> Result<Json<anychat_core::ProviderRecord>, ApiError> {
    let provider = ProviderWrite {
        preset_id: None,
        preset_version: None,
        name: request.name,
        protocol: request.protocol,
        base_url: request.base_url,
        connection_kind: request.connection_kind,
        auth_kind: request.auth_kind,
        compat_options: request.compat_options,
        enabled: request.enabled,
    };
    providers_service(&context)?
        .update_provider(provider_id, request.expected_version, provider)
        .await
        .map(Json)
        .map_err(ApiError::from_provider)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProviderVersionedWrite {
    expected_version: i64,
    name: String,
    protocol: String,
    base_url: String,
    connection_kind: String,
    auth_kind: String,
    #[serde(default = "empty_object")]
    compat_options: Value,
    #[serde(default = "enabled_by_default")]
    enabled: bool,
}

fn empty_object() -> Value {
    json!({})
}
fn enabled_by_default() -> bool {
    true
}

async fn delete_provider(
    State(context): State<ApiContext>,
    Path(provider_id): Path<Uuid>,
    Json(request): Json<ExpectedVersionRequest>,
) -> Result<StatusCode, ApiError> {
    providers_service(&context)?
        .delete_provider(provider_id, request.expected_version)
        .await
        .map_err(ApiError::from_provider)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CredentialRequest {
    expected_version: i64,
    secret: String,
}

async fn put_credential(
    State(context): State<ApiContext>,
    Path(provider_id): Path<Uuid>,
    Json(request): Json<CredentialRequest>,
) -> Result<Json<anychat_core::ProviderRecord>, ApiError> {
    providers_service(&context)?
        .put_credential(provider_id, request.expected_version, request.secret)
        .await
        .map(Json)
        .map_err(ApiError::from_provider)
}

async fn clear_credential(
    State(context): State<ApiContext>,
    Path(provider_id): Path<Uuid>,
    Json(request): Json<ExpectedVersionRequest>,
) -> Result<Json<anychat_core::ProviderRecord>, ApiError> {
    providers_service(&context)?
        .clear_credential(provider_id, request.expected_version)
        .await
        .map(Json)
        .map_err(ApiError::from_provider)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExpectedExecutionRequest {
    expected_execution_revision: i64,
}

async fn confirm_remote(
    State(context): State<ApiContext>,
    Path(provider_id): Path<Uuid>,
    Json(request): Json<ExpectedExecutionRequest>,
) -> Result<Json<anychat_core::ProviderRecord>, ApiError> {
    providers_service(&context)?
        .confirm_remote(provider_id, request.expected_execution_revision)
        .await
        .map(Json)
        .map_err(ApiError::from_provider)
}

async fn test_connection(
    State(context): State<ApiContext>,
    Path(provider_id): Path<Uuid>,
) -> Result<Json<anychat_core::ProviderCheckResult>, ApiError> {
    providers_service(&context)?
        .test_connection(provider_id)
        .await
        .map(Json)
        .map_err(ApiError::from_provider)
}

async fn list_models(
    State(context): State<ApiContext>,
    Path(provider_id): Path<Uuid>,
) -> Result<Json<Vec<ModelRecord>>, ApiError> {
    providers_service(&context)?
        .list_models(provider_id)
        .await
        .map(Json)
        .map_err(ApiError::from_provider)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateModelRequest {
    expected_provider_version: i64,
    upstream_id: String,
    display_name: String,
}

async fn add_model(
    State(context): State<ApiContext>,
    Path(provider_id): Path<Uuid>,
    Json(request): Json<CreateModelRequest>,
) -> Result<(StatusCode, Json<ModelRecord>), ApiError> {
    let model = providers_service(&context)?
        .add_model(
            provider_id,
            request.expected_provider_version,
            request.upstream_id,
            request.display_name,
        )
        .await
        .map_err(ApiError::from_provider)?;
    Ok((StatusCode::CREATED, Json(model)))
}

async fn refresh_models(
    State(context): State<ApiContext>,
    Path(provider_id): Path<Uuid>,
) -> Result<Json<anychat_core::CatalogRefreshResult>, ApiError> {
    providers_service(&context)?
        .refresh_models(provider_id)
        .await
        .map(Json)
        .map_err(ApiError::from_provider)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateModelRequest {
    expected_version: i64,
    alias: Option<String>,
    enabled: bool,
    chat_mode: String,
}

async fn update_model(
    State(context): State<ApiContext>,
    Path(model_id): Path<Uuid>,
    Json(request): Json<UpdateModelRequest>,
) -> Result<Json<ModelRecord>, ApiError> {
    providers_service(&context)?
        .update_model(
            model_id,
            request.expected_version,
            request.alias,
            request.enabled,
            request.chat_mode,
        )
        .await
        .map(Json)
        .map_err(ApiError::from_provider)
}

async fn delete_model(
    State(context): State<ApiContext>,
    Path(model_id): Path<Uuid>,
    Json(request): Json<ExpectedVersionRequest>,
) -> Result<StatusCode, ApiError> {
    providers_service(&context)?
        .delete_model(model_id, request.expected_version)
        .await
        .map_err(ApiError::from_provider)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn test_model(
    State(context): State<ApiContext>,
    Path(model_id): Path<Uuid>,
) -> Result<Json<anychat_core::ProviderCheckResult>, ApiError> {
    providers_service(&context)?
        .test_model(model_id)
        .await
        .map(Json)
        .map_err(ApiError::from_provider)
}

fn providers_service(context: &ApiContext) -> Result<&Arc<dyn ProviderService>, ApiError> {
    context.providers.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "PROVIDER_SERVICE_UNAVAILABLE",
            "The provider service is not ready.",
        )
    })
}

fn run_service(context: &ApiContext) -> Result<&std::sync::Arc<dyn RunService>, ApiError> {
    context.runs.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "STORAGE_UNAVAILABLE",
            "The chat runtime is not ready.",
        )
    })
}

async fn list_conversations(
    State(context): State<ApiContext>,
    Query(query): Query<ConversationListQuery>,
) -> Result<Json<Page>, ApiError> {
    workspace(&context)?
        .list_conversations_page(query)
        .await
        .map(Json)
        .map_err(ApiError::from_workspace)
}

async fn list_assistant_conversations(
    State(context): State<ApiContext>,
    Path(id): Path<Uuid>,
    Query(mut query): Query<ConversationListQuery>,
) -> Result<Json<Page>, ApiError> {
    query.assistant_id = Some(id);
    workspace(&context)?
        .list_conversations_page(query)
        .await
        .map(Json)
        .map_err(ApiError::from_workspace)
}

async fn create_conversation(
    State(context): State<ApiContext>,
    Path(id): Path<Uuid>,
    Json(request): Json<ConversationCreate>,
) -> Result<(StatusCode, Json<ConversationSummary>), ApiError> {
    workspace(&context)?
        .create_conversation_in(id, request)
        .await
        .map(|conversation| (StatusCode::CREATED, Json(conversation)))
        .map_err(ApiError::from_workspace)
}

async fn list_turns(
    State(context): State<ApiContext>,
    Path(conversation_id): Path<Uuid>,
    Query(query): Query<TurnListQuery>,
) -> Result<Json<TurnPage>, ApiError> {
    workspace(&context)?
        .page_turns(conversation_id, query)
        .await
        .map(Json)
        .map_err(ApiError::from_workspace)
}

fn workspace(context: &ApiContext) -> Result<&dyn WorkspaceService, ApiError> {
    context
        .workspace
        .as_deref()
        .ok_or_else(|| ApiError::from_workspace(WorkspaceError::Storage("not configured".into())))
}

fn search_service(context: &ApiContext) -> Result<&dyn SearchService, ApiError> {
    context
        .search
        .as_deref()
        .ok_or_else(|| ApiError::from_workspace(WorkspaceError::Storage("not configured".into())))
}

async fn search_workspace(
    State(context): State<ApiContext>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<Page<SearchHit>>, ApiError> {
    search_service(&context)?
        .search(query)
        .await
        .map(Json)
        .map_err(ApiError::from_workspace)
}

async fn export_conversation(
    State(context): State<ApiContext>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let export = search_service(&context)?
        .export_markdown(id)
        .await
        .map_err(ApiError::from_workspace)?;
    let filename: String = url::form_urlencoded::byte_serialize(export.filename.as_bytes())
        .collect::<String>()
        .replace('+', "%20");
    let disposition =
        format!("attachment; filename=\"conversation-{id}.md\"; filename*=UTF-8''{filename}");
    let stream = async_stream::try_stream! {
        use std::pin::pin;
        use std::future::poll_fn;
        let mut stream = pin!(export.stream);
        while let Some(part) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            let data = part?;
            yield axum::body::Bytes::from(data);
        }
    };
    let stream: std::pin::Pin<
        Box<dyn Stream<Item = Result<axum::body::Bytes, WorkspaceError>> + Send>,
    > = Box::pin(stream);
    Ok((
        [
            (header::CONTENT_TYPE, "text/markdown; charset=utf-8"),
            (header::CONTENT_DISPOSITION, disposition.as_str()),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response())
}

async fn get_conversation(
    State(context): State<ApiContext>,
    Path(id): Path<Uuid>,
) -> Result<Json<ConversationSummary>, ApiError> {
    workspace(&context)?
        .get_conversation(id)
        .await
        .map(Json)
        .map_err(ApiError::from_workspace)
}

async fn delete_conversation(
    State(context): State<ApiContext>,
    Path(id): Path<Uuid>,
    Json(request): Json<ExpectedVersionRequest>,
) -> Result<StatusCode, ApiError> {
    workspace(&context)?
        .delete_conversation(id, request.expected_version)
        .await
        .map_err(ApiError::from_workspace)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_assistants(
    State(context): State<ApiContext>,
    Query(query): Query<PageQuery>,
) -> Result<Json<Page<AssistantSummary>>, ApiError> {
    workspace(&context)?
        .list_assistants(query)
        .await
        .map(Json)
        .map_err(ApiError::from_workspace)
}

async fn get_assistant(
    State(context): State<ApiContext>,
    Path(id): Path<Uuid>,
) -> Result<Json<Assistant>, ApiError> {
    workspace(&context)?
        .get_assistant(id)
        .await
        .map(Json)
        .map_err(ApiError::from_workspace)
}

async fn get_assistant_summary(
    State(context): State<ApiContext>,
    Path(id): Path<Uuid>,
) -> Result<Json<AssistantSummary>, ApiError> {
    workspace(&context)?
        .get_assistant(id)
        .await
        .map(|assistant| Json(assistant.summary))
        .map_err(ApiError::from_workspace)
}

async fn create_assistant(
    State(context): State<ApiContext>,
    Json(input): Json<AssistantCreate>,
) -> Result<(StatusCode, Json<Assistant>), ApiError> {
    workspace(&context)?
        .create_assistant(input)
        .await
        .map(|assistant| (StatusCode::CREATED, Json(assistant)))
        .map_err(ApiError::from_workspace)
}

async fn update_assistant(
    State(context): State<ApiContext>,
    Path(id): Path<Uuid>,
    Json(input): Json<AssistantUpdate>,
) -> Result<Json<Assistant>, ApiError> {
    workspace(&context)?
        .update_assistant(id, input)
        .await
        .map(Json)
        .map_err(ApiError::from_workspace)
}

async fn set_assistant_model(
    State(context): State<ApiContext>,
    Extension(claims): Extension<SessionClaims>,
    Path(id): Path<Uuid>,
    Json(input): Json<AssistantModelUpdate>,
) -> Result<Json<AssistantSummary>, ApiError> {
    if claims.scope == AccessScope::LanChat && input.model_id.is_none() {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "SCOPE_FORBIDDEN",
            "清空助手模型需要本机管理权限。",
        ));
    }
    workspace(&context)?
        .set_assistant_model(id, input)
        .await
        .map(Json)
        .map_err(ApiError::from_workspace)
}

async fn delete_assistant(
    State(context): State<ApiContext>,
    Path(id): Path<Uuid>,
    Query(query): Query<ExpectedVersionRequest>,
) -> Result<StatusCode, ApiError> {
    workspace(&context)?
        .delete_assistant(id, query.expected_version)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(ApiError::from_workspace)
}

async fn get_draft(
    State(context): State<ApiContext>,
    Path(id): Path<Uuid>,
) -> Result<Json<Draft>, ApiError> {
    run_service(&context)?
        .get_draft(id)
        .await
        .map(Json)
        .map_err(ApiError::from_run)
}

async fn save_draft(
    State(context): State<ApiContext>,
    Path(id): Path<Uuid>,
    Json(update): Json<DraftUpdate>,
) -> Result<Json<Draft>, ApiError> {
    run_service(&context)?
        .save_draft(id, update)
        .await
        .map(Json)
        .map_err(ApiError::from_run)
}

async fn list_assistant_presets(
    State(context): State<ApiContext>,
) -> Result<Json<Vec<AssistantPreset>>, ApiError> {
    run_service(&context)?
        .list_presets()
        .await
        .map(Json)
        .map_err(ApiError::from_run)
}

async fn create_assistant_preset(
    State(context): State<ApiContext>,
    Json(update): Json<PresetUpdate>,
) -> Result<(StatusCode, Json<AssistantPreset>), ApiError> {
    let preset = run_service(&context)?
        .save_preset(None, update)
        .await
        .map_err(ApiError::from_run)?;
    Ok((StatusCode::CREATED, Json(preset)))
}

async fn update_assistant_preset(
    State(context): State<ApiContext>,
    Path(id): Path<Uuid>,
    Json(update): Json<PresetUpdate>,
) -> Result<Json<AssistantPreset>, ApiError> {
    run_service(&context)?
        .save_preset(Some(id), update)
        .await
        .map(Json)
        .map_err(ApiError::from_run)
}

async fn delete_assistant_preset(
    State(context): State<ApiContext>,
    Path(id): Path<Uuid>,
    Json(request): Json<ExpectedVersionRequest>,
) -> Result<StatusCode, ApiError> {
    run_service(&context)?
        .delete_preset(id, request.expected_version)
        .await
        .map_err(ApiError::from_run)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_conversation_route(
    State(context): State<ApiContext>,
    Extension(claims): Extension<SessionClaims>,
    Path(id): Path<Uuid>,
    Json(update): Json<ConversationRouteUpdate>,
) -> Result<Json<ConversationRoute>, ApiError> {
    if claims.scope == AccessScope::LanChat
        && (update.assistant_id.is_some()
            || update.expected_assistant_version.is_some()
            || update.pinned.is_some()
            || update.archived.is_some()
            || update.system_prompt.is_some()
            || update.params.is_some()
            || update.history_turn_limit.is_some())
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "SCOPE_FORBIDDEN",
            "局域网会话更新仅支持修改标题。",
        ));
    }
    run_service(&context)?
        .set_conversation_route(id, update)
        .await
        .map(Json)
        .map_err(ApiError::from_run)
}

async fn get_chat_preferences(
    State(context): State<ApiContext>,
) -> Result<Json<ChatPreferences>, ApiError> {
    run_service(&context)?
        .chat_preferences()
        .await
        .map(Json)
        .map_err(ApiError::from_run)
}

async fn update_chat_preferences(
    State(context): State<ApiContext>,
    Json(update): Json<ChatPreferencesUpdate>,
) -> Result<Json<ChatPreferences>, ApiError> {
    run_service(&context)?
        .update_chat_preferences(update)
        .await
        .map(Json)
        .map_err(ApiError::from_run)
}

async fn list_turn_runs(
    State(context): State<ApiContext>,
    Path(turn_id): Path<Uuid>,
    Query(query): Query<PageQuery>,
) -> Result<Json<Page<RunSnapshot>>, ApiError> {
    workspace(&context)?
        .page_turn_runs(turn_id, query)
        .await
        .map(Json)
        .map_err(ApiError::from_workspace)
}

async fn select_answer(
    State(context): State<ApiContext>,
    Path(turn_id): Path<Uuid>,
    Json(request): Json<AnswerSelection>,
) -> Result<Json<SelectedAnswer>, ApiError> {
    run_service(&context)?
        .select_answer(turn_id, request)
        .await
        .map(Json)
        .map_err(ApiError::from_run)
}

async fn get_run_context(
    State(context): State<ApiContext>,
    Path(run_id): Path<Uuid>,
) -> Result<Json<RunContext>, ApiError> {
    run_service(&context)?
        .get_run_context(run_id)
        .await
        .map(Json)
        .map_err(ApiError::from_run)
}

async fn get_conversation_context(
    State(context): State<ApiContext>,
    Path(conversation_id): Path<Uuid>,
) -> Result<Json<ConversationContext>, ApiError> {
    run_service(&context)?
        .get_conversation_context(conversation_id)
        .await
        .map(Json)
        .map_err(ApiError::from_run)
}

async fn update_conversation_context(
    State(context): State<ApiContext>,
    Path(conversation_id): Path<Uuid>,
    Json(update): Json<ConversationContextUpdate>,
) -> Result<Json<ConversationContext>, ApiError> {
    run_service(&context)?
        .update_conversation_context(conversation_id, update)
        .await
        .map(Json)
        .map_err(ApiError::from_run)
}

async fn accept_run(
    State(context): State<ApiContext>,
    Path(conversation_id): Path<Uuid>,
    Json(request): Json<RunRequest>,
) -> Result<
    (
        StatusCode,
        [(header::HeaderName, String); 1],
        Json<AcceptedRun>,
    ),
    ApiError,
> {
    let snapshot = run_service(&context)?
        .accept_run(conversation_id, request)
        .await
        .map_err(ApiError::from_run)?;
    let location = format!("/api/v1/runs/{}", snapshot.run_id);
    Ok((
        StatusCode::ACCEPTED,
        [(header::LOCATION, location)],
        Json(AcceptedRun {
            run_id: snapshot.run_id,
            turn_id: snapshot.turn_id,
            state: snapshot.state,
            revision: snapshot.revision,
        }),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RunRequestQuery {
    client_request_id: Uuid,
}

async fn get_run_by_request(
    State(context): State<ApiContext>,
    Path(conversation_id): Path<Uuid>,
    Query(query): Query<RunRequestQuery>,
) -> Result<Json<RunSnapshot>, ApiError> {
    run_service(&context)?
        .get_run_by_request(conversation_id, query.client_request_id)
        .await
        .map(Json)
        .map_err(ApiError::from_run)
}

async fn get_run(
    State(context): State<ApiContext>,
    Path(run_id): Path<Uuid>,
) -> Result<Json<RunSnapshot>, ApiError> {
    run_service(&context)?
        .get_run(run_id)
        .await
        .map(Json)
        .map_err(ApiError::from_run)
}

async fn stop_run(
    State(context): State<ApiContext>,
    Path(run_id): Path<Uuid>,
) -> Result<Json<RunSnapshot>, ApiError> {
    run_service(&context)?
        .stop_run(run_id)
        .await
        .map(Json)
        .map_err(ApiError::from_run)
}

async fn run_events(
    State(context): State<ApiContext>,
    Extension(claims): Extension<SessionClaims>,
    Path(run_id): Path<Uuid>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let permit = acquire_stream_permit(&context)?;
    let service = run_service(&context)?.clone();
    let receiver = service.subscribe(run_id);
    let initial = service.get_run(run_id).await.map_err(ApiError::from_run)?;
    let epoch = context.auth.epoch();
    let cancellation = claims.cancellation.clone();
    let event_stream = follow_run_events(service, receiver, initial, epoch, cancellation, permit);
    Ok(Sse::new(event_stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

async fn workspace_events(
    State(context): State<ApiContext>,
    Extension(claims): Extension<SessionClaims>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let permit = acquire_stream_permit(&context)?;
    let service = run_service(&context)?.clone();
    let initial_version = service.data_version().await.map_err(ApiError::from_run)?;
    let epoch = context.auth.epoch();
    let cancellation = claims.cancellation.clone();
    let event_stream = stream! {
        let _permit = permit;
        let mut current_version = initial_version;
        let ready = Event::default().event("ready").id(current_version.to_string())
            .json_data(json!({ "epoch": epoch, "dataVersion": current_version }));
        if let Ok(event) = ready { yield Ok(event); }
        loop {
            tokio::select! {
                _ = cancellation.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(500)) => {
                    let Ok(next_version) = service.data_version().await else { return };
                    if next_version <= current_version { continue; }
                    current_version = next_version;
                    let event = Event::default()
                        .event("invalidate")
                        .id(current_version.to_string())
                        .json_data(json!({
                            "epoch": epoch,
                            "dataVersion": current_version,
                            "scope": "conversations"
                        }));
                    let Ok(event) = event else { return };
                    yield Ok(event);
                }
            }
        }
    };
    Ok(Sse::new(event_stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

fn follow_run_events(
    service: std::sync::Arc<dyn RunService>,
    mut receiver: Option<broadcast::Receiver<RunEvent>>,
    initial: RunSnapshot,
    epoch: Uuid,
    cancellation: CancellationToken,
    permit: OwnedSemaphorePermit,
) -> impl Stream<Item = Result<Event, Infallible>> {
    stream! {
        let _permit = permit;
        let mut revision = initial.revision;
        let terminal = is_terminal(&initial.state);
        if terminal {
            yield Ok(snapshot_event("terminal", epoch, &initial));
            return;
        }
        yield Ok(snapshot_event("snapshot", epoch, &initial));
        loop {
            let event = tokio::select! {
                _ = cancellation.cancelled() => return,
                event = async { receiver.as_mut().expect("receiver branch is available").recv().await }, if receiver.is_some() => Some(event),
                _ = tokio::time::sleep(Duration::from_millis(500)), if receiver.is_none() => None,
            };
            let event = match event {
                Some(Ok(event)) if event.revision <= revision => continue,
                Some(Ok(event)) if event.base_revision != revision => {
                    let Ok(snapshot) = service.get_run(initial.run_id).await else { return };
                    revision = snapshot.revision;
                    let terminal = is_terminal(&snapshot.state);
                    yield Ok(snapshot_event(if terminal { "terminal" } else { "snapshot" }, epoch, &snapshot));
                    if terminal { return; }
                    continue;
                }
                Some(Ok(event)) => event,
                Some(Err(broadcast::error::RecvError::Lagged(_))) | None => {
                    let Ok(snapshot) = service.get_run(initial.run_id).await else { return };
                    if snapshot.revision > revision {
                        revision = snapshot.revision;
                        let terminal = is_terminal(&snapshot.state);
                        yield Ok(snapshot_event(if terminal { "terminal" } else { "snapshot" }, epoch, &snapshot));
                        if terminal { return; }
                    }
                    continue;
                }
                Some(Err(broadcast::error::RecvError::Closed)) => {
                    receiver = None;
                    continue;
                }
            };
            revision = event.revision;
            let (event_name, payload) = match event.kind {
                RunEventKind::Delta { text_delta, reasoning_delta, output } => ("delta", json!({
                    "epoch": event.epoch,
                    "runId": event.run_id,
                    "baseRevision": event.base_revision,
                    "revision": event.revision,
                    "textDelta": text_delta,
                    "reasoningDelta": reasoning_delta,
                    "answerStartedAt": output.answer_started_at,
                    "reasoning": output.reasoning,
                })),
                RunEventKind::State { state, dispatch_state, output } => ("state", json!({
                    "epoch": event.epoch,
                    "runId": event.run_id,
                    "baseRevision": event.base_revision,
                    "revision": event.revision,
                    "state": state,
                    "dispatchState": dispatch_state,
                    "answerStartedAt": output.answer_started_at,
                    "reasoning": output.reasoning,
                })),
                RunEventKind::Terminal { snapshot } => {
                    let mut payload = serde_json::to_value(snapshot.as_ref()).unwrap_or_else(|_| json!({}));
                    if let Value::Object(fields) = &mut payload {
                        fields.insert("epoch".into(), json!(event.epoch));
                    }
                    ("terminal", payload)
                }
            };
            let sse_event = Event::default().event(event_name).id(event.revision.to_string());
            let Ok(sse_event) = sse_event.json_data(payload) else { return };
            let terminal = event_name == "terminal";
            yield Ok(sse_event);
            if terminal { return; }
        }
    }
}

fn acquire_stream_permit(context: &ApiContext) -> Result<OwnedSemaphorePermit, ApiError> {
    context
        .stream_limit
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "SUBSCRIPTION_LIMIT_REACHED",
                "The runtime has reached its event-stream connection limit.",
            )
        })
}

fn snapshot_event(name: &str, epoch: Uuid, snapshot: &RunSnapshot) -> Event {
    let mut payload = serde_json::to_value(snapshot).unwrap_or_else(|_| json!({}));
    if let Value::Object(fields) = &mut payload {
        fields.insert("epoch".into(), json!(epoch));
    }
    Event::default()
        .event(name)
        .id(snapshot.revision.to_string())
        .json_data(payload)
        .unwrap_or_else(|_| Event::default().data("{}"))
}

fn is_terminal(state: &str) -> bool {
    matches!(state, "succeeded" | "stopped" | "failed" | "interrupted")
}

async fn validate_request(
    State(context): State<ApiContext>,
    mut request: Request,
    next: Next,
) -> Response {
    if !valid_host(&request, &context.allowed_hosts) {
        return secure_response(
            ApiError::new(
                StatusCode::FORBIDDEN,
                "ORIGIN_FORBIDDEN",
                "The request host is not authorized.",
            )
            .into_response(),
            &context,
            true,
        );
    }

    let path = request.uri().path();
    let is_api = path.starts_with("/api/v1/");
    let is_bootstrap = path == "/api/v1/bootstrap";
    let is_health = path == "/api/v1/health";
    let unsafe_method = !matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    let restore_commit = path == "/api/v1/restore/commit" && request.method() == Method::POST;
    let restore_preview = path == "/api/v1/restore/preview" && request.method() == Method::POST;
    let origin = request_origin(request.headers());
    let origin_was_sent = request.headers().contains_key(header::ORIGIN);

    if (is_bootstrap || unsafe_method || origin_was_sent) && origin.is_none() {
        return secure_response(
            ApiError::new(
                StatusCode::FORBIDDEN,
                "ORIGIN_FORBIDDEN",
                "The request must include an authorized origin.",
            )
            .into_response(),
            &context,
            is_api,
        );
    }
    if let Some(origin) = origin {
        if !context.allowed_origins.contains(&origin) {
            return secure_response(
                ApiError::from_auth(AuthError::OriginForbidden).into_response(),
                &context,
                is_api,
            );
        }
    }
    if is_health || is_bootstrap || !path.starts_with("/api/v1/") {
        return secure_response(next.run(request).await, &context, is_api);
    }

    let token = match bearer_token(request.headers()) {
        Some(token) => token,
        None => {
            return secure_response(
                ApiError::from_auth(AuthError::SessionExpired).into_response(),
                &context,
                true,
            );
        }
    };
    let claims = match context.auth.authenticate(
        &token,
        context.entry,
        request_origin(request.headers()).as_deref(),
    ) {
        Ok(claims) => claims,
        Err(error) => {
            return secure_response(ApiError::from_auth(error).into_response(), &context, true);
        }
    };

    if claims.scope == AccessScope::LanChat && !lan_route_allowed(request.method(), path) {
        return secure_response(
            ApiError::new(
                StatusCode::FORBIDDEN,
                "SCOPE_FORBIDDEN",
                "This operation is only available through a local management entry.",
            )
            .into_response(),
            &context,
            true,
        );
    }

    // Hold admission until the handler returns its response. Streaming bodies use session cancellation.
    let _admission = if restore_commit {
        None
    } else if unsafe_method {
        match context.auth.mutations.try_read() {
            Ok(guard) if !restore_preview => Some(guard),
            Ok(_) => None,
            Err(_) => return secure_response(backup::restoring().into_response(), &context, true),
        }
    } else {
        Some(context.auth.mutations.read().await)
    };
    if claims.cancellation.is_cancelled() {
        return secure_response(
            ApiError::from_auth(AuthError::SessionExpired).into_response(),
            &context,
            true,
        );
    }
    if unsafe_method {
        let epoch = request
            .headers()
            .get("x-workspace-epoch")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| Uuid::parse_str(value).ok());
        if epoch != Some(claims.epoch) || context.auth.epoch() != claims.epoch {
            let mut error = ApiError::new(
                StatusCode::CONFLICT,
                "WORKSPACE_CHANGED",
                "The workspace runtime has changed. Refresh workspace metadata and retry.",
            );
            error.body.details = json!({ "epoch": context.auth.epoch() });
            return secure_response(error.into_response(), &context, true);
        }
    }

    request.extensions_mut().insert(claims.clone());
    let response = next.run(request).await;
    if !unsafe_method && claims.cancellation.is_cancelled() {
        return secure_response(
            ApiError::from_auth(AuthError::SessionExpired).into_response(),
            &context,
            true,
        );
    }
    secure_response(response, &context, true)
}

fn secure_response(mut response: Response, context: &ApiContext, is_api: bool) -> Response {
    if is_api {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    if context.secure_transport {
        response.headers_mut().insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000"),
        );
    }
    response
}

fn request_origin(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::ORIGIN)?.to_str().ok()?;
    canonical_origin(value)
}

fn canonical_origin(value: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.scheme(), "http" | "https")
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

fn host_authority(host: &str, port: Option<u16>) -> String {
    match (host.contains(':'), port) {
        (true, Some(port)) => format!("[{host}]:{port}"),
        (true, None) => format!("[{host}]"),
        (false, Some(port)) => format!("{host}:{port}"),
        (false, None) => host.to_owned(),
    }
}

fn valid_host(request: &Request, allowed_hosts: &HashSet<String>) -> bool {
    let mut values = request.headers().get_all(header::HOST).iter();
    let host = match values.next().map(HeaderValue::to_str).transpose() {
        Ok(host) => host,
        Err(_) => return false,
    };
    if values.next().is_some() {
        return false;
    }
    let authority = request.uri().authority().map(|value| value.as_str());
    if host
        .zip(authority)
        .is_some_and(|(host, authority)| !host.eq_ignore_ascii_case(authority))
    {
        return false;
    }
    // HTTP/2 uses :authority for requests without a Host header.
    let effective_host = if request.version() == Version::HTTP_2 {
        authority
    } else {
        host
    };
    let Some(host) = effective_host else {
        return false;
    };
    allowed_hosts
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
}

fn origin_host_is_loopback(origin: &str) -> bool {
    let Ok(url) = Url::parse(origin) else {
        return false;
    };
    url.host().is_some_and(|host| match host {
        url::Host::Ipv4(address) => address.is_loopback(),
        url::Host::Ipv6(address) => address.is_loopback(),
        url::Host::Domain(host) => host.eq_ignore_ascii_case("localhost"),
    })
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    value.strip_prefix("Bearer ").map(str::to_owned)
}

fn lan_route_allowed(method: &Method, path: &str) -> bool {
    if *method == Method::GET
        && matches!(
            path,
            "/api/v1/meta"
                | "/api/v1/chat-options"
                | "/api/v1/workspace/events"
                | "/api/v1/assistants"
                | "/api/v1/conversations"
                | "/api/v1/search"
        )
    {
        return true;
    }

    let segments: Vec<_> = path.trim_start_matches('/').split('/').collect();
    match segments.as_slice() {
        ["api", "v1", "assistants", id, "summary"] => *method == Method::GET && !id.is_empty(),
        ["api", "v1", "assistants", id, "conversations"] => {
            matches!(*method, Method::GET | Method::POST) && !id.is_empty()
        }
        ["api", "v1", "assistants", id, "model"] => *method == Method::PATCH && !id.is_empty(),
        ["api", "v1", "conversations", id] => {
            matches!(*method, Method::GET | Method::PATCH) && !id.is_empty()
        }
        ["api", "v1", "conversations", id, "turns"] => *method == Method::GET && !id.is_empty(),
        ["api", "v1", "conversations", id, "draft"] => {
            !id.is_empty() && matches!(*method, Method::GET | Method::PUT)
        }
        ["api", "v1", "conversations", id, "runs"] => {
            !id.is_empty() && matches!(*method, Method::GET | Method::POST)
        }
        ["api", "v1", "runs", id] => *method == Method::GET && !id.is_empty(),
        ["api", "v1", "runs", id, "events"] => *method == Method::GET && !id.is_empty(),
        ["api", "v1", "runs", id, "stop"] => *method == Method::POST && !id.is_empty(),
        ["api", "v1", "turns", id, "runs"] => *method == Method::GET && !id.is_empty(),
        ["api", "v1", "turns", id, "selection"] => *method == Method::PATCH && !id.is_empty(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AccessScope;

    #[test]
    fn origins_are_normalized_and_hosts_are_exact() {
        let context = ApiContext::new(
            AuthService::new(Uuid::new_v4(), Uuid::new_v4()),
            ApiEntry::Frontend,
            "service",
            ["https://192.168.1.10:47383".to_owned()],
        );
        let headers = HeaderMap::from_iter([
            (header::HOST, HeaderValue::from_static("192.168.1.10:47383")),
            (
                header::ORIGIN,
                HeaderValue::from_static("https://192.168.1.10:47383"),
            ),
        ]);

        let mut request = Request::default();
        *request.headers_mut() = headers.clone();
        assert!(valid_host(&request, &context.allowed_hosts));
        assert_eq!(
            request_origin(&headers).as_deref(),
            Some("https://192.168.1.10:47383")
        );
        assert_eq!(
            context.scope_for_origin("https://192.168.1.10:47383"),
            Some(AccessScope::LanChat)
        );

        let bad_host = HeaderValue::from_static("unlisted.example");
        request.headers_mut().insert(header::HOST, bad_host.clone());
        assert!(!valid_host(&request, &context.allowed_hosts));

        *request.version_mut() = Version::HTTP_2;
        *request.uri_mut() = "https://192.168.1.10:47383/".parse().unwrap();
        assert!(!valid_host(&request, &context.allowed_hosts));
        request.headers_mut().remove(header::HOST);
        assert!(valid_host(&request, &context.allowed_hosts));
        *request.uri_mut() = "https://unlisted.example/".parse().unwrap();
        assert!(!valid_host(&request, &context.allowed_hosts));
    }

    #[test]
    fn a_lan_ticket_cannot_be_used_from_another_origin() {
        let context = ApiContext::new(
            AuthService::new(Uuid::new_v4(), Uuid::new_v4()),
            ApiEntry::Frontend,
            "service",
            ["https://192.168.1.10:47383".to_owned()],
        );
        assert!(context
            .scope_for_origin("https://attacker.example")
            .is_none());
        assert!(canonical_origin("https://192.168.1.10:47383/path").is_none());
    }

    #[test]
    fn lan_chat_has_an_explicit_api_allowlist() {
        assert!(lan_route_allowed(&Method::GET, "/api/v1/conversations"));
        assert!(lan_route_allowed(
            &Method::POST,
            "/api/v1/conversations/123/runs"
        ));
        assert!(lan_route_allowed(&Method::GET, "/api/v1/runs/123/events"));
        assert!(lan_route_allowed(
            &Method::PATCH,
            "/api/v1/turns/123/selection"
        ));
        assert!(!lan_route_allowed(&Method::GET, "/api/v1/runs/123/context"));
        assert!(!lan_route_allowed(
            &Method::PATCH,
            "/api/v1/conversations/123/context"
        ));
        assert!(!lan_route_allowed(&Method::GET, "/api/v1/settings"));
        assert!(!lan_route_allowed(&Method::POST, "/api/v1/providers"));
        assert!(!lan_route_allowed(
            &Method::DELETE,
            "/api/v1/conversations/123"
        ));
    }
}
