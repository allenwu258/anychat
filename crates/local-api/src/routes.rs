use std::collections::HashSet;

use axum::{
    extract::{Extension, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;
use uuid::Uuid;

use crate::{AccessScope, AuthError, AuthService, BootstrapResponse, SessionClaims};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ApiEntry {
    Desktop,
    Backend,
    Frontend,
}

#[derive(Debug, Clone)]
pub struct ApiContext {
    pub auth: AuthService,
    pub entry: ApiEntry,
    pub runtime_mode: &'static str,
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
            allowed_origins,
            allowed_hosts,
            secure_transport: false,
        }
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
) -> Json<crate::MetaResponse> {
    Json(context.auth.meta_response(claims.scope))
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
