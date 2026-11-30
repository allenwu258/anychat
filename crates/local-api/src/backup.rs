use std::{io, sync::Arc};

use anychat_core::{
    BackupError, BackupService, RestoreCommit, RestorePreview, RestoreResult, RestoreSession,
    BACKUP_MAX_BYTES,
};
use async_stream::try_stream;
use axum::{
    body::{Body, Bytes},
    extract::{Extension, Request, State},
    http::{header, HeaderValue, StatusCode},
    response::Response,
    Json,
};
use futures_core::Stream;
use futures_util::StreamExt;
use tokio::io::AsyncReadExt;

use super::{ApiContext, ApiError, SessionClaims};

pub(super) async fn export(State(context): State<ApiContext>) -> Result<Response, ApiError> {
    let download = service(&context)?
        .export_backup()
        .await
        .map_err(map_error)?;
    let mut reader = download.reader;
    let stream = try_stream! {
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let read = reader.read(&mut buffer).await?;
            if read == 0 { break; }
            yield Bytes::copy_from_slice(&buffer[..read]);
        }
    };
    fn stream_body(stream: impl Stream<Item = io::Result<Bytes>> + Send + 'static) -> Body {
        Body::from_stream(stream)
    }
    let mut response = Response::new(stream_body(stream));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"anychat-workspace-v1.json\""),
    );
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(download.length));
    Ok(response)
}

pub(super) async fn preview(
    State(context): State<ApiContext>,
    Extension(claims): Extension<SessionClaims>,
    request: Request,
) -> Result<Json<RestorePreview>, ApiError> {
    let headers = request.headers();
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        });
    if !is_json {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "BACKUP_CONTENT_TYPE",
            "请选择 JSON 备份文件。",
        ));
    }
    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|length| length > BACKUP_MAX_BYTES)
    {
        return Err(map_error(BackupError::TooLarge));
    }
    let upload = request
        .into_body()
        .into_data_stream()
        .map(|chunk| chunk.map(|bytes| bytes.to_vec()).map_err(io::Error::other));
    service(&context)?
        .preview_restore(owner(&claims), Box::pin(upload))
        .await
        .map(Json)
        .map_err(map_error)
}

pub(super) async fn commit(
    State(context): State<ApiContext>,
    Extension(claims): Extension<SessionClaims>,
    Json(command): Json<RestoreCommit>,
) -> Result<Json<RestoreResult>, ApiError> {
    let backup = service(&context)?;
    // The task owns admission through epoch rotation, even if the client disconnects.
    let task = tokio::spawn(async move {
        let _maintenance = context.auth.mutations.write().await;
        if context.auth.epoch() != claims.epoch || claims.cancellation.is_cancelled() {
            return Err(BackupError::PreviewChanged);
        }
        let result = backup.commit_restore(owner(&claims), command).await?;
        context
            .auth
            .rotate_workspace(result.epoch, result.data_version);
        Ok(result)
    });
    task.await
        .map_err(|error| map_error(BackupError::Storage(error.to_string())))?
        .map(Json)
        .map_err(map_error)
}

fn service(context: &ApiContext) -> Result<Arc<dyn BackupService>, ApiError> {
    context
        .backup
        .clone()
        .ok_or_else(|| map_error(BackupError::Storage("backup service is unavailable".into())))
}

fn owner(claims: &SessionClaims) -> RestoreSession {
    RestoreSession {
        id: claims.id,
        epoch: claims.epoch,
    }
}

pub(super) fn restoring() -> ApiError {
    let mut error = ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "WORKSPACE_RESTORING",
        "正在恢复工作区，请稍后重试。",
    );
    error.body.retryable = true;
    error
}

fn map_error(error: BackupError) -> ApiError {
    let (status, code, message) = match error {
        BackupError::TooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "BACKUP_TOO_LARGE",
            "备份超过 128 MiB。需要保存个别对话时，可使用 Markdown 导出。",
        ),
        BackupError::UnsupportedFormat => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "BACKUP_VERSION_UNSUPPORTED",
            "此版本的 AnyChat 无法读取该备份格式。",
        ),
        BackupError::Invalid(_) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "BACKUP_INVALID",
            "备份文件已损坏或含有无效的记录与引用。",
        ),
        BackupError::PreviewChanged => (
            StatusCode::CONFLICT,
            "RESTORE_PREVIEW_CHANGED",
            "恢复预览已过期，或者工作区已有变化。请重新预览。",
        ),
        BackupError::RunActive => (
            StatusCode::CONFLICT,
            "RUN_ACTIVE",
            "还有生成任务正在执行。请停止相应任务或等待完成，再重新预览。",
        ),
        BackupError::Busy => (
            StatusCode::SERVICE_UNAVAILABLE,
            "BACKUP_BUSY",
            "当前有备份操作在进行，或已有未处理的预览。请稍后重试。",
        ),
        BackupError::Upload => (
            StatusCode::BAD_REQUEST,
            "BACKUP_UPLOAD_FAILED",
            "备份文件上传中断或超时，请重试。",
        ),
        BackupError::Storage(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "STORAGE_UNAVAILABLE",
            "备份存储暂不可用。请检查磁盘空间后重试。",
        ),
    };
    ApiError::new(status, code, message)
}
