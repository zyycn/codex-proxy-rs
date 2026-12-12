//! Sign in with ChatGPT 独立授权与轮换，对齐 OpenAI DevKit 的 packages/local/src/oauth.ts

mod client;
mod grant;
mod identity;

pub(super) use client::{authorization_url, callback_client_id, exchange, refresh};
pub use grant::SiwcCredential;
pub(super) use grant::{Error, Grant, refresh_due};

pub(crate) const SIWC: &str = "siwc";
