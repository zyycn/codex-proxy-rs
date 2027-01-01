//! transport 与验证端口的外置 fixture 驱动契约

use std::collections::VecDeque;
use std::future::ready;
use std::sync::{Arc, Mutex};

use gateway_core::account::CredentialState;
use provider_xai::{
    AuthorizationCallback, FailClosedTokenVerifier, FailureClass, FormValue, GrokCredentialAdmin,
    GrokOAuthClient, GrokOAuthConfig, GrokOAuthImportCandidate, GrokOAuthImportMetadata,
    GrokOAuthImportTokens, HttpMethod, OAuthError, OAuthHttpRequest, OAuthHttpResponse,
    OAuthHttpTransport, RedirectUriAllowlist, RefreshTokenGrant, SecretValue, TokenCandidate,
    TokenVerificationContext, TokenVerifier, TransportFailure, TransportFailureKind,
    TransportFuture, VerificationEvidence, VerificationFailure, VerificationFlow,
    VerificationFuture, VerificationMethod, VerifiedGrokAccount,
};

use crate::support::account_id;

const DISCOVERY: &[u8] = include_bytes!("fixtures/discovery.json");
const TOKEN_SUCCESS: &[u8] = include_bytes!("fixtures/token_success.json");
const REFRESH_SUCCESS: &[u8] = include_bytes!("fixtures/refresh_success.json");

#[tokio::test]
async fn oauth_refresh_rechecks_the_account_when_reusing_discovery() {
    use gateway_egress::AccountEgress;
    use provider_xai::{GrokCredentialRefresher, GrokOAuthRefreshClient, GrokRefreshFailure};

    let store = crate::support::MemoryProviderAccountStore::default();
    let denied = account_id("denied");
    let allowed = account_id("allowed");
    store.set_outbound_allowed(&denied, false);
    let transport = Arc::new(FixtureTransport::new(vec![
        response(200, DISCOVERY),
        response(200, REFRESH_SUCCESS),
    ]));
    let refresher = GrokOAuthRefreshClient::new(Arc::new(GrokOAuthClient::new(
        config(),
        crate::support::xai_wire_profile(),
        transport.clone(),
        Arc::new(FixtureVerifier),
        crate::support::runtime_policy(),
    )));
    let denied = AccountEgress::new(&store, &denied);
    let allowed = AccountEgress::new(&store, &allowed);
    assert_eq!(
        refresher.prepare_cycle(denied.clone()).await,
        Err(GrokRefreshFailure::OutboundDenied)
    );
    assert!(transport.requests().is_empty());
    refresher.prepare_cycle(allowed.clone()).await.unwrap();
    let token = SecretValue::new("fixture-refresh");
    assert!(matches!(
        refresher.refresh(denied, &token, None).await,
        Err(GrokRefreshFailure::OutboundDenied)
    ));
    refresher.refresh(allowed, &token, None).await.unwrap();
    assert_eq!(transport.requests().len(), 2);
}

