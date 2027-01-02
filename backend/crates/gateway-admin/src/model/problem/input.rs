//! 管理端请求里涉及多字段、批量单项与操作约束的公开错误

admin_problems! {
    InputError("input") {
        InvalidPath => Invalid, "invalid-path", "Invalid request path";
        InvalidContentType => UnsupportedMediaType, "invalid-content-type", "Invalid Content-Type header";
        CallbackQueryTooLarge => Invalid, "callback-query-too-large", "Callback query too long";
        CallbackStateRequired => Invalid, "callback-state-required", "Missing callback state";
        InvalidCallback => Invalid, "invalid-callback", "Unexpected callback state or body";

        UsageRangeExceeded { limit: usize } => Invalid, "usage-range-exceeded", "Usage period too long";
        StatisticsPeriodInvalid => Invalid, "statistics-period-invalid", "Choose a 7- or 30-day period";
        ReferenceWindowChanged => Conflict, "reference-window-changed", "Reference window changed";
        ErrorOriginRequiresFailure => Invalid, "error-origin-requires-failure", "Origin requires error status";
        DiagnosticTargetRequired => Invalid, "diagnostic-target-required", "Specify one request ID or error ID";

        ProxyFormatInvalid => Unprocessable, "proxy-format-invalid", "Invalid proxy settings";
        ProxyUrlRequired => Unprocessable, "proxy-url-required", "Proxy URL required";
        ProxyRevisionInvalid => Unprocessable, "proxy-revision-invalid", "Invalid proxy revision";
        ProxyRouteConflict => Unprocessable, "proxy-route-conflict", "Choose a single proxy route";
        DeviceVersionInvalid => Unprocessable, "device-version-invalid", "Reopen the device list";
        SignOutConfirmationRequired => Unprocessable, "sign-out-confirmation-required", "Confirm sign-out on all devices";
    }
}
