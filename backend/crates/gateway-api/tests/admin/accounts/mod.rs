//! 账号管理 HTTP 测试入口，以及订阅、资料与筛选投影测试

mod devices;
mod handlers;
mod import_tasks;
mod presenter;

mod personal_info {
    use chrono::{TimeZone as _, Utc};
    use gateway_admin::model::{
        AdminError,
        provider_credentials::{AccountPersonalInfo, ProviderSubscription},
    };
    use gateway_api::admin::accounts::{AccountPersonalInfoData, AccountSubscriptionData};
    use gateway_core::account::OpaqueProviderData;
    use serde_json::json;

    #[test]
    fn subscription_response_exposes_only_display_fields_and_preserves_unknowns() {
        let observed = Utc.with_ymd_and_hms(2026, 9, 14, 0, 0, 0).unwrap();
        let response = AccountSubscriptionData::from((
            ProviderSubscription {
                upstream: OpaqueProviderData::new(
                    serde_json::from_value(json!({"id":"private", "unknown": 1})).unwrap(),
                ),
                starts_at: None,
                expires_at: Some(observed),
                plan_type: Some("plus".to_owned()),
                is_active: Some(true),
                is_delinquent: Some(false),
                delinquent_since: Some(observed),
                grace_ends_at: Some(observed + chrono::Duration::days(1)),
                will_renew: None,
                billing_period: None,
                billing_currency: Some("USD".to_owned()),
                observed_at: observed,
            },
            gateway_api::TimePresenter::new(Default::default()),
        ));
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            json!({
                "startsAt": null, "startsAtDisplay": null,
                "expiresAt": "2026-09-14T00:00:00+00:00", "expiresAtDisplay": "2026-09-14 08:00:00",
                "planType":"plus", "isActive":true, "isDelinquent":false,
                "delinquentSince":"2026-09-14T00:00:00+00:00", "delinquentSinceDisplay":"2026-09-14 08:00:00",
                "graceEndsAt":"2026-09-15T00:00:00+00:00", "graceEndsAtDisplay":"2026-09-15 08:00:00",
                "willRenew": null, "billingPeriod": null, "billingCurrency": "USD",
                "observedAt": "2026-09-14T00:00:00+00:00", "observedAtDisplay": "2026-09-14 08:00:00"
            })
        );
    }

    #[test]
    fn personal_info_response_preserves_subscription_when_profile_fails() {
        let observed = Utc.with_ymd_and_hms(2026, 9, 14, 0, 0, 0).unwrap();
        let response = AccountPersonalInfoData::from((
            AccountPersonalInfo {
                profile: Err(AdminError::bad_gateway("上游服务请求失败")),
                subscription: Some(ProviderSubscription {
                    upstream: OpaqueProviderData::new(Default::default()),
                    starts_at: None,
                    expires_at: Some(observed),
                    plan_type: None,
                    is_active: None,
                    is_delinquent: None,
                    delinquent_since: None,
                    grace_ends_at: None,
                    will_renew: None,
                    billing_period: None,
                    billing_currency: None,
                    observed_at: observed,
                }),
            },
            gateway_api::TimePresenter::new(Default::default()),
        ));
        let value = serde_json::to_value(response).unwrap();
        assert!(value["profile"].is_null());
        assert_eq!(value["profileError"], "上游服务请求失败");
        assert!(value["subscription"].get("upstream").is_none());
        assert!(value["subscription"]["delinquentSinceDisplay"].is_null());
        assert!(value["subscription"]["graceEndsAtDisplay"].is_null());
        assert_eq!(
            value["subscription"]["expiresAt"],
            "2026-09-14T00:00:00+00:00"
        );
        assert_eq!(value.as_object().unwrap().len(), 3);
    }

    #[test]
    fn personal_info_response_preserves_unknown_subscription_and_profile_error() {
        let response = AccountPersonalInfoData::from((
            AccountPersonalInfo {
                profile: Err(AdminError::unavailable("服务商暂不可用")),
                subscription: None,
            },
            gateway_api::TimePresenter::new(Default::default()),
        ));
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            json!({
                "profile": null,
                "profileError": "服务商暂不可用",
                "subscription": null,
            })
        );
    }
}

mod query {
    use gateway_admin::model::accounts::{
        AccountSort, AccountSortField, AccountStatus, SortDirection,
    };
    use gateway_api::admin::accounts::ListQuery;
    use serde_json::json;

    #[test]
    fn account_query_should_filter_every_explicit_provider_id_literally() {
        for provider in ["all", "ALL", "example"] {
            let query: ListQuery = serde_json::from_value(json!({ "provider": provider })).unwrap();
            assert_eq!(
                query
                    .validate()
                    .unwrap()
                    .provider_kind
                    .as_ref()
                    .map(|kind| kind.as_str()),
                Some(provider)
            );
        }
    }

    #[test]
    fn account_query_should_only_omit_empty_provider_filters() {
        for value in [
            json!({}),
            json!({ "provider": "" }),
            json!({ "provider": "  " }),
        ] {
            let query: ListQuery = serde_json::from_value(value).unwrap();
            assert!(query.validate().unwrap().provider_kind.is_none());
        }
    }