#[tokio::test]
async fn oauth_discovery_exchange_and_refresh_use_current_global_identity() {
    use provider_xai::profile::selection::{GrokClientProfileSelection, VersionMode};
    let selected = |version: &str| {
        GrokClientProfileSelection {
            version_mode: VersionMode::Fixed,
            client_version: Some(version.to_owned()),
            target_os: "windows".into(),
            target_arch: "arm64".into(),
            ..Default::default()
        }
        .document()
        .unwrap()
    };
    let policy = Arc::new(crate::support::RequestProfileRuntimePolicy(Mutex::new(
        selected("9.8.7"),
    )));
    let transport = Arc::new(FixtureTransport::new(vec![
        response(200, DISCOVERY),
        response(200, TOKEN_SUCCESS),
        response(200, REFRESH_SUCCESS),
    ]));
    let client = GrokOAuthClient::new(
        config(),
        crate::support::xai_wire_profile(),
        transport.clone(),
        Arc::new(FixtureVerifier),
        policy.clone(),
    );
    let discovery = client.discover().await.unwrap();
    let allowlist =
        RedirectUriAllowlist::new(["https://gateway.example/oauth/grok/callback"]).unwrap();
    let pending = client
        .start_authorization_code(
            &discovery,
            allowlist
                .authorize("https://gateway.example/oauth/grok/callback")
                .unwrap(),
            None,
        )
        .unwrap();
    let state = state_from_authorization_url(&pending);
    let grant = pending
        .accept_callback(
            AuthorizationCallback::parse(&format!("code=fixture-code&state={state}")).unwrap(),
        )
        .unwrap();
    client
        .exchange_authorization_code(&discovery, grant)
        .await
        .unwrap();
    *policy.0.lock().unwrap() = selected("9.8.8");
    let grant = RefreshTokenGrant::new(SecretValue::new("refresh-test"));
    client.refresh(&discovery, &grant).await.unwrap();
    for (request, (method, version)) in transport.requests().iter().zip([
        (HttpMethod::Get, "9.8.7"),
        (HttpMethod::Post, "9.8.7"),
        (HttpMethod::Post, "9.8.8"),
    ]) {
        assert_eq!(request.method(), method);
        let header = |name| {
            request
                .headers()
                .iter()
                .find(|h| h.name() == name)
                .unwrap()
                .value()
        };
        assert_eq!(
            header("user-agent"),
            format!("grok-shell/{version} (windows; aarch64)")
        );
        assert_eq!(header("x-grok-client-version"), version);
    }
    *policy.0.lock().unwrap() = gateway_core::account::OpaqueProviderData::new(Default::default());
    assert!(client.refresh(&discovery, &grant).await.is_err());
    assert_eq!(transport.requests().len(), 3);
}

struct FixtureTransport {
    responses: Mutex<VecDeque<Result<OAuthHttpResponse, TransportFailure>>>,
    requests: Mutex<Vec<OAuthHttpRequest>>,
}

impl FixtureTransport {
    fn new(responses: Vec<Result<OAuthHttpResponse, TransportFailure>>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<OAuthHttpRequest> {
        self.requests
            .lock()
            .expect("fixture request lock is not poisoned")
            .clone()
    }
}

impl OAuthHttpTransport for FixtureTransport {
    fn execute(&self, request: OAuthHttpRequest) -> TransportFuture<'_> {
        self.requests
            .lock()
            .expect("fixture request lock is not poisoned")
            .push(request);
        let result = self
            .responses
            .lock()
            .expect("fixture response lock is not poisoned")
            .pop_front()
            .expect("fixture response queue has an entry");
        Box::pin(ready(result))
    }
}

#[derive(Debug)]
struct FixtureVerifier;

impl TokenVerifier for FixtureVerifier {
    fn verify<'a>(
        &'a self,
        context: TokenVerificationContext<'a>,
        candidate: TokenCandidate<'a>,
    ) -> VerificationFuture<'a> {
        Box::pin(async move {
            match context.flow() {
                VerificationFlow::AuthorizationCode => {
                    if context.expected_nonce().is_none() || candidate.id_token().is_none() {
                        return Err(VerificationFailure::Rejected);
                    }
                    Ok(VerificationEvidence::id_token("fixture-subject".to_owned()))
                }
                VerificationFlow::CredentialImport
                | VerificationFlow::CredentialImportRefreshed => Ok(
                    VerificationEvidence::user_info("fixture-subject".to_owned()),
                ),
            }
        })
    }
}

#[tokio::test]
async fn credential_import_should_require_exact_metadata_and_official_userinfo() {
    let transport = Arc::new(FixtureTransport::new(vec![response(200, DISCOVERY)]));
    let client = GrokOAuthClient::new(
        config(),
        crate::support::xai_wire_profile(),
        transport,
        Arc::new(FixtureVerifier),
        crate::support::runtime_policy(),
    );
    let discovery = client.discover().await.expect("discovery succeeds");
    let now = chrono::Utc::now();
    let candidate = GrokOAuthImportCandidate::new(
        GrokOAuthImportTokens::new(
            SecretValue::new("fixture-access-token".to_owned()),
            SecretValue::new("fixture-refresh-token".to_owned()),
            SecretValue::new("header.payload.signature".to_owned()),
        ),
        GrokOAuthImportMetadata::new(
            "Bearer".to_owned(),
            client.config().client_id().to_owned(),
            "openid offline_access grok-cli:access api:access".to_owned(),
            provider_xai::GROK_CLI_BASE_URL.to_owned(),
            now,
            now + chrono::Duration::hours(1),
        ),
    );

    let verified = client
        .verify_imported_credential(&discovery, candidate)
        .await
        .expect("strict imported credential should verify");

    assert_eq!(verified.evidence().method(), VerificationMethod::UserInfo);
    let prepared = GrokCredentialAdmin
        .prepare_verified_account(&VerifiedGrokAccount {
            account_id: account_id("verified-import"),
            name: "verified import".to_owned(),
            email: Some("verified@example.com".to_owned()),
            upstream_account_id: None,
            plan_type: None,
            tokens: verified,
            enabled: true,
        })
        .expect("Provider projects verified token lifetime");
    assert_eq!(prepared.account.credential_state(), CredentialState::Ready);
    assert!(prepared.account.next_refresh_at().is_none());
    let stored = prepared.credential.expose_to_provider();
    assert!(stored["id_token"].is_string());
    assert_eq!(
        stored["scopes"],
        serde_json::json!(["openid", "offline_access", "grok-cli:access", "api:access"])
    );
}

