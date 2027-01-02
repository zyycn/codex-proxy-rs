//! 账号管理、凭据操作与互联查询的公开错误

admin_problems! {
    AccountError("account") {
        NotFound => NotFound, "not-found", "Account not found";
        IdInvalid => Invalid, "id-invalid", "Invalid account ID";
        PluginApiRequired => Invalid, "plugin-api-required", "Plugin account API required";
        ReferenceOutOfScope => Invalid, "reference-out-of-scope", "Reference account outside key scope";
        IdentityChanged => Conflict, "identity-changed", "Account identity changed";

        ExportCountInvalid { limit: usize } => Invalid, "export-count-invalid", "Invalid account export size";
        ExportDuplicateIds => Invalid, "export-duplicate-ids", "Duplicate account IDs in export";
        ExportUnsupported => Invalid, "export-unsupported", "Selected accounts can’t be exported";
        ImportEmpty => Unprocessable, "import-empty", "No items to import";
        ImportLimitExceeded { limit: usize } => Unprocessable, "import-limit-exceeded", "Account import limit exceeded";
        DeleteSelectionInvalid { limit: usize } => Invalid, "delete-selection-invalid", "Invalid account selection";

        ProxyPaused => Conflict, "proxy-paused", "Account requests paused by proxy";
        ProxyDisabled => Invalid, "proxy-disabled", "Selected proxy is disabled";
        ProxyBindingUnavailable => Conflict, "proxy-binding-unavailable", "Linked proxy changed or unavailable";

        SchedulePolicyInvalid => Invalid, "schedule-policy-invalid", "Invalid schedule policy or version";
        ScheduleTargetInvalid => Invalid, "schedule-target-invalid", "Duplicate or invalid schedule target";
        ShiftInvalid => Invalid, "shift-invalid", "Invalid shift ID or time";
        ShiftsOverlap => Invalid, "shifts-overlap", "Shifts overlap for the same target";
        ScheduleQueryInvalid => Invalid, "schedule-query-invalid", "Invalid schedule paging or time";

        DevicesUnsupported => Invalid, "devices-unsupported", "Device management is unsupported";
        SubscriptionUnsupported => Invalid, "subscription-unsupported", "Subscription lookup is unsupported";
        ProfileUnsupported => Invalid, "profile-unsupported", "Profile lookup is unsupported";
        AvatarUnsupported => Invalid, "avatar-unsupported", "Account avatars are unsupported";
        ConcurrencyPageInvalid => Invalid, "concurrency-page-invalid", "Invalid paging for concurrency data";

        QuotaRefreshUnsupported => Invalid, "quota-refresh-unsupported", "Quota refresh is unsupported";
        QuotaResetUnsupported => Invalid, "quota-reset-unsupported", "Quota resets are unsupported";
        QuotaSettingsUnsupported => Invalid, "quota-settings-unsupported", "Quota bucket settings unsupported";
        QuotaObservationMissing => Invalid, "quota-observation-missing", "No quota data for this account";
        QuotaBucketUnobserved => Invalid, "quota-bucket-unobserved", "Only observed buckets can be set";
        QuotaBucketNotGeneral => Invalid, "quota-bucket-not-general", "This quota bucket has no confirmed scope";
        QuotaBucketModelMismatch => Invalid, "quota-bucket-model-mismatch", "Warmup model must belong to the quota bucket";
        CreditsUnsupported => Invalid, "credits-unsupported", "This account can’t use credits";
        QuotaForecastUnsupported => Invalid, "quota-forecast-unsupported", "Quota forecasts are unsupported";

        AutoResetUnsupported => Invalid, "auto-reset-unsupported", "Automatic credit reset unsupported";
        AutoResetPending => Conflict, "auto-reset-pending", "Automatic reset pending";
        ResetCreditBusy => Conflict, "reset-credit-busy", "Credit reset in progress";

        CredentialNotFound => NotFound, "credential-not-found", "Provider credentials not found";
        CredentialScopeMismatch => Conflict, "credential-scope-mismatch", "Credential scope mismatch";
        CredentialRotationMismatch => Conflict, "credential-rotation-mismatch", "Credential update mismatch";
        RefreshedCredentialRejected => BadGateway, "refreshed-credential-rejected", "Upstream rejected new credentials";
        PendingAuthInvalid => Invalid, "pending-auth-invalid", "Invalid pending authorization";
        AuthFlowIdInvalid => Invalid, "auth-flow-id-invalid", "Invalid authorization flow ID";
        OAuthBindingInvalid => Conflict, "oauth-binding-invalid", "OAuth binding expired";
        OAuthTargetMismatch => Conflict, "oauth-target-mismatch", "OAuth target mismatch";
        ReauthSettingsForbidden => Invalid, "reauth-settings-forbidden", "Settings locked during reauthorization";
        SettingsTargetMismatch => Invalid, "settings-target-mismatch", "Settings target another account";

        PeerReadDenied => BadGateway, "peer-read-denied", "Upstream denied access to peer data";
        PeerRateLimited => BadGateway, "peer-rate-limited", "Upstream peer rate limit reached";
        PeerResponseInvalid => BadGateway, "peer-response-invalid", "Invalid upstream peer response";
        PeerUnavailable => BadGateway, "peer-unavailable", "Upstream peer service unavailable";
    }
}