    #[test]
    fn account_query_normalizes_search_and_preserves_filters_and_sort() {
        let query: ListQuery = serde_json::from_value(json!({
            "page": 3,
            "pageSize": 20,
            "provider": "xai",
            "search": "  operator  ",
            "status": "normal",
            "sortBy": "name",
            "sortDirection": "desc"
        }))
        .expect("deserialize account query");
        let query = query.validate().expect("validate account query");
        assert_eq!(query.page, 3);
        assert_eq!(query.page_size.get(), 20);
        assert!(matches!(
            query.provider_kind,
            Some(ref provider) if provider.as_str() == "xai"
        ));
        assert_eq!(query.search.as_deref(), Some("operator"));
        assert_eq!(query.status, Some(AccountStatus::Normal));
        assert_eq!(
            query.sort,
            [AccountSort {
                field: AccountSortField::Name,
                direction: SortDirection::Desc
            }]
        );
    }

    #[test]
    fn account_query_preserves_sort_priority_and_independent_directions() {
        use AccountSortField::{PlanType, Status, Usage};
        use SortDirection::{Asc, Desc};

        let query: ListQuery = serde_json::from_value(json!({
            "sortBy": "status,planType,usage",
            "sortDirection": "asc,desc,desc"
        }))
        .unwrap();
        assert_eq!(
            query.validate().unwrap().sort,
            [
                AccountSort {
                    field: Status,
                    direction: Asc
                },
                AccountSort {
                    field: PlanType,
                    direction: Desc
                },
                AccountSort {
                    field: Usage,
                    direction: Desc
                },
            ]
        );
        assert!(ListQuery::default().validate().unwrap().sort.is_empty());
    }

    #[test]
    fn account_query_should_parse_rate_limited_status() {
        let query: ListQuery = serde_json::from_value(json!({
            "status": "rate_limited"
        }))
        .expect("deserialize account query");

        assert_eq!(
            query.validate().expect("validate account query").status,
            Some(AccountStatus::RateLimited)
        );
    }

    #[test]
    fn account_query_should_reject_unbounded_page_size() {
        let query: ListQuery =
            serde_json::from_value(json!({"pageSize": 201})).expect("deserialize account query");
        assert_eq!(
            query.validate().expect_err("reject page size").field(),
            "pageSize"
        );
    }

    #[test]
    fn account_query_should_reject_invalid_sort_rules() {
        for (params, field) in [
            (json!({"sortBy": "usage"}), "sort"),
            (json!({"sortDirection": "desc"}), "sort"),
            (
                json!({"sortBy": "status,usage", "sortDirection": "asc"}),
                "sort",
            ),
            (
                json!({"sortBy": "name", "sortDirection": "asc,desc"}),
                "sort",
            ),
            (
                json!({"sortBy": "name,name", "sortDirection": "asc,desc"}),
                "sortBy",
            ),
            (
                json!({"sortBy": "usage,unknown", "sortDirection": "asc,desc"}),
                "sortBy",
            ),
            (
                json!({"sortBy": "usage,", "sortDirection": "asc,desc"}),
                "sortBy",
            ),
            (
                json!({"sortBy": "usage,status", "sortDirection": "asc,unknown"}),
                "sortDirection",
            ),
        ] {
            let query: ListQuery = serde_json::from_value(params).unwrap();
            assert_eq!(query.validate().unwrap_err().field(), field);
        }
    }

    #[test]
    fn account_query_should_reject_unknown_fields() {
        let mut query = json!({"page": 1, "pageSize": 20});
        serde_json::from_value::<ListQuery>(query.clone())
            .unwrap()
            .validate()
            .expect("valid account query");
        query["unknownField"] = json!(true);
        assert!(serde_json::from_value::<ListQuery>(query).is_err());
    }
}

mod profile_statistics {
    use chrono::NaiveDate;
    use gateway_admin::model::provider_credentials::{
        ProviderProfileActivityInsights, ProviderProfileDailyUsage, ProviderProfileInvocation,
        ProviderProfileStatistics, ProviderProfileStatisticsSummary,
    };
    use gateway_api::admin::accounts::{AccountProfileAvatarQuery, AccountProfileStatisticsData};
    use serde_json::json;

    #[test]
    fn profile_statistics_response_preserves_nullable_official_fields() {
        let response = AccountProfileStatisticsData::from((
            ProviderProfileStatistics {
                display_name: Some("Ada".to_owned()),
                username: Some("ada".to_owned()),
                image_url: Some("https://example.test/avatar.png".to_owned()),
                has_stats_error: false,
                summary: ProviderProfileStatisticsSummary {
                    total_text_tokens: Some(409_500_000),
                    peak_tokens: Some(267_000_000),
                    longest_task_duration_ms: Some(51_900_000),
                    current_streak_days: Some(16),
                    longest_streak_days: Some(32),
                },
                daily_usage: Some(vec![ProviderProfileDailyUsage {
                    date: NaiveDate::from_ymd_opt(2026, 8, 25).expect("usage date"),
                    tokens: 42,
                }]),
                activity_insights: ProviderProfileActivityInsights {
                    fast_mode_percent: Some(0.0),
                    reasoning_effort: Some("high".to_owned()),
                    reasoning_effort_percent: Some(48.0),
                    skills_explored: Some(8),
                    total_skills_used: Some(61),
                    total_threads: Some(2_391),
                    invocations: Some(vec![ProviderProfileInvocation {
                        invocation_type: "plugin".to_owned(),
                        plugin_id: Some("plugin_1".to_owned()),
                        plugin_name: Some("example".to_owned()),
                        skill_id: None,
                        skill_name: None,
                        usage_count: Some(29),
                    }]),
                },
            },
            gateway_api::TimePresenter::new(Default::default()),
        ));
        let value = serde_json::to_value(response).expect("serialize profile statistics");

        assert_eq!(value["displayName"], "Ada");
        assert_eq!(value["summary"]["totalTextTokens"], 409_500_000);
        assert_eq!(
            value["dailyUsage"][0],
            json!({"date": "2026-08-25", "tokens": 42})
        );
        assert_eq!(
            value["activityInsights"]["invocations"][0]["type"],
            "plugin"
        );
        assert_eq!(
            value["activityInsights"]["invocations"][0]["usageCount"],
            29
        );
        assert_eq!(value["activityInsights"]["fastModePercent"], 0.0);
        assert!(value["activityInsights"]["invocations"][0]["skillId"].is_null());
    }

