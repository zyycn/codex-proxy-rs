//! 请求、认证和导入任务中共享的管理错误

admin_problems! {
    CommonError("common") {
        Internal => Internal, "internal", "Internal server error";
        InvalidRequest => Invalid, "invalid-request", "Invalid request";
        NotFound => NotFound, "not-found", "Resource not found";
        Conflict => Conflict, "conflict", "Resource conflict";
        RateLimited => RateLimited, "rate-limited", "Too many requests";
        UpstreamFailure => BadGateway, "upstream-failure", "Upstream request failed";
        UpstreamResultUnknown => UpstreamResultUnknown, "upstream-result-unknown", "Upstream result unknown";
        ServiceUnavailable => Unavailable, "service-unavailable", "Service unavailable";
        MalformedJson => Invalid, "malformed-json", "Malformed JSON";
        InvalidQuery => Invalid, "invalid-query", "Invalid query parameters";
        InvalidBody => Unprocessable, "invalid-body", "Invalid request body";
        JsonRequired => UnsupportedMediaType, "json-required", "JSON required";
        PayloadTooLarge => PayloadTooLarge, "payload-too-large", "Request body too large";
        RouteNotFound => NotFound, "route-not-found", "Route not found";
        MethodNotAllowed => MethodNotAllowed, "method-not-allowed", "Method not allowed";
        InvalidTimeRange => Invalid, "invalid-time-range", "Invalid time range";
        StaleRevision => Conflict, "stale-revision", "Resource changed";
        DuplicateName => Conflict, "duplicate-name", "Name already in use";
        StorageUnavailable => Unavailable, "storage-unavailable", "Storage unavailable";
        InvalidSelection => Invalid, "invalid-selection", "Invalid selection";
    }
}

admin_problems! {
    AuthError("auth") {
        SessionRequired => Unauthorized, "session-required", "Sign-in required";
        InvalidCredentials => Unauthorized, "invalid-credentials", "Invalid credentials";
        InvalidApiKey => Unauthorized, "invalid-api-key", "Invalid admin API key";
        Forbidden => Forbidden, "forbidden", "Access denied";
        LoginRateLimited { seconds: u64 } => RateLimited, "login-rate-limited", "Too many sign-in attempts";
        CurrentPasswordInvalid => Invalid, "current-password-invalid", "Incorrect current password";
        PasswordUnchanged => Invalid, "password-unchanged", "Password unchanged";
        PasswordPolicy => Invalid, "password-policy", "New password does not meet requirements";
        PasswordChanged => Conflict, "password-changed", "Password changed";
        SessionChanging => Unavailable, "session-changing", "Session update in progress";
    }
}

admin_problems! {
    ImportError("import") {
        Expired => NotFound, "expired", "Import task missing or expired";
        InvalidInput => Invalid, "invalid-input", "Invalid import item";
        SubmissionConflict => Conflict, "submission-conflict", "Submission ID already in use";
        Stopping => Unavailable, "stopping", "Service shutting down";
        QueueFull => RateLimited, "queue-full", "Import queue full";
        ResultUnknown => UpstreamResultUnknown, "result-unknown", "Import result unknown";
        LeaseExpired => Unavailable, "lease-expired", "Import lease expired";
    }
}

admin_problems! {
    ValidationError("validation") {
        Invalid => Unprocessable, "invalid", "Invalid value";
        Required => Unprocessable, "required", "Required value";
        OutOfRange { min: usize, max: usize } => Unprocessable, "out-of-range", "Value out of range";
    }
}
