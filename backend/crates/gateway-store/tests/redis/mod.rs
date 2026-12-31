//! Redis 协调、缓存、会话与租约适配器的测试入口

mod artifact_profile;
mod auth;
mod client_admission;
mod client_retry;
mod coordination_buffer;
mod credential_cooldown;
mod credential_leases;
mod credential_state;
mod native_continuation;
mod oauth_pending;
mod provider_session_affinity;
mod provider_session_exclusion;
mod recent_requests;
mod runtime_change;
mod session_protection;
mod socket_directory;
mod worker_lease;