    #[test]
    fn profile_avatar_query_accepts_only_bounded_cache_versions() {
        let valid: AccountProfileAvatarQuery = serde_json::from_value(json!({
            "accountId": "acct_openai",
            "version": "k9m2z1"
        }))
        .expect("decode avatar query");
        valid.validate().expect("validate avatar query");

        for version in ["", "contains-dash", "x23456789012345678901234567890123"] {
            let query: AccountProfileAvatarQuery = serde_json::from_value(json!({
                "accountId": "acct_openai",
                "version": version
            }))
            .expect("decode invalid avatar query");
            assert_eq!(
                query.validate().expect_err("reject version").field(),
                "version"
            );
        }
        assert!(
            serde_json::from_value::<AccountProfileAvatarQuery>(json!({
                "accountId": "acct_openai",
                "sourceUrl": "https://example.test/avatar"
            }))
            .is_err()
        );
    }
}

mod profile_avatar {
    use axum::body::to_bytes;
    use bytes::Bytes;
    use futures::stream;
    use gateway_admin::model::provider_credentials::ProviderProfileAvatar;
    use gateway_api::admin::accounts::profile_avatar_response;

    #[tokio::test]
    async fn profile_avatar_response_preserves_stream_metadata_and_private_cache() {
        let response = profile_avatar_response(ProviderProfileAvatar {
            content_type: Some("image/svg+xml".to_owned()),
            content_length: Some(6),
            etag: Some("\"v1\"".to_owned()),
            body: Box::pin(stream::iter([Ok(Bytes::from_static(b"avatar"))])),
        });

        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "image/svg+xml");
        assert_eq!(response.headers()["content-length"], "6");
        assert_eq!(response.headers()["etag"], "\"v1\"");
        assert_eq!(response.headers()["cache-control"], "private, max-age=3600");
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        assert_eq!(
            response.headers()["cross-origin-resource-policy"],
            "same-origin"
        );
        assert_eq!(
            response.headers()["content-security-policy"],
            "sandbox; default-src 'none'"
        );
        assert_eq!(
            to_bytes(response.into_body(), 16)
                .await
                .expect("avatar response body"),
            Bytes::from_static(b"avatar")
        );
    }
}

mod batch_update {
    use gateway_api::admin::accounts::{BatchUpdateAccountsRequest, UpdateAccountRequest};
    use serde_json::json;

    #[test]
    fn batch_update_should_accept_complete_atomic_payload() {
        let request: BatchUpdateAccountsRequest = serde_json::from_value(json!({
            "accountIds": ["acct_openai", "acct_xai"],
            "enabled": false,
            "concurrencyLimit": null,
            "weight": 1,
            "groupIds": ["grp_00000000000000000000000000000001"]
        }))
        .expect("deserialize batch update");

        request.validate().expect("validate batch update");
    }

    #[test]
    fn batch_update_should_reject_duplicate_or_invalid_account_ids() {
        for account_ids in [
            json!(["acct_same", "acct_same"]),
            json!(["not-an-account"]),
            json!([]),
        ] {
            let request: BatchUpdateAccountsRequest = serde_json::from_value(json!({
                "accountIds": account_ids,
                "enabled": true,
                "concurrencyLimit": 8,
                "weight": 100,
                "groupIds": []
            }))
            .expect("deserialize invalid batch update");
            assert_eq!(
                request.validate().expect_err("reject account IDs").field(),
                "accountIds"
            );
        }
    }

    #[test]
    fn batch_update_model_access_preserves_omitted_settings_and_rejects_unknown_fields() {
        let mut body = json!({
            "accountIds": ["acct_test"], "modelAccess": {"mode":"allowlist","models":["test-luna"]}
        });
        let request: BatchUpdateAccountsRequest =
            serde_json::from_value(body.clone()).expect("policy-only update");
        request.validate().expect("valid update");
        assert!(request.enabled.is_none());
        assert!(request.weight.is_none());
        assert!(request.group_ids.is_none());
        assert!(request.concurrency_limit.is_none());
        assert!(request.rpm_limit.is_none());
        body["unknownField"] = json!(true);
        assert!(serde_json::from_value::<BatchUpdateAccountsRequest>(body).is_err());
        let empty: BatchUpdateAccountsRequest =
            serde_json::from_value(json!({"accountIds":["acct_test"]})).expect("empty mutation");
        assert!(empty.validate().is_err());
    }

