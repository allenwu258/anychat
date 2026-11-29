use std::{collections::HashSet, sync::Arc};

use anychat_core::{
    AcceptedRun, RunError, RunEvent, RunEventKind, RunRequest, RunService, RunSnapshot,
};
use async_stream::stream;
use axum::{
    extract::{Extension, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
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

pub fn routes(context: ApiContext) -> Router {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/bootstrap", post(bootstrap))
        .route("/api/v1/meta", get(meta))
        .route("/api/v1/workspace/events", get(workspace_events))
        .route(
            "/api/v1/conversations",
            get(list_conversations).post(create_conversation),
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
) -> Result<Json<Vec<anychat_core::ConversationSummary>>, ApiError> {
    run_service(&context)?
        .list_conversations()
        .await
        .map(Json)
        .map_err(ApiError::from_run)
}

async fn create_conversation(
    State(context): State<ApiContext>,
) -> Result<(StatusCode, Json<anychat_core::ConversationSummary>), ApiError> {
    run_service(&context)?
        .create_conversation()
        .await
        .map(|conversation| (StatusCode::CREATED, Json(conversation)))
        .map_err(ApiError::from_run)
}

async fn list_turns(
    State(context): State<ApiContext>,
    Path(conversation_id): Path<Uuid>,
) -> Result<Json<Vec<anychat_core::ConversationTurn>>, ApiError> {
    run_service(&context)?
        .list_turns(conversation_id)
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
                RunEventKind::Delta { text_delta } => ("delta", json!({
                    "epoch": event.epoch,
                    "runId": event.run_id,
                    "baseRevision": event.base_revision,
                    "revision": event.revision,
                    "textDelta": text_delta,
                })),
                RunEventKind::State { state, dispatch_state } => ("state", json!({
                    "epoch": event.epoch,
                    "runId": event.run_id,
                    "baseRevision": event.base_revision,
                    "revision": event.revision,
                    "state": state,
                    "dispatchState": dispatch_state,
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
    if !valid_host(request.headers(), &context.allowed_hosts) {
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

    if unsafe_method {
        let epoch = request
            .headers()
            .get("x-workspace-epoch")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| Uuid::parse_str(value).ok());
        if epoch != Some(context.auth.epoch()) {
            let mut error = ApiError::new(
                StatusCode::CONFLICT,
                "WORKSPACE_CHANGED",
                "The workspace runtime has changed. Refresh workspace metadata and retry.",
            );
            error.body.details = json!({ "epoch": context.auth.epoch() });
            return secure_response(error.into_response(), &context, true);
        }
    }

    request.extensions_mut().insert(claims);
    secure_response(next.run(request).await, &context, true)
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

fn valid_host(headers: &HeaderMap, allowed_hosts: &HashSet<String>) -> bool {
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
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
    if *method == Method::POST && path == "/api/v1/conversations" {
        return true;
    }
    if *method == Method::GET
        && matches!(
            path,
            "/api/v1/meta"
                | "/api/v1/chat-options"
                | "/api/v1/workspace/events"
                | "/api/v1/folders"
                | "/api/v1/conversations"
                | "/api/v1/search"
        )
    {
        return true;
    }

    let segments: Vec<_> = path.trim_start_matches('/').split('/').collect();
    match segments.as_slice() {
        ["api", "v1", "folders", id] => *method == Method::GET && !id.is_empty(),
        ["api", "v1", "conversations", id] => *method == Method::GET && !id.is_empty(),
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

        assert!(valid_host(&headers, &context.allowed_hosts));
        assert_eq!(
            request_origin(&headers).as_deref(),
            Some("https://192.168.1.10:47383")
        );
        assert_eq!(
            context.scope_for_origin("https://192.168.1.10:47383"),
            Some(AccessScope::LanChat)
        );

        let mut poisoned = headers;
        poisoned.insert(header::HOST, HeaderValue::from_static("attacker.example"));
        assert!(!valid_host(&poisoned, &context.allowed_hosts));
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
        assert!(!lan_route_allowed(&Method::GET, "/api/v1/settings"));
        assert!(!lan_route_allowed(&Method::POST, "/api/v1/providers"));
        assert!(!lan_route_allowed(
            &Method::DELETE,
            "/api/v1/conversations/123"
        ));
    }
}
