//! OpenAI 听写入口，解析单文件表单并按客户端格式交付转写文本

use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    body::{Body, Bytes, HttpBody},
    extract::{ConnectInfo, DefaultBodyLimit, Extension, FromRequest, Request, State},
    http::{
        HeaderMap, StatusCode,
        header::{CONTENT_LENGTH, CONTENT_TYPE},
    },
    response::{IntoResponse, Response},
};
use futures::{FutureExt, StreamExt, channel::mpsc};
use gateway_core::{
    account::GroupFeature,
    engine::{
        execution::{ClientTransport, ExecutionService, PreparedRootExecution},
        middleware::{MiddlewareMount, MiddlewareTarget},
    },
    error::{GatewayError, GatewayErrorKind},
    operation::{
        HttpUploadError, HttpUploadFrame, Operation, OperationKind, ProviderHttpMethod,
        ProviderHttpRequest, RawHttpPayload,
    },
};
use gateway_protocol::openai::OPENAI_PROTOCOL;
use multer::{Field, Multipart};
use serde_json::{Map, Value};

use super::{
    TRANSCRIPTIONS_PATH, authenticate_openai_client,
    endpoints::{DecodedEndpoint, EndpointBody, prepared_endpoint_response},
};
use crate::{
    ApiState,
    data_plane::{
        auth::client_access_error_response, error::gateway_error_response,
        headers::session_context, middleware::RequestInput,
    },
    middleware::headers::encode_headers,
    request_context::request_client_context,
};

// 限制每次送入解析器的字节，单独限制表单头、边界和文本字段的总大小
const CHUNK: usize = 32 * 1024;
const FORM_OVERHEAD: usize = 64 * 1024;

pub(super) async fn transcribe(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    mut request: Request,
) -> Response {
    let service = state.data_plane();
    let headers = request.headers();
    let client = match authenticate_openai_client(service, headers).await {
        Ok(client) => client,
        Err(error) => return client_access_error_response(error),
    };
    let execution = service.execution();
    let prepared = match execution.prepare_execution(client).await {
        Ok(prepared) => prepared,
        Err(error) => return gateway_error_response(&error),
    };
    // 上传前拒绝完全禁用的 Key，混合分组仍由 Provider 在选号时收窄
    let feature = GroupFeature::Transcription;
    if !prepared
        .client()
        .policy()
        .account_scope()
        .permissions()
        .allows(feature)
    {
        return gateway_error_response(&GatewayError::from(
            gateway_core::error::DeniedGroupFeature::from(feature),
        ));
    }
    let limit = prepared
        .client()
        .snapshot()
        .responses_max_decompressed_body_bytes();
    if headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .is_some_and(|len| len > limit as u64)
    {
        return gateway_error_response(&upload_error(HttpUploadError::TooLarge));
    }
    let (client_ip, user_agent) = request_client_context(
        headers,
        connect_info.map(|Extension(ConnectInfo(address))| address),
    );
    let headers = encode_headers(headers);
    let buffering = match buffering(execution.as_ref(), &prepared) {
        Ok(mode) => mode,
        Err(error) => return gateway_error_response(&error),
    };
    let (body, stream) = if matches!(buffering, Buffering::Form) {
        DefaultBodyLimit::max(limit).apply(&mut request);
        match Bytes::from_request(request, &()).await {
            Ok(body) => (body, None),
            Err(error) if error.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                return gateway_error_response(&upload_error(HttpUploadError::TooLarge));
            }
            Err(error) => return error.into_response(),
        }
    } else {
        (Bytes::new(), Some(request.into_body()))
    };
    prepared_endpoint_response(
        service.clone(),
        prepared,
        RequestInput {
            endpoint: TRANSCRIPTIONS_PATH.to_owned(),
            protocol: OPENAI_PROTOCOL.to_owned(),
            operation: Some(OperationKind::ProviderHttp),
            transport: ClientTransport::HttpJson,
            model_hint: None,
            headers,
            body,
        },
        client_ip,
        user_agent,
        move |body, headers| async move {
            decode(
                stream.unwrap_or_else(|| Body::from(body)),
                headers,
                limit,
                matches!(buffering, Buffering::Stream),
            )
            .await
        },
    )
    .await
}

// request 需要原始表单，只有 attempt 或 outbound 时只收集音频
enum Buffering {
    Form,
    Audio,
    Stream,
}