    #[test]
    fn batch_update_should_reject_invalid_scheduling_bounds_and_distinguish_clear_from_preserve() {
        for (concurrency_limit, weight, field) in [
            (json!(0), json!(1), "concurrencyLimit"),
            (json!(4294967296_u64), json!(1), "concurrencyLimit"),
            (json!(null), json!(0), "weight"),
            (json!(null), json!(101), "weight"),
        ] {
            let request: BatchUpdateAccountsRequest = serde_json::from_value(json!({
                "accountIds": ["acct_test"], "concurrencyLimit": concurrency_limit, "weight": weight,
            })).expect("deserialize bounds");
            assert_eq!(
                request.validate().expect_err("reject bounds").field(),
                field
            );
        }
        let cleared: BatchUpdateAccountsRequest = serde_json::from_value(json!({
            "accountIds": ["acct_test"], "concurrencyLimit": null
        }))
        .expect("clear concurrency override");
        cleared.validate().expect("valid clear");
        assert_eq!(cleared.concurrency_limit, Some(None));
        assert!(cleared.weight.is_none());
        for limit in [None, Some(0), Some(u32::MAX)] {
            let request: BatchUpdateAccountsRequest = serde_json::from_value(json!({
                "accountIds": ["acct_test"], "rpmLimit": limit
            }))
            .unwrap();
            request.validate().unwrap();
            assert_eq!(request.rpm_limit, Some(limit));
        }
        for invalid in [json!(-1), json!(1.5), json!(4294967296_u64)] {
            assert!(
                serde_json::from_value::<BatchUpdateAccountsRequest>(json!({
                    "accountIds": ["acct_test"], "rpmLimit": invalid
                }))
                .is_err()
            );
        }
    }

    #[test]
    fn single_update_should_require_the_same_complete_scheduling_contract() {
        let request: UpdateAccountRequest = serde_json::from_value(json!({
            "accountId": "acct_test",
            "enabled": true,
            "concurrencyLimit": 4294967295_u64,
            "weight": 100,
            "groupIds": []
        }))
        .expect("deserialize single update");
        request.validate().expect("validate single update");

        assert!(
            serde_json::from_value::<UpdateAccountRequest>(json!({
                "accountId": "acct_test",
                "enabled": true,
                "weight": 1,
                "groupIds": []
            }))
            .is_err()
        );
    }
}

#[test]
fn single_update_should_validate_optional_names_and_accept_clearing() {
    use gateway_api::admin::accounts::UpdateAccountRequest;
    use serde_json::json;

    let baseline = json!({
        "accountId": "acct_name", "enabled": true, "concurrencyLimit": null,
        "weight": 1, "groupIds": []
    });
    let omitted: UpdateAccountRequest = serde_json::from_value(baseline.clone()).unwrap();
    assert!(omitted.name.is_none());
    omitted.validate().unwrap();
    for (name, valid) in [
        (json!(null), true),
        (json!("  团队账号  "), true),
        (json!("a".repeat(512)), true),
        (json!("账".repeat(170)), true),
        (json!("账".repeat(171)), false),
        (json!("a".repeat(513)), false),
        (json!(""), true),
        (json!("   "), true),
        (json!(" \t "), false),
        (json!("账号\n名称"), false),
        (json!("账号\u{0085}"), false),
    ] {
        let mut input = baseline.clone();
        input["name"] = name;
        let request: UpdateAccountRequest = serde_json::from_value(input).unwrap();
        if valid {
            request.validate().expect("accept optional bounded name");
        } else {
            assert_eq!(request.validate().unwrap_err().field(), "name");
        }
    }
    let mut unknown = baseline;
    unknown["unknownField"] = json!(true);
    assert!(serde_json::from_value::<UpdateAccountRequest>(unknown).is_err());
}

#[test]
fn single_update_should_accept_optional_unicode_and_multiline_notes() {
    use gateway_api::admin::accounts::UpdateAccountRequest;
    use serde_json::json;
    for notes in [
        json!(null),
        json!(""),
        json!("团队备用\n第二行\t说明"),
        json!("备".repeat(500)),
    ] {
        let request: UpdateAccountRequest = serde_json::from_value(json!({
            "accountId": "acct_notes", "enabled": true, "concurrencyLimit": null,
            "weight": 1, "groupIds": [], "notes": notes
        }))
        .unwrap();
        request.validate().expect("accept bounded notes");
    }
}

#[test]
fn single_update_should_reject_oversized_notes_and_control_characters() {
    use gateway_api::admin::accounts::UpdateAccountRequest;
    use serde_json::json;
    for notes in [
        "备".repeat(501),
        "备注\0".to_owned(),
        "备注\u{001b}".to_owned(),
    ] {
        let request: UpdateAccountRequest = serde_json::from_value(json!({
            "accountId": "acct_notes", "enabled": true, "concurrencyLimit": null,
            "weight": 1, "groupIds": [], "notes": notes
        }))
        .unwrap();
        assert_eq!(request.validate().unwrap_err().field(), "notes");
    }
}

mod response {
    use gateway_api::admin::accounts::{AccountUsageView, AccountUsageWindowKind};
    use gateway_api::admin::presenter::format_decimal_currency;

