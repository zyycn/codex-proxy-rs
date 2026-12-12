//! 验证 Codex 授权参数、安装身份与令牌交换合同

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use gateway_admin::model::provider_credentials::{
    AuthorizationMutationTarget, AuthorizationOwnerBinding, PendingAuthorizationMutation,
};
use gateway_admin::model::{MutationActor, MutationContext};
use gateway_core::account::{
    AccountStatus, ProviderAccountId, ProviderAccountStore, ProviderAccountUpdate,
};
use gateway_core::routing::ProviderKind;
use provider_openai::credential::token_client::{
    AuthorizationCodeExchangeError, AuthorizationCodeExchanger, AuthorizationCodeGrant,
    AuthorizationTokenSet,
};
use provider_openai::credential::{
    CodexCredentialAdmin, CodexCredentialCodec, CodexOAuthAdmin, CodexOAuthAdminError,
    CodexOAuthAdminService, CodexOAuthPendingClaimOutcome, CodexOAuthPendingStore,
    CodexOAuthPendingStoreError, CodexOAuthSecret, CompleteCodexOAuthAuthorization,
    CompletedCodexOAuthCredential, ImportCodexOAuthCredential, StartCodexOAuthAuthorization,
    StoredCodexPendingAuthorization,
};
use provider_openai::profile::CodexWireProfileState;
use secrecy::SecretString;
use url::Url;
use uuid::Uuid;

use crate::support::{MemoryAccountStore, profile as account_profile, secret};

#[derive(Default)]
struct PendingStore {
    pending: Mutex<Option<StoredCodexPendingAuthorization>>,
}

#[async_trait]
impl CodexOAuthPendingStore for PendingStore {
    async fn create(
        &self,
        pending: &provider_openai::credential::CodexPendingAuthorization,
    ) -> Result<(), CodexOAuthPendingStoreError> {
        let mut stored = self.pending.lock().expect("pending lock");
        if stored.is_some() {
            return Err(CodexOAuthPendingStoreError::Conflict);
        }
        *stored = Some(StoredCodexPendingAuthorization {
            flow_id: pending.flow_id().to_owned(),
            owner_ref: pending.owner_ref().to_owned(),
            started_request_ref: pending.started_request_ref().to_owned(),
            name: pending.name().to_owned(),
            expires_at: pending.expires_at(),
            state: pending.state().clone(),
            nonce: pending.nonce().clone(),
            code_verifier: pending.code_verifier().clone(),
            installation_id: pending.installation_id().to_owned(),
            reauthorization_account_id: pending.reauthorization().map(ToString::to_string),
            mutation: pending.mutation().clone(),
        });
        Ok(())
    }

    async fn claim(
        &self,
        _owner_ref: &str,
        _flow_id: &str,
        _claim_ref: &str,
        _claim_ttl: Duration,
    ) -> Result<CodexOAuthPendingClaimOutcome, CodexOAuthPendingStoreError> {
        let Some(pending) = self.pending.lock().expect("pending lock").take() else {
            return Ok(CodexOAuthPendingClaimOutcome::NotFound);
        };
        let pending = provider_openai::credential::CodexPendingAuthorization::from_stored(pending)
            .map_err(|_| CodexOAuthPendingStoreError::InvalidValue)?;
        Ok(CodexOAuthPendingClaimOutcome::Claimed(Box::new(pending)))
    }

    async fn release_claim(
        &self,
        _owner_ref: &str,
        _flow_id: &str,
        _claim_ref: &str,
    ) -> Result<bool, CodexOAuthPendingStoreError> {
        Ok(true)
    }

    async fn consume_claim(
        &self,
        _owner_ref: &str,
        _flow_id: &str,
        _claim_ref: &str,
    ) -> Result<bool, CodexOAuthPendingStoreError> {
        self.pending.lock().expect("pending lock").take();
        Ok(true)
    }
}

struct Exchanger {
    id_token: String,
}

#[async_trait]
impl AuthorizationCodeExchanger for Exchanger {
    async fn exchange_authorization_code(
        &self,
        _grant: AuthorizationCodeGrant,
    ) -> Result<AuthorizationTokenSet, AuthorizationCodeExchangeError> {
        Ok(AuthorizationTokenSet {
            secret: CodexOAuthSecret {
                access_token: SecretString::from("access-token-from-upstream"),
                refresh_token: Some(SecretString::from("refresh-token-from-upstream")),
                id_token: None,
            },
            id_token: SecretString::from(self.id_token.clone()),
            scopes: Some(vec!["openid".into(), "profile".into()]),
        })
    }
}

