use axum::{
    body::Body,
    http::{header, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use include_dir::{include_dir, Dir};

static WEB_ASSETS: Dir<'_> = include_dir!("$OUT_DIR/web_assets");

const DOCUMENT_POLICY: &str = "default-src 'self'; script-src 'self'; worker-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; img-src 'self' data: blob:; frame-ancestors 'none'; base-uri 'self'; form-action 'self'";
const DIAGRAM_WORKER_POLICY: &str =
    "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'self'";

pub async fn serve(method: Method, uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.starts_with("api/v1/") || path == "api/v1" {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !matches!(method, Method::GET | Method::HEAD) {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }

    let file = WEB_ASSETS.get_file(path).or_else(|| {
        if path.is_empty() || !path.rsplit('/').next().unwrap_or_default().contains('.') {
            WEB_ASSETS.get_file("index.html")
        } else {
            None
        }
    });
    let Some(file) = file else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let mut response = Response::new(Body::from(file.contents()));
    let headers = response.headers_mut();
    let content_type = match file.path().extension().and_then(|part| part.to_str()) {
        Some("wasm") => "application/wasm".into(),
        _ => mime_guess::from_path(file.path())
            .first_or_octet_stream()
            .as_ref()
            .to_owned(),
    };
    if let Ok(value) = HeaderValue::from_str(&content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    let is_diagram_worker = file.path().parent() == Some(std::path::Path::new("assets"))
        && file
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("mermaid.worker-") && name.ends_with(".js"));
    let policy = if is_diagram_worker {
        DIAGRAM_WORKER_POLICY
    } else {
        DOCUMENT_POLICY
    };
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(policy),
    );
    if file.path() == std::path::Path::new("index.html") {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    } else {
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn application_routes_fall_back_to_embedded_index() {
        let response = serve(Method::GET, Uri::from_static("/conversations/123")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let policy = response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(policy.contains("worker-src 'self'"));
        assert!(policy.contains("img-src 'self' data: blob:"));
        assert!(!policy.contains("wasm-unsafe-eval"));
    }

    #[tokio::test]
    async fn unknown_assets_and_api_paths_stay_not_found() {
        let asset = serve(Method::GET, Uri::from_static("/missing.js")).await;
        let api = serve(Method::GET, Uri::from_static("/api/v1/missing")).await;
        let unsafe_asset = serve(Method::POST, Uri::from_static("/missing")).await;
        assert_eq!(asset.status(), StatusCode::NOT_FOUND);
        assert_eq!(api.status(), StatusCode::NOT_FOUND);
        assert_eq!(unsafe_asset.status(), StatusCode::METHOD_NOT_ALLOWED);
    }
}