    #[test]
    fn account_usage_view_should_keep_unobserved_numbers_null() {
        let view = AccountUsageView {
            window_kind: AccountUsageWindowKind::Quota,
            request_count: None,
            request_count_display: "-".to_owned(),
            input_tokens: None,
            input_tokens_display: "-".to_owned(),
            output_tokens: None,
            output_tokens_display: "-".to_owned(),
            cached_input_tokens: None,
            cached_input_tokens_display: "-".to_owned(),
            reasoning_output_tokens: None,
            reasoning_output_tokens_display: "-".to_owned(),
            image_input_tokens: None,
            image_input_tokens_display: "-".to_owned(),
            image_output_tokens: None,
            image_output_tokens_display: "-".to_owned(),
            image_request_count: None,
            image_request_count_display: "-".to_owned(),
            image_request_failed_count: None,
            image_request_failed_count_display: "-".to_owned(),
            total_tokens: None,
            total_tokens_display: "-".to_owned(),
            cache_write_input_tokens: None,
            cache_write_input_tokens_display: "-".to_owned(),
            last_used_at: None,
            last_used_at_full_display: None,
            last_used_at_display: "-".to_owned(),
            cost_estimate_status: "unknown".to_owned(),
            known_cost_count: None,
            partial_cost_count: None,
            unknown_cost_count: None,
            costs: Vec::new(),
            models: Vec::new(),
        };
        let value = serde_json::to_value(view).expect("serialize account usage");
        assert_eq!(value["windowKind"], "quota");
        assert!(value["inputTokens"].is_null());
        assert!(value["totalTokens"].is_null());
        assert!(value["reasoningOutputTokens"].is_null());
        assert_eq!(value["reasoningOutputTokensDisplay"], "-");
        assert_eq!(value["cacheWriteInputTokensDisplay"], "-");
    }

    #[test]
    fn account_usage_currency_should_limit_usd_to_four_fraction_digits() {
        assert_eq!(format_decimal_currency("0.1204956", "USD"), "$0.1205");
        assert_eq!(format_decimal_currency("0.99996", "USD"), "$1");
        assert_eq!(format_decimal_currency("0.0300", "USD"), "$0.03");
        assert_eq!(format_decimal_currency("0.00", "USD"), "$0");
        assert_eq!(format_decimal_currency("100.0000", "USD"), "$100");
        assert_eq!(format_decimal_currency("12.3000", "USD"), "$12.3");
        assert_eq!(format_decimal_currency("12.3456", "USD"), "$12.35");
        assert_eq!(format_decimal_currency("0.1204956", "CNY"), "CNY 0.1204956");
        assert_eq!(format_decimal_currency("12.3000", "CNY"), "CNY 12.3");
        assert_eq!(format_decimal_currency("100", "CNY"), "CNY 100");
    }
}

mod actions {
    use base64::Engine as _;
    use gateway_admin::model::{
        Revision,
        accounts::AccountConnectionTestEvent as DomainConnectionTestEvent,
        provider_credentials::{
            CredentialDeletionResult, CredentialImportResult, CredentialMutationResult,
        },
    };
    use gateway_api::admin::accounts::{
        AccountActionRequest, AccountConnectionTestEvent, AccountDeletionData,
        AccountDeletionRequest, AccountExportData, AccountExportQuery, AccountIdQuery,
        AccountImportData, AccountImportRequest, AccountMutationData, AccountRefreshRequest,
        AccountResetCreditConsumeRequest, AccountTestQuery, CompleteAccountAuthorizationRequest,
        StartAccountAuthorizationRequest, UpdateAccountRequest,
    };
    use gateway_core::{
        account::ProviderAccountId, engine::probe::AccountProbeErrorSource,
        error::GatewayErrorKind, upstream::UpstreamSendState,
    };
    use serde_json::json;

    #[test]
    fn export_should_require_explicit_unique_ids_and_confirmation() {
        let valid: AccountExportQuery = serde_json::from_value(json!({
            "accountIds": "acct_1,acct_2",
            "confirm": "export_sensitive_accounts"
        }))
        .expect("decode export query");
        assert_eq!(
            valid
                .into_ids()
                .expect("valid export")
                .into_iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>(),
            ["acct_1".to_owned(), "acct_2".to_owned()]
        );

        for query in [
            json!({ "accountIds": "", "confirm": "export_sensitive_accounts" }),
            json!({ "accountIds": "acct_1,acct_1", "confirm": "export_sensitive_accounts" }),
            json!({ "accountIds": "acct_1", "confirm": "yes" }),
        ] {
            assert!(
                serde_json::from_value::<AccountExportQuery>(query)
                    .expect("decode invalid export query")
                    .into_ids()
                    .is_err()
            );
        }
    }

    #[test]
    fn account_actions_should_validate_account_ids_and_reject_unknown_fields() {
        let id: AccountIdQuery =
            serde_json::from_value(json!({ "accountId": "acct_1" })).expect("decode ID query");
        assert!(id.validate().is_ok());
        let action: AccountActionRequest =
            serde_json::from_value(json!({ "accountId": "invalid-id" })).expect("decode action");
        assert_eq!(action.validate().unwrap_err().field(), "accountId");
        let mut body = json!({"accountId": "acct_1"});
        let refresh: AccountRefreshRequest =
            serde_json::from_value(body.clone()).expect("decode refresh");
        refresh.validate().unwrap();
        body["unknownField"] = json!(true);
        assert!(serde_json::from_value::<AccountRefreshRequest>(body).is_err());
    }

