//! 管理请求在 HTTP 出口记录一次受控详情，响应只保留安全投影

use std::sync::Arc;

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response,
};
use gateway_core::diagnostics::{OperationalDiagnostics, OperationalFailure};
use tower_http::request_id::RequestId;

pub(crate) async fn record_failure(
    State(diagnostics): State<Arc<dyn OperationalDiagnostics>>,
    request: Request,
    next: Next,
) -> Response {
    let request_id = request.extensions().get::<RequestId>().cloned();
    let mut response = next.run(request).await;
    if let Some(error) = response
        .extensions_mut()
        .remove::<gateway_admin::model::AdminError>()
        && let Some(details) = error.error_details()
    {
        let mut failure = OperationalFailure::new(
            "admin",
            "http_request",
            error.kind().as_str(),
            error.message(),
        );
        failure.correlation_id = request_id
            .as_ref()
            .and_then(|id| id.header_value().to_str().ok())
            .map(str::to_owned);
        failure.details = Some(details);
        if diagnostics.record_failure(failure).await.is_err() {
            tracing::warn!("admin diagnostic could not be recorded");
        }
    }
    // 部署可重命名入口追踪头，控制台始终按固定名读取；保留插件已有的响应头
    if let Some(id) = request_id {
        response
            .headers_mut()
            .entry(super::REQUEST_ID_HEADER)
            .or_insert(id.into_header_value());
    }
    response
}