fn buffering(
    execution: &dyn ExecutionService,
    prepared: &PreparedRootExecution,
) -> Result<Buffering, GatewayError> {
    let origin = crate::middleware::current();
    let scope = origin
        .as_ref()
        .map_or_else(|| prepared.extension_scope(), |o| o.extensions.clone());
    let plan = execution.middleware_plan(prepared);
    let request_plan = origin
        .as_ref()
        .and_then(|o| o.plan.as_ref())
        .or(plan.as_ref());
    let context = |mount, provider| {
        prepared.middleware_context(
            MiddlewareTarget {
                request_id: prepared.request_id().clone(),
                mount,
                attempt_index: None,
                operation: (mount != MiddlewareMount::Outbound)
                    .then_some(OperationKind::ProviderHttp),
                endpoint: TRANSCRIPTIONS_PATH.to_owned(),
                transport: ClientTransport::HttpJson,
                provider,
                model: None,
                account_id: None,
            },
            scope.clone(),
        )
    };
    if request_plan.is_some_and(|p| p.matches_request(&context(MiddlewareMount::Request, None))) {
        return Ok(Buffering::Form);
    }
    if let Some(plan) = plan {
        let provider = super::provider_kind()?;
        if plan.matches_request(&context(MiddlewareMount::Attempt, Some(provider.clone())))
            || plan.has_outbound(&context(MiddlewareMount::Outbound, Some(provider)))
        {
            return Ok(Buffering::Audio);
        }
    }
    Ok(Buffering::Stream)
}

fn invalid(message: &'static str) -> GatewayError {
    GatewayError::new(GatewayErrorKind::InvalidRequest, message)
}

fn upload_error(error: HttpUploadError) -> GatewayError {
    match error {
        HttpUploadError::Invalid(message) => invalid(message),
        HttpUploadError::TooLarge => {
            invalid("Transcription request is too large.").with_client_code("request_too_large")
        }
    }
}

const MALFORMED: HttpUploadError =
    HttpUploadError::Invalid("Invalid transcription multipart body.");

/// multer 会一次性拉取所有就绪数据，只在解析器确实需要输入时送入一块
struct Input {
    body: axum::body::BodyDataStream,
    frame: Bytes,
    sender: mpsc::Sender<Result<Bytes, std::convert::Infallible>>,
    remaining: usize,
    non_audio: usize,
}

impl Input {
    async fn read(&mut self) -> Result<Option<Bytes>, HttpUploadError> {
        while self.frame.is_empty() {
            let Some(frame) = self.body.next().await else {
                return Ok(None);
            };
            self.frame = frame.map_err(|_| MALFORMED)?;
            self.remaining = self
                .remaining
                .checked_sub(self.frame.len())
                .ok_or(HttpUploadError::TooLarge)?;
        }
        let chunk = self.frame.split_to(self.frame.len().min(CHUNK));
        self.non_audio += chunk.len();
        // 文件内容由解析器返回后扣除，允许一块预读和跨块边界
        if self.non_audio > FORM_OVERHEAD + 2 * CHUNK {
            return Err(HttpUploadError::TooLarge);
        }
        Ok(Some(chunk))
    }

    async fn parse<T>(
        &mut self,
        parser: impl Future<Output = multer::Result<T>>,
    ) -> Result<T, HttpUploadError> {
        let mut parser = std::pin::pin!(parser);
        loop {
            if let Some(result) = parser.as_mut().now_or_never() {
                return result.map_err(|_| MALFORMED);
            }
            let Some(chunk) = self.read().await? else {
                self.sender.close_channel();
                return parser.await.map_err(|_| MALFORMED);
            };
            self.sender.try_send(Ok(chunk)).map_err(|_| MALFORMED)?;
        }
    }

    async fn audio(&mut self, file: &mut Field<'static>) -> Result<Option<Bytes>, HttpUploadError> {
        while let Some(chunk) = self.parse(file.chunk()).await? {
            if !chunk.is_empty() {
                self.non_audio -= chunk.len();
                if self.non_audio > FORM_OVERHEAD {
                    return Err(HttpUploadError::TooLarge);
                }
                return Ok(Some(chunk));
            }
        }
        Ok(None)
    }
}

struct Form {
    multipart: Multipart<'static>,
    input: Input,
    seen: HashSet<String>,
    text: Arc<AtomicBool>,
}

impl Form {
    fn new(body: Body, boundary: String, limit: usize) -> Self {
        let (sender, receiver) = mpsc::channel(0);
        Self {
            multipart: Multipart::new(receiver, boundary),
            input: Input {
                body: body.into_data_stream(),
                frame: Bytes::new(),
                sender,
                remaining: limit,
                non_audio: 0,
            },
            seen: HashSet::new(),
            text: Arc::default(),
        }
    }