    #[test]
    fn reset_credit_consume_should_require_canonical_v4_idempotency_key() {
        let valid: AccountResetCreditConsumeRequest = serde_json::from_value(json!({
            "accountId": "acct_1",
            "creditId": "credit_1",
            "redeemRequestId": "8fbf302d-11df-4bd5-82e4-08e4b3df7874"
        }))
        .expect("decode reset-credit consume");
        valid.validate().expect("validate reset-credit consume");

        for (redeem_request_id, field) in [
            ("019c0000-0000-7000-8000-000000000000", "redeemRequestId"),
            ("8FBF302D-11DF-4BD5-82E4-08E4B3DF7874", "redeemRequestId"),
            ("invalid", "redeemRequestId"),
        ] {
            let request: AccountResetCreditConsumeRequest = serde_json::from_value(json!({
                "accountId": "acct_1",
                "redeemRequestId": redeem_request_id
            }))
            .expect("decode invalid reset-credit consume");
            assert_eq!(request.validate().expect_err("reject UUID").field(), field);
        }

        let invalid_credit: AccountResetCreditConsumeRequest = serde_json::from_value(json!({
            "accountId": "acct_1",
            "creditId": " ",
            "redeemRequestId": "8fbf302d-11df-4bd5-82e4-08e4b3df7874"
        }))
        .expect("decode invalid credit");
        assert_eq!(
            invalid_credit
                .validate()
                .expect_err("reject credit")
                .field(),
            "creditId"
        );
    }

    fn account_update_with_connection() -> serde_json::Value {
        json!({
            "accountId": "acct_api",
            "connection": {
                "baseUrl": "https://api.example.invalid/v1",
                "transport": "http"
            },
            "enabled": true,
            "concurrencyLimit": null,
            "weight": 1,
            "groupIds": []
        })
    }

    #[test]
    fn account_update_validates_connection_and_settings_together() {
        let mut request = account_update_with_connection();
        serde_json::from_value::<UpdateAccountRequest>(request.clone())
            .expect("decode combined save")
            .validate()
            .expect("omitted replacement key preserves the existing key");
        request["connection"]["apiKey"] = json!("test-replacement-key");
        request["concurrencyLimit"] = json!(0);
        assert_eq!(
            serde_json::from_value::<UpdateAccountRequest>(request)
                .unwrap()
                .validate()
                .unwrap_err()
                .field(),
            "concurrencyLimit"
        );
    }

    #[test]
    fn native_api_key_connection_accepts_address_and_key_without_transport() {
        let request: UpdateAccountRequest = serde_json::from_value(json!({
            "accountId":"acct_api", "enabled":true, "concurrencyLimit":null,
            "weight":1, "groupIds":[],
            "connection":{"baseUrl":"https://relay.example/antigravity/v1beta","apiKey":"fixture-key"}
        })).unwrap();
        request.validate().unwrap();
        let connection = request.connection.unwrap();
        assert!(connection.protocol.is_none());
        assert!(connection.transport.is_none());
        assert_eq!(connection.api_key.as_deref(), Some("fixture-key"));
    }

    #[test]
    fn account_connection_update_rejects_invalid_fields_and_generic_credentials() {
        let request = account_update_with_connection();
        for (field, value, expected) in [
            ("baseUrl", "", "connection.baseUrl"),
            ("transport", "websocket", "connection.transport"),
            ("apiKey", "", "connection.apiKey"),
            ("apiKey", "invalid key", "connection.apiKey"),
        ] {
            let mut invalid = request.clone();
            invalid["connection"][field] = json!(value);
            assert_eq!(
                serde_json::from_value::<UpdateAccountRequest>(invalid)
                    .unwrap()
                    .validate()
                    .unwrap_err()
                    .field(),
                expected
            );
        }
        for field in [
            "accountId",
            "provider",
            "accessToken",
            "refreshToken",
            "data",
            "unknownField",
        ] {
            let mut invalid = request.clone();
            invalid["connection"][field] = json!("unsupported");
            assert!(serde_json::from_value::<UpdateAccountRequest>(invalid).is_err());
        }
    }

    #[test]
    fn authorization_accepts_blank_names_and_checks_text_limits() {
        for name in ["", " ", "My account"] {
            let request: StartAccountAuthorizationRequest = serde_json::from_value(json!({
                "provider": "openai", "name": name
            }))
            .expect("decode authorization");
            assert!(request.validate().is_ok());
        }
        for name in ["bad\nname".to_owned(), "x".repeat(513)] {
            let request: StartAccountAuthorizationRequest = serde_json::from_value(json!({
                "provider": "openai", "name": name
            }))
            .expect("decode authorization");
            assert_eq!(request.validate().unwrap_err().field(), "name");
        }
    }

    #[test]
    fn reauthorization_accepts_an_account_id_and_rejects_unknown_fields() {
        let mut body = json!({"provider": "openai", "name": "", "accountId": "acct_1"});
        let authorization: StartAccountAuthorizationRequest =
            serde_json::from_value(body.clone()).expect("decode reauthorization");
        authorization.validate().unwrap();
        assert_eq!(authorization.account_id.as_deref(), Some("acct_1"));
        body["unknownField"] = json!(true);
        assert!(serde_json::from_value::<StartAccountAuthorizationRequest>(body).is_err());
    }

    #[test]
    fn credential_mutation_response_contains_only_the_account_id() {
        let response = AccountMutationData::from(CredentialMutationResult {
            config_revision: Revision::new(8).expect("config revision"),
            account_id: ProviderAccountId::new("acct_1").expect("account ID"),
            credential_revision: Some(Revision::new(9).expect("credential revision")),
        });

        assert_eq!(
            serde_json::to_value(response).expect("serialize credential mutation"),
            json!({ "accountId": "acct_1" })
        );
    }

