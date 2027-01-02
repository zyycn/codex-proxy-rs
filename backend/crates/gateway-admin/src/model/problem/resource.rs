//! 分组、密钥、代理、设置与运维管理的公开错误

admin_problems! {
    GroupError("group") {
        NameRequired => Unprocessable, "name-required", "Account group name required";
        NameTooLong { limit: usize } => Unprocessable, "name-too-long", "Group name too long";
        NameInvalid => Unprocessable, "name-invalid", "Invalid group name";
        DescriptionTooLong { limit: usize } => Unprocessable, "description-too-long", "Group description too long";
        DescriptionInvalid => Unprocessable, "description-invalid", "Invalid group description";
        CatalogUnavailable => Unavailable, "catalog-unavailable", "Model catalog unavailable";
        PluginManaged => Conflict, "plugin-managed", "Group managed by a plugin instance";
        KeyReference => Conflict, "key-reference", "Group referenced by an API key";
        PluginAccountReference => Conflict, "plugin-account-reference", "Group contains plugin accounts";
        InUse => Conflict, "in-use", "Group in use";
    }
}

admin_problems! {
    KeyError("key") {
        BatchSelectionInvalid { limit: usize } => Invalid, "batch-selection-invalid", "Invalid API key selection";
        BatchChangesRequired => Invalid, "batch-changes-required", "No API key changes selected";
        GroupsInvalid => Invalid, "groups-invalid", "Invalid API key groups";
        BudgetWindowInvalid => Invalid, "budget-window-invalid", "Invalid budget window";
        BudgetLimitRequired => Invalid, "budget-limit-required", "Budget limit required";
        NotFound => NotFound, "not-found", "API key not found";
        ValidityInvalid => Invalid, "validity-invalid", "Invalid API key validity period";
        AlreadyExists => Conflict, "already-exists", "API key already exists";
        CursorSortMismatch => Invalid, "cursor-sort-mismatch", "Cursor and sort order mismatch";
        CursorInvalid => Invalid, "cursor-invalid", "Invalid API key cursor";
        SharingGroupsRequired => Invalid, "sharing-groups-required", "Group required for CPR sharing";
        SharingPoolRequired => Invalid, "sharing-pool-required", "Public account pool required";
        PluginManaged => Conflict, "plugin-managed", "API key managed by a plugin instance";
        TaskBound => Conflict, "task-bound", "API key bound to a plugin task";
        InUse => Conflict, "in-use", "API key in use";
        VerificationUnavailable => Unavailable, "verification-unavailable", "API key verification unavailable";
    }
}

admin_problems! {
    ProxyError("proxy") {
        QueryInvalid => Invalid, "query-invalid", "Invalid proxy query";
        LocationInvalid => Unprocessable, "location-invalid", "Invalid proxy location";
        TestBusy => RateLimited, "test-busy", "Proxy test limit reached";
        TargetLimitExceeded { limit: usize } => Unprocessable, "target-limit-exceeded", "Too many test targets";
        TargetNameInvalid { limit: usize } => Unprocessable, "target-name-invalid", "Invalid test target name";
        TargetNameDuplicate => Unprocessable, "target-name-duplicate", "Duplicate test target name";
        TargetUrlInvalid => Unprocessable, "target-url-invalid", "Invalid HTTPS test target URL";
        TargetUrlTooLong { limit: usize } => Unprocessable, "target-url-too-long", "Test target URL too long";
        TargetChanged => Conflict, "target-changed", "Test target changed";
        TargetNotFound => NotFound, "target-not-found", "Test target not found";
        AccountBindingChanged => Conflict, "account-binding-changed", "Proxy binding changed";
        AccountQueryInvalid => Invalid, "account-query-invalid", "Invalid linked account query";
        Changed => Conflict, "changed", "Proxy changed";
        ChangedBeforeTest => Conflict, "changed-before-test", "Proxy changed before testing";
        IdInvalid => Invalid, "id-invalid", "Invalid proxy ID";
        NameInvalid { limit: usize } => Unprocessable, "name-invalid", "Invalid proxy name";
        BatchSizeInvalid { limit: usize } => Invalid, "batch-size-invalid", "Invalid proxy batch size";
        BatchDuplicate => Invalid, "batch-duplicate", "Duplicate proxies in batch";
        Busy => Conflict, "busy", "Proxy busy";
        PluginAccountReference => Conflict, "plugin-account-reference", "Proxy linked to plugin accounts";
        UpdateSourceReference => Conflict, "update-source-reference", "Proxy used for plugin updates";
        ArtifactReference => Conflict, "artifact-reference", "Proxy used by installed plugin version";
        InUse => Conflict, "in-use", "Proxy in use";
    }
}