fn file_account() -> serde_json::Value {
    serde_json::json!({
        "authenticationKind":"oauth",
        "label":"fixture",
        "email":"owner@example.test",
        "connection":{"baseUrl":provider_xai::GROK_CLI_BASE_URL},
        "credentials":{
            "schemaVersion":2,
            "clientId":provider_xai::OFFICIAL_CLIENT_ID,
            "tokenType":"Bearer",
            "accessToken":"expired-access-token",
            "refreshToken":"import-refresh-token",
            "scopes":provider_xai::OFFICIAL_SCOPES,
            "accessTokenExpiresAt":chrono::Utc::now() - chrono::Duration::hours(1),
            "refreshTokenExpiresAt":chrono::Utc::now() + chrono::Duration::days(7),
            "nextRefreshAt":chrono::Utc::now() + chrono::Duration::minutes(5)
        }
    })
}

#[test]
fn invalid_file_profile_is_removed_before_refresh_token_deduplication() {
    use provider_xai::GrokOAuthImportDocument;
    let valid = file_account();
    for (key, value) in [
        ("label", "x".repeat(513)),
        ("label", " ".into()),
        ("email", String::new()),
        ("email", "x".repeat(2049)),
        ("email", "a\nb".into()),
    ] {
        let mut bad = valid.clone();
        bad[key] = value.into();
        assert!(GrokOAuthImportDocument::parse_json(&serde_json::to_vec(&bad).unwrap()).is_err());
        let batch = serde_json::json!({"accounts":[bad,valid]});
        let entries = GrokOAuthImportDocument::parse_json(&serde_json::to_vec(&batch).unwrap())
            .unwrap()
            .into_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name(), "fixture");
        assert_eq!(entries[0].email(), Some("owner@example.test"));
    }
}