    #[test]
    fn account_import_should_use_provider_and_opaque_data_fields() {
        let mut body = json!({
            "provider": "openai",
            "data": {
                "providerOwnedUnknownField": {"nested": [1, 2, 3]},
                "accounts": [{"credentials": {"access_token": "provider-validates-this"}}]
            }
        });
        let valid: AccountImportRequest =
            serde_json::from_value(body.clone()).expect("decode account import");
        valid.validate().unwrap();

        let invalid: AccountImportRequest = serde_json::from_value(json!({
            "provider": "xai",
            "data": []
        }))
        .expect("decode invalid account import");
        assert_eq!(invalid.validate().unwrap_err().field(), "data");
        let mut incomplete = body.clone();
        incomplete.as_object_mut().unwrap().remove("data").unwrap();
        assert!(serde_json::from_value::<AccountImportRequest>(incomplete).is_err());
        body["unknownField"] = json!(true);
        assert!(serde_json::from_value::<AccountImportRequest>(body).is_err());
    }

    #[test]
    fn oauth_complete_accepts_provider_issued_flow_ids_and_rejects_unknown_fields() {
        let flow_id = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([0xff; 32]);
        let mut payload = json!({
            "flowId": flow_id,
            "callbackUrl": "http://localhost/callback?code=ok"
        });
        for provider in ["openai", "xai", "antigravity"] {
            payload["provider"] = json!(provider);
            let request: CompleteAccountAuthorizationRequest =
                serde_json::from_value(payload.clone()).expect("decode OAuth completion");
            request.validate().expect(provider);
        }
        payload["unknownField"] = json!(true);
        assert!(serde_json::from_value::<CompleteAccountAuthorizationRequest>(payload).is_err());
    }

    #[test]
    fn account_deletion_should_validate_one_provider_batch_and_emit_account_ids() {
        let request: AccountDeletionRequest = serde_json::from_value(json!({
            "provider": "xai",
            "accountIds": ["acct_1", "acct_2"]
        }))
        .expect("decode account deletion");
        assert!(request.validate().is_ok());

        let duplicate: AccountDeletionRequest = serde_json::from_value(json!({
            "provider": "xai",
            "accountIds": ["acct_1", "acct_1"]
        }))
        .expect("decode duplicate account deletion");
        assert_eq!(duplicate.validate().unwrap_err().field(), "accountIds");

        let response = AccountDeletionData::from(CredentialDeletionResult {
            config_revision: Revision::new(9).expect("revision"),
            account_ids: vec![
                ProviderAccountId::new("acct_1").expect("account ID"),
                ProviderAccountId::new("acct_2").expect("account ID"),
            ],
        });
        assert_eq!(
            serde_json::to_value(response).expect("serialize account deletion"),
            json!({
                "deletedCount": 2,
                "accountIds": ["acct_1", "acct_2"]
            })
        );
    }

    #[test]
    fn account_import_response_should_emit_account_ids() {
        let response = AccountImportData::from_result(CredentialImportResult {
            created_ids: Default::default(),
            config_revision: Revision::new(8).expect("revision"),
            credential_ids: vec![ProviderAccountId::new("acct_imported").expect("account ID")],
        });
        assert_eq!(
            serde_json::to_value(response).expect("serialize account import"),
            json!({
                "importedCount": 1,
                "accountIds": ["acct_imported"]
            })
        );
    }

    #[test]
    fn connection_test_should_require_model_in_query() {
        let query: AccountTestQuery = serde_json::from_value(json!({
            "accountId": "acct_1",
            "modelId": " "
        }))
        .expect("decode connection test query");
        assert_eq!(query.validate().unwrap_err().field(), "modelId");
    }