admin_problems! {
    SettingsError("settings") {
        ProfileCountExceeded { limit: usize } => Unprocessable, "profile-count-exceeded", "Too many client profiles";
        ProfileSizeExceeded { limit: usize } => Unprocessable, "profile-size-exceeded", "Client profile too large";
        ProfileUnsupported => Invalid, "profile-unsupported", "Client profiles unsupported";
        RetentionInvalid => Unprocessable, "retention-invalid", "Invalid retention period";
        RegexInvalid => Unprocessable, "regex-invalid", "Invalid or oversized regex";
        PreviewUnavailable => Invalid, "preview-unavailable", "Privacy preview unavailable";
        PrivacyRuleInvalid { index: usize } => Unprocessable, "privacy-rule-invalid", "Invalid privacy rule";
        ProviderInvalid => Invalid, "provider-invalid", "Invalid provider";
        ModelMappingsInvalid => Unprocessable, "model-mappings-invalid", "Invalid model mappings";
        Invalid => Unprocessable, "invalid", "Invalid runtime settings";
        WsWaitInvalid => Unprocessable, "ws-wait-invalid", "Invalid WebSocket connection wait";
        WsPoolInvalid => Unprocessable, "ws-pool-invalid", "Invalid WebSocket pool settings";
        HeadersInvalid => Unprocessable, "headers-invalid", "Invalid residency or routing header";
        CountryInvalid => Unprocessable, "country-invalid", "Invalid request country code";
        ProviderReadOnly => Invalid, "provider-read-only", "Provider settings are read-only";
        Changed => Conflict, "changed", "Runtime settings changed";
        ReservedMapping => Unprocessable, "reserved-mapping", "Reserved model mapping name or target";
    }
}

admin_problems! {
    PricingError("pricing") {
        SelectionInvalid { limit: usize } => Invalid, "selection-invalid", "Invalid number of models";
        Unsupported => Invalid, "unsupported", "Provider pricing unsupported";
        CatalogChanged => Invalid, "catalog-changed", "Price catalog changed";
        ModelMissing => Invalid, "model-missing", "Model missing from price catalog";
        ModelInvalid => Invalid, "model-invalid", "Invalid model ID";
        BuiltinDelete => Invalid, "builtin-delete", "Built-in price cannot be deleted";
        BandUnsupported => Invalid, "band-unsupported", "Unsupported price band";
        StandardRequired => Invalid, "standard-required", "Standard price required";
        MultiplierInvalid => Invalid, "multiplier-invalid", "Invalid price multiplier";
        SourceUnavailable => BadGateway, "source-unavailable", "External price catalog unavailable";
    }
}

admin_problems! {
    UsageError("usage") {
        QueueSelectionInvalid { limit: usize } => Invalid, "queue-selection-invalid", "Invalid queue query size";
        RecordIdRequired => Invalid, "record-id-required", "Usage record ID required";
        TargetIdInvalid => Invalid, "target-id-invalid", "Invalid diagnostic target ID";
        ErrorNotFound => NotFound, "error-not-found", "Error record missing or expired";
        RequestNotFound => NotFound, "request-not-found", "Request record missing or expired";
        DiagnosticsTimeout => Unavailable, "diagnostics-timeout", "Diagnostic collection timed out";
    }
}

