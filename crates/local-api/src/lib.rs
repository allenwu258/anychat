use anychat_core::RuntimeMode;
use axum::{routing::get, Json, Router};
use serde::Serialize;

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
    api_version: &'static str,
    runtime_mode: &'static str,
}

async fn health(mode: RuntimeMode) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        api_version: "v1",
        runtime_mode: mode.as_str(),
    })
}

pub fn router(mode: RuntimeMode) -> Router {
    Router::new().route("/api/v1/health", get(move || health(mode)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn router_is_constructible() {
        let _router = router(RuntimeMode::Desktop);
    }
}