    #[test]
    fn connection_test_events_include_display_times_and_upstream_error_details() {
        let mut events = [
            DomainConnectionTestEvent::Started {
                model: "grok-4.5".to_owned(),
            },
            DomainConnectionTestEvent::Request {
                model: "grok-4.5".to_owned(),
                input_text: "Reply with exactly OK.".to_owned(),
                stream: true,
                store: false,
            },
            DomainConnectionTestEvent::Content {
                text: "OK".to_owned(),
            },
            DomainConnectionTestEvent::Completed {},
            DomainConnectionTestEvent::Failed {
                source: AccountProbeErrorSource::Upstream,
                gateway_error_code: GatewayErrorKind::RateLimited,
                proxy_hint: None,
                send_state: Some(UpstreamSendState::Sent),
                message: "upstream unavailable".to_owned(),
                provider_error_code: Some("usage_exhausted".to_owned()),
                provider_error_type: Some("invalid_request_error".to_owned()),
                upstream_status: Some(429),
                upstream_content_type: Some("application/json".to_owned()),
                upstream_body: Some(r#"{"error":{"type":"usage_limit_reached"}}"#.to_owned()),
            },
        ]
        .map(|event| {
            AccountConnectionTestEvent::from((
                event,
                gateway_api::TimePresenter::new(Default::default()),
            ))
            .data
        });

        let timezone = gateway_core::time::DeploymentTimeZone::default();
        for event in &mut events {
            let at = event["occurredAt"]
                .as_str()
                .unwrap()
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap();
            let local = timezone.local(at);
            assert_eq!(
                event["occurredAtDisplay"],
                local.format("%Y-%m-%d %H:%M:%S").to_string()
            );
            assert_eq!(event["timeDisplay"], local.format("%H:%M:%S").to_string());
            let fields = event.as_object_mut().unwrap();
            fields.remove("occurredAt");
            fields.remove("occurredAtDisplay");
            fields.remove("timeDisplay");
        }

        assert_eq!(
            events,
            [
                json!({ "type": "test_start", "model": "grok-4.5", "text": "正在连接上游" }),
                json!({
                    "type": "request",
                    "payload": {
                        "model": "grok-4.5",
                        "input": [{
                            "role": "user",
                            "content": [{
                                "type": "input_text",
                                "text": "Reply with exactly OK."
                            }]
                        }],
                        "stream": true,
                        "store": false
                    }
                }),
                json!({ "type": "content", "text": "OK" }),
                json!({ "type": "test_complete", "success": true }),
                json!({
                    "type": "error",
                    "source": "upstream",
                    "gatewayErrorCode": "rate_limited",
                    "proxyHint": null,
                    "sendState": "sent",
                    "error": "upstream unavailable",
                    "providerErrorCode": "usage_exhausted",
                    "providerErrorType": "invalid_request_error",
                    "upstreamStatus": 429,
                    "upstreamContentType": "application/json",
                    "upstreamBody": r#"{"error":{"type":"usage_limit_reached"}}"#
                }),
            ]
        );
    }

    #[test]
    fn provider_export_document_should_serialize_but_never_debug_secret() {
        let secret = "provider-refresh-token-must-not-enter-debug";
        use gateway_admin::model::provider_credentials::{
            AccountExportBundle, ProviderDocument, ProviderExport,
        };
        use gateway_core::{account::OpaqueProviderData, routing::ProviderKind};
        let export = |kind: &str, value: serde_json::Value| ProviderExport {
            provider_kind: ProviderKind::new(kind).unwrap(),
            account_ids: vec![ProviderAccountId::new("acct_1").unwrap()],
            document: ProviderDocument::new(OpaqueProviderData::new(
                value.as_object().unwrap().clone(),
            )),
        };
        let accounts =
            json!([{"authenticationKind":"oauth","credentials":{"refreshToken":secret}}]);
        let custom = json!({"format":"opaque","accounts":[{"token":secret}]});
        let bundle = AccountExportBundle {
            exported_at: chrono::Utc::now(),
            documents: vec![
                export("openai", json!({"accounts":accounts})),
                export("custom", custom.clone()),
            ],
        };
        let document =
            AccountExportData::from((bundle, gateway_api::TimePresenter::new(Default::default())));
        assert!(!format!("{document:?}").contains(secret));
        let value = serde_json::to_value(document).unwrap();
        assert_eq!(value["version"], 1);
        assert!(value["fileName"].as_str().unwrap().ends_with(".json"));
        assert_eq!(
            value["documents"],
            json!([
                {"provider":"openai","accounts":accounts},{"provider":"custom","document":custom}
            ])
        );
    }
}

mod import_settings {
    use gateway_api::admin::accounts::{AccountImportRequest, CompleteAccountAuthorizationRequest};
    use serde_json::json;

    #[test]
    fn import_and_oauth_apply_the_same_settings_validation() {
        for (field, value) in [
            ("concurrencyLimit", json!(0)),
            ("concurrencyLimit", json!(4_294_967_296_u64)),
            ("weight", json!(0)),
            ("weight", json!(101)),
            ("groupIds", json!(["invalid-group"])),
            ("name", json!("名".repeat(171))),
            ("name", json!("名\n称")),
            ("name", json!("名称\u{0000}")),
            ("notes", json!("备".repeat(501))),
            ("notes", json!("备注\u{0000}")),
            ("notes", json!("备注\u{001b}")),
        ] {
            let mut settings =
                json!({"enabled": false, "concurrencyLimit": null, "weight": 1, "groupIds": []});
            settings[field] = value;
            let import: AccountImportRequest = serde_json::from_value(
                json!({"provider": "openai", "data": {}, "settings": settings}),
            )
            .expect("import request");
            let oauth: CompleteAccountAuthorizationRequest = serde_json::from_value(json!({"provider": "xai", "flowId": "flow-test", "callbackUrl": "code", "settings": settings})).expect("OAuth request");
            assert_eq!(
                import.validate().expect_err("invalid settings").field(),
                field
            );
            assert_eq!(
                oauth.validate().expect_err("invalid settings").field(),
                field
            );
        }
    }

    #[test]
    fn import_and_oauth_accept_optional_unicode_and_multiline_notes() {
        for notes in [
            json!(null),
            json!(""),
            json!("团队备用\n下月续费\t"),
            json!("备".repeat(500)),
        ] {
            let settings = json!({"enabled": true, "concurrencyLimit": null, "weight": 1, "groupIds": [], "notes": notes});
            let import: AccountImportRequest = serde_json::from_value(
                json!({"provider": "openai", "data": {}, "settings": settings}),
            )
            .unwrap();
            let oauth: CompleteAccountAuthorizationRequest = serde_json::from_value(json!({"provider": "xai", "flowId": "flow-test", "callbackUrl": "code", "settings": settings})).unwrap();
            import.validate().expect("import notes");
            oauth.validate().expect("OAuth notes");
        }
    }

    #[test]
    fn import_settings_require_a_complete_explicit_configuration() {
        let settings =
            json!({"enabled": false, "concurrencyLimit": null, "weight": 100, "groupIds": []});
        let request: AccountImportRequest =
            serde_json::from_value(json!({"provider": "openai", "data": {}, "settings": settings}))
                .expect("settings");
        assert!(request.validate().is_ok());
        for field in ["enabled", "concurrencyLimit", "weight", "groupIds"] {
            let mut incomplete = settings.clone();
            incomplete
                .as_object_mut()
                .expect("settings object")
                .remove(field);
            assert!(
                serde_json::from_value::<AccountImportRequest>(
                    json!({"provider": "openai", "data": {}, "settings": incomplete})
                )
                .is_err(),
                "missing {field}"
            );
        }
    }
}
