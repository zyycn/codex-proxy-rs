//! Cloud Code 上游 HTTP、响应解包与错误事实

mod api_key;
mod client;
mod count;
mod failure;
mod headers;
mod json;
mod pool;
mod request;
mod response;
mod signatures;
mod tool_ids;
pub(crate) use api_key::GenAiClient;
pub(crate) use client::{Catalog, CloudCodeClient, GenerateMode, Model, unwrap_frame};
pub(crate) use count::count_events;
pub(crate) use failure::{
    AccountRejection, account_rejection, client_error, connection_test_error, sent, unsent,
};
pub(crate) use headers::request_headers;
pub(crate) use pool::ClientPool;
pub(crate) use request::upstream_session_id;
pub(crate) use response::{ResponseContext, events, genai_events};
pub(crate) mod account;