#[tokio::test]
async fn imported_schedule_follows_the_tokens_kept_after_userinfo_verification() {
    for (refresh, rotate) in [(false, false), (true, false), (true, true)] {
        let mut file = file_account();
        let credentials = &mut file["credentials"];
        let mut responses = vec![response(200, DISCOVERY)];
        if refresh {
            let mut result: serde_json::Value = serde_json::from_slice(REFRESH_SUCCESS).unwrap();
            if !rotate {
                // 原 RT 与新 AT 各自合法，合并后的凭据可能超过单个令牌上限
                credentials["refreshToken"] = serde_json::json!("r".repeat(56 * 1024));
                result["access_token"] = serde_json::json!("a".repeat(8 * 1024));
                result.as_object_mut().unwrap().remove("refresh_token");
            }
            responses.push(response(200, &serde_json::to_vec(&result).unwrap()));
        } else {
            credentials["accessTokenExpiresAt"] =
                serde_json::json!(chrono::Utc::now() + chrono::Duration::hours(1));
        }
        let transport = Arc::new(FixtureTransport::new(responses));
        let client = GrokOAuthClient::new(
            config(),
            crate::support::xai_wire_profile(),
            transport.clone(),
            Arc::new(FixtureVerifier),
            crate::support::runtime_policy(),
        );
        let entry =
            provider_xai::GrokOAuthImportDocument::parse_json(&serde_json::to_vec(&file).unwrap())
                .unwrap()
                .into_entries()
                .pop()
                .unwrap();
        let discovery = client.discover().await.unwrap();
        let tokens = client
            .verify_imported_credential(&discovery, entry.into_candidate())
            .await
            .unwrap();
        assert_eq!(tokens.evidence().method(), VerificationMethod::UserInfo);
        let prepared = GrokCredentialAdmin
            .prepare_verified_account(&VerifiedGrokAccount {
                account_id: account_id("verified-import"),
                name: "fixture".into(),
                email: None,
                upstream_account_id: None,
                plan_type: None,
                tokens,
                enabled: true,
            })
            .unwrap();
        let stored = prepared.credential.expose_to_provider();
        assert_eq!(transport.requests().len(), if refresh { 2 } else { 1 });
        if refresh {
            assert!(prepared.account.next_refresh_at().is_none());
            let requests = transport.requests();
            assert!(
                requests[1]
                    .form()
                    .iter()
                    .any(|field| field.name() == "refresh_token"
                        && matches!(field.value(), FormValue::Secret(_)))
            );
        } else {
            assert_eq!(
                serde_json::json!(
                    prepared
                        .account
                        .next_refresh_at()
                        .map(chrono::DateTime::<chrono::Utc>::from)
                ),
                file["credentials"]["nextRefreshAt"]
            );
        }
        if rotate {
            assert_eq!(
                stored["refresh_token"],
                "fixture-rotated-refresh-token-not-usable"
            );
            assert!(stored["refresh_token_expires_at"].is_null());
        } else {
            assert_eq!(stored["refresh_token"], file["credentials"]["refreshToken"]);
            assert_eq!(
                stored["refresh_token_expires_at"],
                file["credentials"]["refreshTokenExpiresAt"]
            );
        }
    }
}

#[tokio::test]
async fn credential_import_should_reject_non_official_client_before_verification() {
    let transport = Arc::new(FixtureTransport::new(vec![response(200, DISCOVERY)]));
    let client = GrokOAuthClient::new(
        config(),
        crate::support::xai_wire_profile(),
        transport,
        Arc::new(FixtureVerifier),
        crate::support::runtime_policy(),
    );
    let discovery = client.discover().await.expect("discovery succeeds");
    let now = chrono::Utc::now();
    let candidate = GrokOAuthImportCandidate::new(
        GrokOAuthImportTokens::new(
            SecretValue::new("fixture-access-token".to_owned()),
            SecretValue::new("fixture-refresh-token".to_owned()),
            SecretValue::new("header.payload.signature".to_owned()),
        ),
        GrokOAuthImportMetadata::new(
            "Bearer".to_owned(),
            "another-client".to_owned(),
            "openid offline_access grok-cli:access api:access".to_owned(),
            provider_xai::GROK_CLI_BASE_URL.to_owned(),
            now,
            now + chrono::Duration::hours(1),
        ),
    );

    let error = client
        .verify_imported_credential(&discovery, candidate)
        .await
        .expect_err("another client must be rejected");

    assert!(matches!(
        error,
        provider_xai::GrokOAuthImportError::InvalidField("client_id")
    ));
}

fn response(status: u16, body: &[u8]) -> Result<OAuthHttpResponse, TransportFailure> {
    Ok(OAuthHttpResponse::new(status, body.to_vec()))
}

fn config() -> GrokOAuthConfig {
    GrokOAuthConfig::official().expect("fixture config is valid")
}

fn state_from_authorization_url(pending: &provider_xai::PendingAuthorization) -> String {
    pending
        .authorization_url()
        .query_pairs()
        .find_map(|(name, value)| (name == "state").then(|| value.into_owned()))
        .expect("authorization URL contains state")
}