admin_problems! {
    SystemError("system") {
        ClusterRequired => Conflict, "cluster-required", "Relay probe requires a cluster";
        TargetInvalid => Invalid, "target-invalid", "Invalid target instance UUID";
        TargetIsSelf => Invalid, "target-is-self", "Target is the current gateway";
        ProbeBusy => RateLimited, "probe-busy", "Relay probe in progress";
        OperationInvalid => Invalid, "operation-invalid", "Invalid system operation";
        OperationConflict => Conflict, "operation-conflict", "System operation conflict";
        UpstreamFailed => BadGateway, "upstream-failed", "Update service request failed";
        TargetVersionInvalid => Invalid, "target-version-invalid", "Invalid target gateway version";
        ManifestInvalid => Invalid, "manifest-invalid", "Release manifest invalid or mismatched";
        MigrationManifestInvalid => Invalid, "migration-manifest-invalid", "Invalid migration manifest";
        HistoryConflict { version: String } => Conflict, "history-conflict", "Migration history conflict";
        SchemaConflict { version: String, object: String } => Conflict, "schema-conflict", "Migration schema conflict";
        PluginConfigChanged => Conflict, "plugin-config-changed", "Plugin configuration changed";
        PluginIncomplete => Conflict, "plugin-incomplete", "Incomplete enabled plugin package";
        PluginIncompatible => Conflict, "plugin-incompatible", "Plugin compatibility check failed";
        RestartPlanChanged => Conflict, "restart-plan-changed", "Restart plan changed";
        RiskConfirmationRequired => Conflict, "risk-confirmation-required", "Plugin risk confirmation required";
    }
}

admin_problems! {
    BackupError("backup") {
        NoNextRun => Invalid, "no-next-run", "Backup schedule has no next run";
        StorageChanged => Conflict, "storage-changed", "Backup storage settings changed";
        SaveStorageFirst => Invalid, "save-storage-first", "Backup storage settings required";
        TestRequired => Invalid, "test-required", "Backup storage test required";
        NotReady => Conflict, "not-ready", "Backup not ready to download";
        StorageIncomplete => Invalid, "storage-incomplete", "Incomplete backup storage settings";
        DeleteBlocked => Conflict, "delete-blocked", "Backup still active";
        Changed => Conflict, "changed", "Backup status changed";
        NotFound => NotFound, "not-found", "Backup not found";
        EndpointRequired => Unprocessable, "endpoint-required", "Backup endpoint required";
        HttpsRequired => Unprocessable, "https-required", "HTTPS backup endpoint required";
        EndpointInvalid => Unprocessable, "endpoint-invalid", "Invalid backup endpoint";
        RegionInvalid => Unprocessable, "region-invalid", "Invalid backup storage region";
        BucketInvalid => Unprocessable, "bucket-invalid", "Invalid backup bucket name";
        KeyIdInvalid => Unprocessable, "key-id-invalid", "Invalid backup access key ID";
        SecretInvalid => Unprocessable, "secret-invalid", "Invalid backup access key";
        PrefixInvalid => Unprocessable, "prefix-invalid", "Invalid object prefix";
        ConfigInvalid => Invalid, "config-invalid", "Invalid backup configuration";
        RetentionInvalid => Invalid, "retention-invalid", "Backup retention too long";
        CronInvalid => Invalid, "cron-invalid", "Invalid backup cron expression";
        AlreadyRunning => Conflict, "already-running", "Backup already in progress";
        StorageLocked => Conflict, "storage-locked", "Backup storage target locked";
        Unavailable => Unavailable, "unavailable", "Backup service unavailable";
        RequestFailed => BadGateway, "request-failed", "Backup service request failed";
    }
}