    async fn next_file(
        &mut self,
        context: &mut Map<String, Value>,
    ) -> Result<Option<Field<'static>>, HttpUploadError> {
        use HttpUploadError::Invalid;
        while let Some(field) = self.input.parse(self.multipart.next_field()).await? {
            let name = field
                .name()
                .ok_or(Invalid("Transcription fields must have names."))?
                .to_owned();
            if !self.seen.insert(name.clone()) {
                return Err(Invalid("Duplicate transcription field."));
            }
            if name == "file" {
                // 文件名可能包含本地路径，仅保留扩展名及 MIME 主类型
                if let Some((_, extension)) =
                    field.file_name().and_then(|name| name.rsplit_once('.'))
                    && !extension.is_empty()
                    && extension.bytes().all(|b| b.is_ascii_alphanumeric())
                {
                    context.insert("file_extension".into(), extension.into());
                }
                if let Some(mime) = field.content_type() {
                    context.insert("file_type".into(), mime.essence_str().into());
                }
                return Ok(Some(field));
            }
            if field.file_name().is_some() {
                return Err(Invalid("Only the file field may contain an audio upload."));
            }
            let bytes = self.input.parse(field.bytes()).await?;
            let value = std::str::from_utf8(&bytes)
                .map_err(|_| Invalid("Transcription fields must be UTF-8."))?
                .trim();
            match name.as_str() {
                "model" | "prompt" => {}
                "language" if value.is_empty() => {}
                "language" => {
                    context.insert("language".into(), value.into());
                }
                "response_format" => match value {
                    "json" => {}
                    "text" => self.text.store(true, Ordering::Release),
                    _ => {
                        return Err(Invalid(
                            "Transcription response_format must be json or text.",
                        ));
                    }
                },
                "stream" if value == "false" => {}
                "stream" => return Err(Invalid("Streaming transcription is not supported.")),
                _ => return Err(Invalid("Unsupported transcription field.")),
            }
        }
        // 最后一个边界之后仍可能有未声明长度的尾部数据
        while self.input.read().await?.is_some() {}
        if self.input.non_audio > FORM_OVERHEAD {
            return Err(HttpUploadError::TooLarge);
        }
        Ok(None)
    }
}

async fn decode(
    body: Body,
    headers: HeaderMap,
    limit: usize,
    streaming: bool,
) -> Result<DecodedEndpoint, GatewayError> {
    if headers.get_all(CONTENT_TYPE).iter().count() != 1 {
        return Err(invalid(
            "Transcription requires a single multipart/form-data Content-Type.",
        ));
    }
    let boundary = headers[CONTENT_TYPE]
        .to_str()
        .ok()
        .and_then(|v| multer::parse_boundary(v).ok())
        .ok_or_else(|| invalid("Transcription requires multipart/form-data with a boundary."))?;
    let mut context = session_context(&headers);
    let mut form = Form::new(body, boundary, limit);
    let text = form.text.clone();
    let mut file = form
        .next_file(&mut context)
        .await
        .map_err(upload_error)?
        .ok_or_else(|| invalid("Transcription requires a file field."))?;
    let first = form
        .input
        .audio(&mut file)
        .await
        .map_err(upload_error)?
        .ok_or_else(|| invalid("Transcription requires a non-empty audio file."))?;
    // 已完整收到且送入解析器的小表单可立即校验尾部，无需等待客户端再发数据
    let complete = form.input.frame.is_empty() && form.input.body.is_end_stream();
    let mut rest = async_stream::try_stream! {
        while let Some(chunk) = form.input.audio(&mut file).await? {
            yield HttpUploadFrame::Data(chunk);
        }
        drop(file);
        let mut fields = Map::new();
        form.next_file(&mut fields).await?;
        yield HttpUploadFrame::Fields(fields);
    }
    .boxed();
    let payload = |audio| {
        RawHttpPayload::new(OPENAI_PROTOCOL, audio)
            .map_err(|_| invalid("Invalid transcription body."))
    };
    let payload = if streaming && !complete {
        payload(first)?.with_upload(rest)
    } else {
        let mut audio = bytes::BytesMut::from(first);
        while let Some(frame) = rest.next().await {
            match frame.map_err(upload_error)? {
                HttpUploadFrame::Data(bytes) => audio.extend_from_slice(&bytes),
                HttpUploadFrame::Fields(fields) => context.extend(fields),
            }
        }
        payload(audio.freeze())?
    };
    let request = ProviderHttpRequest::new(
        "transcribe",
        ProviderHttpMethod::Post,
        None,
        Vec::new(),
        payload.with_context(context),
    )
    .map_err(|_| invalid("Invalid transcription request."))?;
    Ok(DecodedEndpoint {
        operation: Operation::ProviderHttp(request),
        render: Box::new(move |body| {
            let transcript = serde_json::from_slice::<Transcript>(&body).ok()?;
            if text.load(Ordering::Acquire) {
                Some(EndpointBody::Text(transcript.text))
            } else {
                Some(EndpointBody::Json(
                    serde_json::to_vec(&transcript).ok()?.into(),
                ))
            }
        }),
    })
}

// 只交付转写文字，不能下发上游账号的资源指针和会话元数据
#[derive(serde::Deserialize, serde::Serialize)]
struct Transcript {
    text: String,
}