#[tokio::test]
async fn authorization_code_flow_should_verify_before_returning_tokens() {
    let transport = Arc::new(FixtureTransport::new(vec![
        response(200, DISCOVERY),
        response(200, TOKEN_SUCCESS),
    ]));
    let client = GrokOAuthClient::new(
        config(),
        crate::support::xai_wire_profile(),
        transport.clone(),
        Arc::new(FixtureVerifier),
        crate::support::runtime_policy(),
    );
    let discovery = client.discover().await.expect("discovery succeeds");
    let allowlist = RedirectUriAllowlist::new(["https://gateway.example/oauth/grok/callback"])
        .expect("fixture allowlist is valid");
    let redirect = allowlist
        .authorize("https://gateway.example/oauth/grok/callback")
        .expect("fixture callback is allowlisted");
    let pending = client
        .start_authorization_code(&discovery, redirect, None)
        .expect("authorization starts");
    let state = state_from_authorization_url(&pending);
    let callback = AuthorizationCallback::parse(&format!("code=fixture-code&state={state}"))
        .expect("fixture callback parses");
    let grant = pending
        .accept_callback(callback)
        .expect("callback state is valid");

    let tokens = client
        .exchange_authorization_code(&discovery, grant)
        .await
        .expect("verified token exchange succeeds");

    assert_eq!(tokens.evidence().method(), VerificationMethod::IdToken);
    assert_eq!(transport.requests()[1].url().path(), "/oauth2/token");
    assert!(matches!(
        transport.requests()[1]
            .form()
            .iter()
            .find(|field| field.name() == "code")
            .map(|field| field.value()),
        Some(FormValue::Secret(_))
    ));
}

#[tokio::test]
async fn authorization_code_flow_should_fail_closed_without_verifier() {
    let transport = Arc::new(FixtureTransport::new(vec![
        response(200, DISCOVERY),
        response(200, TOKEN_SUCCESS),
    ]));
    let client = GrokOAuthClient::new(
        config(),
        crate::support::xai_wire_profile(),
        transport,
        Arc::new(FailClosedTokenVerifier),
        crate::support::runtime_policy(),
    );
    let discovery = client.discover().await.expect("discovery succeeds");
    let allowlist = RedirectUriAllowlist::new(["https://gateway.example/oauth/grok/callback"])
        .expect("fixture allowlist is valid");
    let redirect = allowlist
        .authorize("https://gateway.example/oauth/grok/callback")
        .expect("fixture callback is allowlisted");
    let pending = client
        .start_authorization_code(&discovery, redirect, None)
        .expect("authorization starts");
    let state = state_from_authorization_url(&pending);
    let callback = AuthorizationCallback::parse(&format!("code=fixture-code&state={state}"))
        .expect("fixture callback parses");
    let grant = pending
        .accept_callback(callback)
        .expect("callback state is valid");

    let error = client
        .exchange_authorization_code(&discovery, grant)
        .await
        .expect_err("unwired verification must fail closed");

    assert!(matches!(
        error,
        OAuthError::Verification(VerificationFailure::Unavailable)
    ));
}

#[tokio::test]
async fn refresh_should_preserve_ambiguous_send_classification() {
    let transport = Arc::new(FixtureTransport::new(vec![
        response(200, DISCOVERY),
        Err(TransportFailure::new(TransportFailureKind::Ambiguous)),
    ]));
    let client = GrokOAuthClient::new(
        config(),
        crate::support::xai_wire_profile(),
        transport,
        Arc::new(FailClosedTokenVerifier),
        crate::support::runtime_policy(),
    );
    let discovery = client.discover().await.expect("discovery succeeds");
    let grant = RefreshTokenGrant::new(SecretValue::new(
        "fixture-refresh-token-not-usable".to_owned(),
    ));

    let error = client
        .refresh(&discovery, &grant)
        .await
        .expect_err("ambiguous refresh must surface");

    assert_eq!(error.class(), FailureClass::Ambiguous);
}

#[tokio::test]
async fn refresh_should_return_rotated_token_without_id_token() {
    let transport = Arc::new(FixtureTransport::new(vec![
        response(200, DISCOVERY),
        response(200, REFRESH_SUCCESS),
    ]));
    let client = GrokOAuthClient::new(
        config(),
        crate::support::xai_wire_profile(),
        transport,
        Arc::new(FailClosedTokenVerifier),
        crate::support::runtime_policy(),
    );
    let discovery = client.discover().await.expect("discovery succeeds");
    let grant = RefreshTokenGrant::new(SecretValue::new(
        "fixture-refresh-token-not-usable".to_owned(),
    ));

    let refreshed = client
        .refresh(&discovery, &grant)
        .await
        .expect("fixture refresh succeeds");

    assert_eq!(
        refreshed
            .rotated_refresh_token()
            .expect("fixture rotates refresh token")
            .expose(),
        "fixture-rotated-refresh-token-not-usable"
    );
}