fn mutation() -> PendingAuthorizationMutation {
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "oauth-alignment-test".to_owned(),
    };
    PendingAuthorizationMutation::new(
        ProviderKind::new("openai").expect("provider"),
        AuthorizationMutationTarget::Create {
            name: "new OAuth account".to_owned(),
        },
        AuthorizationOwnerBinding::from_context(&context),
    )
}

fn reauthorization_mutation(
    account_id: ProviderAccountId,
    request_id: &str,
) -> PendingAuthorizationMutation {
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: request_id.to_owned(),
    };
    PendingAuthorizationMutation::new(
        ProviderKind::new("openai").expect("provider"),
        AuthorizationMutationTarget::Reauthorize { account_id },
        AuthorizationOwnerBinding::from_context(&context),
    )
}

fn id_token(payload: serde_json::Value) -> String {
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).expect("payload JSON"));
    // 官方逻辑只读取 payload；header/signature 不参与本地 metadata 解析
    format!("unverified-header.{payload}.unverified-signature")
}

async fn complete(
    id_token: String,
) -> Result<(CompletedCodexOAuthCredential, String, String), CodexOAuthAdminError> {
    complete_with_name(id_token, "new OAuth account").await
}

async fn complete_with_name(
    id_token: String,
    name: &str,
) -> Result<(CompletedCodexOAuthCredential, String, String), CodexOAuthAdminError> {
    let pending_store = Arc::new(PendingStore::default());
    let service = CodexOAuthAdminService::new(
        pending_store.clone(),
        Arc::new(Exchanger { id_token }),
        Arc::new(MemoryAccountStore::default()),
        CodexCredentialAdmin,
        profile(),
        crate::support::runtime_policy(),
    );
    let started = service
        .start_authorization(StartCodexOAuthAuthorization {
            mutation: PendingAuthorizationMutation::new(
                ProviderKind::new("openai").expect("provider"),
                AuthorizationMutationTarget::Create {
                    name: name.to_owned(),
                },
                mutation().owner_binding().clone(),
            ),
        })
        .await
        .expect("start OAuth authorization");
    let outer = Url::parse(&started.authorization_url).expect("authorization URL");
    let inner_url = outer
        .query_pairs()
        .find_map(|(key, value)| (key == "authorize_url").then(|| value.into_owned()))
        .expect("inner authorization URL");
    let inner = Url::parse(&inner_url).expect("authorization URL");
    let parameters = inner.query_pairs().into_owned().collect::<BTreeMap<_, _>>();
    let state = parameters.get("state").expect("state parameter");
    let surface_stable_id = parameters
        .get("source_surface_stable_id")
        .expect("surface stable ID")
        .to_owned();
    let installation_id = pending_store
        .pending
        .lock()
        .expect("pending lock")
        .as_ref()
        .expect("stored pending authorization")
        .installation_id
        .clone();
    let completed = service
        .complete_authorization(CompleteCodexOAuthAuthorization {
            owner_ref: "test-owner".to_owned(),
            flow_id: started.flow_id,
            callback_url: SecretString::from(format!(
                "http://127.0.0.1:1455/auth/callback?code=code-from-browser&state={state}"
            )),
        })
        .await?;
    Ok((completed.credential, installation_id, surface_stable_id))
}

#[tokio::test]
async fn authorize_url_matches_the_official_desktop_parameter_contract() {
    let wire_profile = profile();
    let desktop_version = wire_profile.snapshot().desktop_version;
    let service = CodexOAuthAdminService::new(
        Arc::new(PendingStore::default()),
        Arc::new(Exchanger {
            id_token: "unused".to_owned(),
        }),
        Arc::new(MemoryAccountStore::default()),
        CodexCredentialAdmin,
        wire_profile,
        Arc::new(crate::support::RequestProfileRuntimePolicy(Mutex::new(
            gateway_core::account::OpaqueProviderData::new(serde_json::json!({
                "client": "desktop", "platform": "macos", "versionMode": "latest", "osVersion": "27.0.1"
            }).as_object().unwrap().clone()),
        ))),
    );
    let started = service
        .start_authorization(StartCodexOAuthAuthorization {
            mutation: mutation(),
        })
        .await
        .expect("start OAuth authorization");
    let url = Url::parse(&started.authorization_url).expect("authorization URL");
    let outer_parameters = url.query_pairs().into_owned().collect::<Vec<_>>();
    assert_eq!(
        outer_parameters
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        vec![
            "authorize_url",
            "codex_streamlined_login",
            "no_universal_links"
        ]
    );
    let outer_parameters = outer_parameters.into_iter().collect::<BTreeMap<_, _>>();

    assert_eq!(url.scheme(), "https");
    assert_eq!(url.host_str(), Some("chatgpt.com"));
    assert_eq!(url.path(), "/codex/desktop-auth");
    assert_eq!(outer_parameters.len(), 3);
    assert_eq!(
        outer_parameters
            .get("codex_streamlined_login")
            .map(String::as_str),
        Some("true")
    );
    assert_eq!(
        outer_parameters
            .get("no_universal_links")
            .map(String::as_str),
        Some("1")
    );
    let inner = Url::parse(
        outer_parameters
            .get("authorize_url")
            .expect("authorize_url parameter"),
    )
    .expect("inner authorization URL");
    let ordered_parameters = inner.query_pairs().into_owned().collect::<Vec<_>>();
    assert_eq!(
        ordered_parameters
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        vec![
            "response_type",
            "client_id",
            "redirect_uri",
            "code_challenge",
            "code_challenge_method",
            "state",
            "scope",
            "id_token_add_organizations",
            "codex_cli_simplified_flow",
            "originator",
            "codex_app_version",
            "source_surface_stable_id",
            "codex_origin_stable_id",
            "codex_streamlined_login",
        ]
    );
    let parameters = ordered_parameters.into_iter().collect::<BTreeMap<_, _>>();

    assert_eq!(inner.host_str(), Some("auth.openai.com"));
    assert_eq!(inner.path(), "/oauth/authorize");
    assert_eq!(parameters.len(), 14);
    assert!(
        inner
            .query()
            .is_some_and(|query| query.contains("scope=openid+profile+email+offline_access"))
    );
    assert!(
        !inner
            .query()
            .is_some_and(|query| query.contains("scope=openid%20profile"))
    );
    assert_eq!(
        parameters.get("response_type").map(String::as_str),
        Some("code")
    );
    assert_eq!(
        parameters.get("redirect_uri").map(String::as_str),
        Some("http://127.0.0.1:1455/auth/callback")
    );
    assert_eq!(
        parameters.get("scope").map(String::as_str),
        Some("openid profile email offline_access api.connectors.read api.connectors.invoke")
    );
    assert_eq!(
        parameters.get("originator").map(String::as_str),
        Some("Codex Desktop")
    );
    assert_eq!(
        parameters.get("codex_app_version").map(String::as_str),
        Some(desktop_version.as_str())
    );
    let surface_stable_id = parameters
        .get("source_surface_stable_id")
        .expect("surface stable ID");
    let parsed_surface_id = Uuid::parse_str(surface_stable_id).expect("UUID surface stable ID");
    assert_eq!(parsed_surface_id.get_version_num(), 4);
    assert_eq!(
        parameters.get("codex_origin_stable_id"),
        Some(surface_stable_id)
    );
    assert_eq!(
        parameters
            .get("codex_streamlined_login")
            .map(String::as_str),
        Some("true")
    );
    assert_eq!(
        parameters.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    assert_eq!(
        parameters
            .get("id_token_add_organizations")
            .map(String::as_str),
        Some("true")
    );
    assert_eq!(
        parameters
            .get("codex_cli_simplified_flow")
            .map(String::as_str),
        Some("true")
    );
    assert!(
        parameters
            .get("client_id")
            .is_some_and(|value| !value.is_empty())
    );
    assert!(
        parameters
            .get("state")
            .is_some_and(|value| !value.is_empty())
    );
    assert!(
        parameters
            .get("code_challenge")
            .is_some_and(|value| !value.is_empty())
    );
    assert!(!parameters.contains_key("nonce"));
}

#[tokio::test]
async fn authorization_uses_global_cli_metadata_and_rejects_invalid_configuration() {
    let document = |value: serde_json::Value| {
        gateway_core::account::OpaqueProviderData::new(value.as_object().unwrap().clone())
    };
    let policy = Arc::new(crate::support::RequestProfileRuntimePolicy(Mutex::new(
        document(
            serde_json::json!({"client":"cli","platform":"macos","versionMode":"fixed","codexVersion":"0.170.0"}),
        ),
    )));
    let service = CodexOAuthAdminService::new(
        Arc::new(PendingStore::default()),
        Arc::new(Exchanger {
            id_token: "unused".into(),
        }),
        Arc::new(MemoryAccountStore::default()),
        CodexCredentialAdmin,
        profile(),
        policy.clone(),
    );
    let started = service
        .start_authorization(StartCodexOAuthAuthorization {
            mutation: mutation(),
        })
        .await
        .unwrap();
    let outer = Url::parse(&started.authorization_url).unwrap();
    let inner = outer
        .query_pairs()
        .find(|(name, _)| name == "authorize_url")
        .unwrap()
        .1
        .into_owned();
    let inner = Url::parse(&inner).unwrap();
    let parameters: std::collections::BTreeMap<_, _> = inner.query_pairs().into_owned().collect();
    assert_eq!(parameters["originator"], "codex_cli_rs");
    assert!(!parameters.contains_key("codex_app_version"));
    *policy.0.lock().unwrap() = document(serde_json::json!({"client":"unsupported"}));
    assert!(matches!(
        service
            .start_authorization(StartCodexOAuthAuthorization {
                mutation: mutation()
            })
            .await,
        Err(CodexOAuthAdminError::Profile(_))
    ));
}

fn profile() -> CodexWireProfileState {
    provider_openai::profile::CodexWireProfileState::new(Default::default())
}

#[tokio::test]
async fn separate_new_authorizations_use_distinct_surface_stable_ids() {
    let mut ids = Vec::new();
    for _ in 0..2 {
        let service = CodexOAuthAdminService::new(
            Arc::new(PendingStore::default()),
            Arc::new(Exchanger {
                id_token: "unused".to_owned(),
            }),
            Arc::new(MemoryAccountStore::default()),
            CodexCredentialAdmin,
            profile(),
            crate::support::runtime_policy(),
        );
        let started = service
            .start_authorization(StartCodexOAuthAuthorization {
                mutation: mutation(),
            })
            .await
            .expect("start OAuth authorization");
        let outer = Url::parse(&started.authorization_url).expect("outer authorization URL");
        let inner = outer
            .query_pairs()
            .find_map(|(key, value)| (key == "authorize_url").then(|| value.into_owned()))
            .and_then(|value| Url::parse(&value).ok())
            .expect("inner authorization URL");
        let surface_stable_id = inner
            .query_pairs()
            .find_map(|(key, value)| {
                (key == "source_surface_stable_id").then(|| value.into_owned())
            })
            .expect("surface stable ID");
        ids.push(surface_stable_id);
    }
    assert_ne!(ids[0], ids[1]);
}

#[tokio::test]
async fn repeated_reauthorization_preserves_surface_id_with_a_cleared_name() {
    let store = Arc::new(MemoryAccountStore::default());
    store
        .seed_oauth_credential(ImportCodexOAuthCredential {
            account_id: "acct_surface_reauth".to_owned(),
            name: "surface reauthorization".to_owned(),
            secret: secret("surface-reauth-access"),
            verified_account: account_profile("chatgpt-surface-reauth"),
            next_refresh_at: None,
            enabled: true,
        })
        .await;
    let account_id = ProviderAccountId::new("acct_surface_reauth").expect("account id");
    store
        .update_account(ProviderAccountUpdate {
            account_id: account_id.clone(),
            name: String::new(),
            email: Some("reauthorize@example.com".to_owned()),
            plan_type: None,
        })
        .await
        .unwrap();
    let mut surface_ids = Vec::new();
    for request_id in ["surface-reauth-first", "surface-reauth-second"] {
        let service = CodexOAuthAdminService::new(
            Arc::new(PendingStore::default()),
            Arc::new(Exchanger {
                id_token: "unused".to_owned(),
            }),
            store.clone(),
            CodexCredentialAdmin,
            profile(),
            crate::support::runtime_policy(),
        );
        let started = service
            .start_authorization(StartCodexOAuthAuthorization {
                mutation: reauthorization_mutation(account_id.clone(), request_id),
            })
            .await
            .expect("start OAuth reauthorization");
        let outer = Url::parse(&started.authorization_url).expect("outer authorization URL");
        let inner = outer
            .query_pairs()
            .find_map(|(key, value)| (key == "authorize_url").then(|| value.into_owned()))
            .and_then(|value| Url::parse(&value).ok())
            .expect("inner authorization URL");
        surface_ids.push(
            inner
                .query_pairs()
                .find_map(|(key, value)| {
                    (key == "source_surface_stable_id").then(|| value.into_owned())
                })
                .expect("surface stable ID"),
        );
    }

    assert_eq!(surface_ids[0], surface_ids[1]);
}

#[tokio::test]
async fn reauthorization_binds_the_selected_slot_to_the_new_oauth_account() {
    use secrecy::ExposeSecret;

    let store = Arc::new(MemoryAccountStore::default());
    let account_id = ProviderAccountId::new("acct_reauth").unwrap();
    store
        .seed_oauth_credential(ImportCodexOAuthCredential {
            account_id: account_id.to_string(),
            name: "local label".into(),
            secret: secret("original-access"),
            verified_account: account_profile("workspace-a"),
            next_refresh_at: None,
            enabled: true,
        })
        .await;
    let pending = Arc::new(PendingStore::default());
    let service = CodexOAuthAdminService::new(
        pending.clone(),
        Arc::new(Exchanger {
            id_token: id_token(serde_json::json!({
                "email": "b@example.com",
                "https://api.openai.com/auth": {
                    "chatgpt_user_id": "user-b",
                    "chatgpt_account_id": "workspace-b",
                    "chatgpt_plan_type": "plus"
                }
            })),
        }),
        store,
        CodexCredentialAdmin,
        profile(),
        crate::support::runtime_policy(),
    )
    .with_oauth_client_id("test-reauth-client");
    let started = service
        .start_authorization(StartCodexOAuthAuthorization {
            mutation: reauthorization_mutation(account_id.clone(), "reauth-request"),
        })
        .await
        .unwrap();
    let state = pending
        .pending
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .state
        .clone();
    let completed = service
        .complete_authorization(CompleteCodexOAuthAuthorization {
            owner_ref: "test-owner".into(),
            flow_id: started.flow_id,
            callback_url: SecretString::from(format!(
                "http://127.0.0.1:1455/auth/callback?code=browser&state={}",
                state.expose_secret()
            )),
        })
        .await
        .unwrap();
    let CompletedCodexOAuthCredential::Reauthorize(rotation) = completed.credential else {
        panic!("expected reauthorization")
    };
    let identity = rotation.replacement_identity.unwrap();
    assert_eq!(identity.upstream_user_id(), "user-b");
    assert_eq!(identity.upstream_account_id(), Some("workspace-b"));
    assert_eq!(rotation.profile.account_id, account_id);
    assert_eq!(rotation.profile.name, "local label");
    assert_eq!(rotation.profile.email.as_deref(), Some("b@example.com"));
    assert_eq!(rotation.profile.plan_type.as_deref(), Some("plus"));
    let credential = rotation.credential.into_parts();
    assert!(!credential.preserve_profile);
    let stored = credential.credential.expose_to_provider();
    assert_eq!(stored["client_id"], "test-reauth-client");
    assert_eq!(stored["scopes"], serde_json::json!(["openid", "profile"]));
    let runtime = CodexCredentialCodec::decode(&credential.credential).unwrap();
    assert!(runtime.principal.is_none());
    assert_eq!(
        runtime
            .authentication
            .oauth()
            .unwrap()
            .access_token
            .expose_secret(),
        "access-token-from-upstream"
    );
}

#[tokio::test]
async fn first_exchange_preserves_optional_local_name_and_upstream_email() {
    for name in ["", "My account"] {
        let (credential, _, _) = complete_with_name(
            id_token(serde_json::json!({ "email": "identity@example.com" })),
            name,
        )
        .await
        .expect("complete authorization with optional name");
        let CompletedCodexOAuthCredential::Create(account) = credential else {
            panic!("expected account creation");
        };
        assert_eq!(account.account.name(), name);
        assert_eq!(account.account.email(), Some("identity@example.com"));
    }
}

#[tokio::test]
async fn first_exchange_persists_the_installation_id_without_reusing_it_as_the_surface_id() {
    let (credential, pending_installation_id, surface_stable_id) = complete(id_token(
        serde_json::json!({ "email": "identity@example.com" }),
    ))
    .await
    .expect("completed OAuth exchange");
    let CompletedCodexOAuthCredential::Create(account) = credential else {
        panic!("expected account creation");
    };
    let runtime = CodexCredentialCodec::decode(&account.credential).expect("stored credential");

    let stored = account.credential.expose_to_provider();
    assert!(stored["client_id"].is_string());
    assert_eq!(stored["scopes"], serde_json::json!(["openid", "profile"]));
    assert_eq!(runtime.installation_id, pending_installation_id);
    assert_ne!(runtime.installation_id, surface_stable_id);
}

#[tokio::test]
async fn first_exchange_uses_official_id_token_claim_mapping_without_signature_validation() {
    let (credential, _, _) = complete(id_token(serde_json::json!({
        "email": "top@example.com",
        "https://api.openai.com/profile": { "email": "fallback@example.com" },
        "https://api.openai.com/auth": {
            "chatgpt_plan_type": "pro",
            "chatgpt_user_id": "chatgpt-user",
            "user_id": "fallback-user",
            "chatgpt_account_id": "workspace-id"
        }
    })))
    .await
    .expect("completed OAuth exchange");

    let CompletedCodexOAuthCredential::Create(account) = credential else {
        panic!("expected account creation");
    };
    assert_eq!(account.account.email(), Some("top@example.com"));
    assert_eq!(account.account.upstream_user_id(), Some("chatgpt-user"));
    assert_eq!(account.account.upstream_account_id(), Some("workspace-id"));
    assert_eq!(account.account.plan_type(), Some("pro"));
    assert_eq!(
        account
            .account
            .status_projection(SystemTime::now(), None)
            .status,
        AccountStatus::Normal
    );
    assert!(
        account.account.next_refresh_at().is_none(),
        "normal OAuth creation must not persist a margin-derived refresh time"
    );
}

#[tokio::test]
async fn first_exchange_permits_missing_identity_claims_but_requires_a_parseable_id_token() {
    let (credential, _, _) = complete(id_token(serde_json::json!({
        "https://api.openai.com/profile": { "email": "profile@example.com" }
    })))
    .await
    .expect("missing optional claims are allowed");
    let CompletedCodexOAuthCredential::Create(account) = credential else {
        panic!("expected account creation");
    };
    assert_eq!(account.account.email(), Some("profile@example.com"));
    assert_eq!(account.account.upstream_user_id(), None);
    assert_eq!(
        account
            .account
            .status_projection(SystemTime::now(), None)
            .status,
        AccountStatus::Error
    );

    let error = complete("header.not-base64.signature".to_owned())
        .await
        .expect_err("official local payload parsing rejects malformed id tokens");
    assert!(matches!(error, CodexOAuthAdminError::TokenRejected));
}

#[tokio::test]
async fn siwc_registration_requires_a_separate_agent_name_before_creating_a_flow() {
    let pending = Arc::new(PendingStore::default());
    let service = CodexOAuthAdminService::new(
        pending.clone(),
        Arc::new(Exchanger {
            id_token: String::new(),
        }),
        Arc::new(MemoryAccountStore::default()),
        CodexCredentialAdmin,
        profile(),
        crate::support::runtime_policy(),
    );
    for agent_name in [None, Some("  "), Some("bad\nname")] {
        let mutation = mutation()
            .with_authentication_kind(Some("siwc".into()))
            .with_agent_name(agent_name.map(str::to_owned));
        assert!(matches!(
            service
                .start_authorization(StartCodexOAuthAuthorization { mutation })
                .await,
            Err(CodexOAuthAdminError::InvalidInput)
        ));
    }
    assert!(pending.pending.lock().unwrap().is_none());
}

#[tokio::test]
async fn siwc_registration_preserves_pkce_and_rejects_ambiguous_callbacks() {
    use secrecy::ExposeSecret;
    use sha2::{Digest, Sha256};
    let host_id = Uuid::new_v4();
    for callback in [
        "http://127.0.0.1:1455/auth/callback?code=test",
        "http://127.0.0.1:1455/auth/callback?code=test&client_id=dynamic_agent_client",
        "http://127.0.0.1:1455/auth/callback?code=test&client_id=a&client_id=b",
        "http://127.0.0.1:1455/auth/callback?code=test&client_id=a&error=access_denied",
        "http://127.0.0.1:1455/auth/callback?code=test&client_id=a&state=second",
        "http://localhost:1455/auth/callback?code=test&client_id=a",
        "http://127.0.0.1:1455/other?code=test&client_id=a",
    ] {
        let pending = Arc::new(PendingStore::default());
        let service = CodexOAuthAdminService::new(
            pending.clone(),
            Arc::new(Exchanger {
                id_token: String::new(),
            }),
            Arc::new(MemoryAccountStore::default()),
            CodexCredentialAdmin,
            profile(),
            crate::support::runtime_policy(),
        )
        .with_siwc_host_id(host_id);
        let mutation = mutation()
            .with_authentication_kind(Some("siwc".into()))
            .with_agent_name(Some("  工作台 & QA + #1  ".into()));
        let mutation = PendingAuthorizationMutation::from_storage_v1(serde_json::Value::Object(
            mutation.to_storage_v1(),
        ))
        .unwrap();
        let started = service
            .start_authorization(StartCodexOAuthAuthorization { mutation })
            .await
            .unwrap();
        let url = Url::parse(&started.authorization_url).unwrap();
        assert_eq!(
            &url[..url::Position::AfterPath],
            "https://auth.openai.com/api/accounts/authorize"
        );
        let params = url.query_pairs().into_owned().collect::<BTreeMap<_, _>>();
        assert_eq!(params["client_id"], "dynamic_agent_client");
        assert_eq!(params["agent_name_hint"], "工作台 & QA + #1");
        assert!(
            !params
                .values()
                .any(|value| value.contains("new OAuth account"))
        );
        assert_eq!(params["ext_agent_host_id"], host_id.urn().to_string());
        assert_eq!(params["resource"], "https://api.openai.com/v1");
        assert_eq!(
            params["scope"],
            "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
        );
        assert_eq!(
            params["redirect_uri"],
            "http://127.0.0.1:1455/auth/callback"
        );
        assert_eq!(params["code_challenge_method"], "S256");
        {
            let lock = pending.pending.lock().unwrap();
            let stored = lock.as_ref().unwrap();
            assert_eq!(params["nonce"], stored.nonce.expose_secret());
            assert_eq!(
                params["code_challenge"],
                URL_SAFE_NO_PAD.encode(Sha256::digest(
                    stored.code_verifier.expose_secret().as_bytes()
                ))
            );
        }
        let result = service
            .complete_authorization(CompleteCodexOAuthAuthorization {
                owner_ref: "test-owner".into(),
                flow_id: started.flow_id,
                callback_url: SecretString::from(format!("{callback}&state={}", params["state"])),
            })
            .await;
        assert!(matches!(
            result,
            Err(CodexOAuthAdminError::CallbackRejected)
        ));
    }
}

#[tokio::test]
async fn siwc_reauthorization_keeps_the_issued_registration_and_rejects_kind_changes() {
    let store = Arc::new(MemoryAccountStore::default());
    let id = store.seed_siwc("acct_siwc").await.id().clone();
    let record = store.load_current_credential(&id).await.unwrap();
    let saved = CodexCredentialCodec::decode_complete(&record.credential).unwrap();
    assert_eq!(saved.authentication_kind(), "siwc");
    assert!(!format!("{saved:?}").contains("opaque-test"));
    let service = CodexOAuthAdminService::new(
        Arc::new(PendingStore::default()),
        Arc::new(Exchanger {
            id_token: String::new(),
        }),
        store,
        CodexCredentialAdmin,
        profile(),
        crate::support::runtime_policy(),
    );
    let mutation = reauthorization_mutation(id, "siwc-reauth");
    assert!(matches!(
        service
            .start_authorization(StartCodexOAuthAuthorization {
                mutation: mutation
                    .clone()
                    .with_authentication_kind(Some("oauth".into()))
            })
            .await,
        Err(CodexOAuthAdminError::Conflict)
    ));
    let started = service
        .start_authorization(StartCodexOAuthAuthorization { mutation })
        .await
        .unwrap();
    let params = Url::parse(&started.authorization_url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect::<BTreeMap<_, _>>();
    assert_eq!(params["client_id"], "app_issued");
    assert!(!params.contains_key("agent_name_hint"));
    assert!(!started.authorization_url.contains("opaque-test"));
    let result = service
        .complete_authorization(CompleteCodexOAuthAuthorization {
            owner_ref: "test-owner".into(),
            flow_id: started.flow_id,
            callback_url: SecretString::from(format!(
                "http://127.0.0.1:1455/auth/callback?code=code&client_id=changed&state={}",
                params["state"]
            )),
        })
        .await;
    assert!(matches!(
        result,
        Err(CodexOAuthAdminError::CallbackRejected)
    ));
}
