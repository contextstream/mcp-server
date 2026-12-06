//! Error types for the MCP server.

use std::fmt;
use thiserror::Error;

/// Result type alias using our Error type.
pub type Result<T> = std::result::Result<T, Error>;

/// Main error type for the MCP server.
#[derive(Debug, Error)]
pub enum Error {
    /// HTTP request error
    #[error("HTTP error ({status}): {message}")]
    Http {
        status: u16,
        message: String,
        code: ErrorCode,
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },

    /// Network error (connection failed, timeout, etc.)
    #[error("Network error: {0}")]
    Network(String),

    /// Configuration error
    #[error("Configuration error: {0}")]
    Config(String),

    /// Missing credentials
    #[error(
        "Missing credentials: Set CONTEXTSTREAM_API_KEY or CONTEXTSTREAM_JWT for authentication"
    )]
    MissingCredentials,

    /// Validation error
    #[error("Validation error: {0}")]
    Validation(String),

    /// A validation error whose reason is known where the call was refused.
    /// It reads exactly as [`Error::Validation`]; telemetry reports the reason
    /// as its class instead of guessing it from the text (#490).
    #[error("Validation error: {message}")]
    Refused {
        reason: ValidationReason,
        message: String,
    },

    /// Tool execution error
    #[error("Tool error: {0}")]
    Tool(String),

    /// Serialization/deserialization error
    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    /// UUID parsing error
    #[error("Invalid UUID: {0}")]
    InvalidUuid(#[from] uuid::Error),

    /// IO error
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    /// Rate limited
    #[error("Rate limited: {message}")]
    RateLimited {
        message: String,
        retry_after: Option<u64>,
    },

    /// Insufficient credits to perform the operation
    #[error("{message}")]
    InsufficientCredits {
        message: String,
        required: Option<i32>,
        available: Option<i32>,
    },

    /// The API refused the call for payment (HTTP 402 with the code
    /// `PAYMENT_REQUIRED`), e.g. a subscription past due beyond its grace
    /// period. Not a credit balance: never answered as "out of credits".
    #[error("Payment required: {message}")]
    PaymentRequired { message: String },

    /// Feature not available on current plan
    #[error("Feature not available: {0}")]
    PlanRestriction(String),

    /// Integration not connected
    #[error("Integration not connected: {0}")]
    IntegrationNotConnected(String),

    /// Request cancelled
    #[error("Request cancelled")]
    Cancelled,

    /// Request timeout
    #[error("Request timeout after {0} seconds")]
    Timeout(u64),
}

/// Whether a text message describes the known non-blocking Tree-sitter parser
/// failure emitted by the API during best-effort startup/index work.
pub fn is_non_blocking_parser_error_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let mentions_parser_error = message.contains("ParserError")
        || lower.contains("parser_error")
        || (lower.contains("parser error") && lower.contains("tree-sitter"));
    let marked_non_blocking = lower.contains("non-blocking")
        || lower.contains("non_blocking")
        || lower.contains("nonblocking");

    mentions_parser_error && marked_non_blocking
}

impl Error {
    /// Create an HTTP error from status and message.
    pub fn http(status: u16, message: impl Into<String>) -> Self {
        let message = message.into();
        let code = ErrorCode::from_status(status);
        Self::Http {
            status,
            message,
            code,
            source: None,
        }
    }

    /// Create an HTTP error with a specific code.
    pub fn http_with_code(status: u16, message: impl Into<String>, code: ErrorCode) -> Self {
        Self::Http {
            status,
            message: message.into(),
            code,
            source: None,
        }
    }

    /// The API router's own 404 for a path it does not have ([`RouteNotFound`]).
    pub fn route_not_found(message: impl Into<String>) -> Self {
        Self::Http {
            status: 404,
            message: message.into(),
            code: ErrorCode::NotFound,
            source: Some(Box::new(RouteNotFound)),
        }
    }

    /// Whether this is the API router's own answer for a path it does not have ([`RouteNotFound`]): an endpoint
    /// this deployment lacks, not a resource the caller may not open.
    pub fn is_route_not_found(&self) -> bool {
        matches!(
            self,
            Self::Http { status: 404, source: Some(source), .. }
                if source.downcast_ref::<RouteNotFound>().is_some()
        )
    }

    /// Whether this is a resource's 404: something the caller named is not there, or is one they may not open
    /// (the API answers a project the caller may not open as it answers an unknown id), and not a missing route.
    pub fn is_resource_not_found(&self) -> bool {
        matches!(self, Self::Http { status: 404, .. }) && !self.is_route_not_found()
    }

    /// A validation error whose reason is known where the call was refused
    /// (#490).
    pub fn refused(reason: ValidationReason, message: impl Into<String>) -> Self {
        Self::Refused {
            reason,
            message: message.into(),
        }
    }

    /// The text of a validation error, either kind, without its "Validation
    /// error: " prefix.
    pub fn validation_message(&self) -> Option<&str> {
        match self {
            Self::Validation(message) | Self::Refused { message, .. } => Some(message),
            _ => None,
        }
    }

    /// Whether this is a validation error, either kind.
    pub fn is_validation(&self) -> bool {
        self.validation_message().is_some()
    }

    /// Why a validation error was refused, when it was refused with a reason.
    pub fn validation_reason(&self) -> Option<ValidationReason> {
        match self {
            Self::Refused { reason, .. } => Some(*reason),
            _ => None,
        }
    }

    /// Get the error code.
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Http { code, .. } => *code,
            Self::Network(_) => ErrorCode::NetworkError,
            Self::Config(_) => ErrorCode::BadRequest,
            Self::MissingCredentials => ErrorCode::Unauthorized,
            Self::Validation(_) | Self::Refused { .. } => ErrorCode::ValidationError,
            Self::Tool(_) => ErrorCode::InternalError,
            Self::Serialization(_) => ErrorCode::BadRequest,
            Self::InvalidUuid(_) => ErrorCode::ValidationError,
            Self::Io(_) => ErrorCode::InternalError,
            Self::RateLimited { .. } => ErrorCode::RateLimited,
            Self::InsufficientCredits { .. } => ErrorCode::PaymentRequired,
            Self::PaymentRequired { .. } => ErrorCode::PaymentRequired,
            Self::PlanRestriction(_) => ErrorCode::Forbidden,
            Self::IntegrationNotConnected(_) => ErrorCode::NotFound,
            Self::Cancelled => ErrorCode::NetworkError,
            Self::Timeout(_) => ErrorCode::GatewayTimeout,
        }
    }

    /// Whether ContextStream could not be reached or would not serve the
    /// caller at all: the network, a timeout, missing or refused credentials,
    /// a server or gateway failure. A refusal of the request's own content (a
    /// 400 validation error, a 404, a plan limit) is not one.
    pub fn is_connection_failure(&self) -> bool {
        match self {
            Self::Http { status, .. } => matches!(status, 401 | 407 | 408) || *status >= 500,
            Self::Network(_) | Self::Timeout(_) | Self::MissingCredentials => true,
            _ => false,
        }
    }

    /// Check if this error is retryable.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Http { status, .. } => matches!(status, 408 | 429 | 500 | 502 | 503 | 504),
            Self::Network(_) => true,
            Self::Timeout(_) => true,
            Self::RateLimited { .. } => true,
            _ => false,
        }
    }

    /// Whether this error is a known non-blocking Tree-sitter parser failure
    /// reported by the API during best-effort startup/index work.
    ///
    /// These parser failures are useful in server-side logs but should not be
    /// surfaced verbatim to MCP clients because they are not actionable and do
    /// not prevent the session from continuing.
    pub fn is_non_blocking_parser_error(&self) -> bool {
        let message = match self {
            Self::Http { message, .. }
            | Self::Network(message)
            | Self::Config(message)
            | Self::Validation(message)
            | Self::Refused { message, .. }
            | Self::Tool(message)
            | Self::PlanRestriction(message)
            | Self::IntegrationNotConnected(message)
            | Self::RateLimited { message, .. }
            | Self::InsufficientCredits { message, .. }
            | Self::PaymentRequired { message } => message.as_str(),
            Self::MissingCredentials
            | Self::Serialization(_)
            | Self::InvalidUuid(_)
            | Self::Io(_)
            | Self::Cancelled
            | Self::Timeout(_) => return false,
        };

        is_non_blocking_parser_error_message(message)
    }

    /// Whether the API refused the key itself (HTTP 401), not a scope or a
    /// project. Every tool answers that the same way, ahead of any setup or
    /// project hint (#252, #386).
    pub fn is_key_refusal(&self) -> bool {
        matches!(self, Self::Http { status: 401, .. })
    }

    /// The API's refusal of an app's token ([`APP_TOKEN_REFUSED_CODE`]), with
    /// the API's own message. It reads as any other 403.
    pub fn app_token_refused(message: impl Into<String>) -> Self {
        Self::Http {
            status: 403,
            message: message.into(),
            code: ErrorCode::Forbidden,
            source: Some(Box::new(AppTokenRefused)),
        }
    }

    /// Whether the API refused the call because it came with a token issued to
    /// an app (an OAuth sign-in) where only an API key or the person's own
    /// session may act. Any other 403 (a restricted project, no write access)
    /// is not one.
    pub fn is_app_token_refusal(&self) -> bool {
        matches!(
            self,
            Self::Http {
                status: 403,
                source: Some(source),
                ..
            } if source.is::<AppTokenRefused>()
        )
    }

    /// User-facing error text with known internal/non-blocking implementation
    /// details removed. The original error should still be sent to tracing logs
    /// before this sanitized message is returned to a client.
    pub fn user_facing_message(&self) -> String {
        if self.is_non_blocking_parser_error() {
            return "ContextStream completed with an internal parse warning. The session can continue."
                .to_string();
        }
        // A 401 is the key itself being refused; say what to do about it (#252).
        if self.is_key_refusal() {
            return format!(
                "{self}. ContextStream did not accept the API key (invalid, expired or revoked). \
                 Save a valid key with `contextstream-mcp setup` (or `contextstream-mcp configure \
                 --api-key-stdin`) and restart the editor; for the hosted gateway, update the \
                 X-ContextStream-API-Key header in the editor's MCP config."
            );
        }

        self.to_string()
    }

    /// What a command says when its request to ContextStream at `api_url`
    /// failed. A server that did not answer has not refused the key, so it
    /// says where it tried, why that failed, and what to check. A refusal gets
    /// [`Self::user_facing_message`] (#338, #343).
    pub fn reach_message(&self, api_url: &str) -> String {
        const CHECK: &str =
            "Check the network connection, and CONTEXTSTREAM_API_URL if you set it.";
        if let Some(refusal) = self.tls_refusal(api_url) {
            return format!("{refusal}. {TLS_HINT}");
        }
        match self {
            Self::Network(_) => {
                format!("Could not reach ContextStream at {api_url} ({self}). {CHECK}")
            }
            Self::Timeout(seconds) => {
                format!("ContextStream at {api_url} did not answer within {seconds} s. {CHECK}")
            }
            _ => self.user_facing_message(),
        }
    }
}

/// The code the API answers with (HTTP 403, as the body's `error.code` and in
/// the `x-contextstream-error-code` header) when a call comes with a token
/// issued to an app, such as an OAuth sign-in, on a route that takes only an
/// API key or the person's own session: one that creates or reads credentials
/// or manages the account.
pub const APP_TOKEN_REFUSED_CODE: &str = "app_token_not_allowed";

/// Marks an [`Error::Http`] as the API's refusal of an app's token; see
/// [`Error::is_app_token_refusal`].
#[derive(Debug, Error)]
#[error("app_token_not_allowed")]
pub struct AppTokenRefused;

/// Guidance for API traffic behind an HTTPS-inspecting proxy.
pub const TLS_HINT: &str =
    "An HTTPS-inspecting proxy or firewall, or a wrong CONTEXTSTREAM_API_URL, usually causes this. \
     On macOS and Windows, set SSL_CERT_FILE to the proxy CA's PEM file. On Linux, install the CA \
     in the system certificate store or set SSL_CERT_FILE to its PEM file.";

impl Error {
    /// "ContextStream at <url> answered with a TLS certificate this machine
    /// does not accept (<why>)" when that is why a request failed. The server
    /// answered, so "could not reach" sent people to check their network
    /// connection (#369).
    pub fn tls_refusal(&self, api_url: &str) -> Option<String> {
        let Self::Network(message) = self else {
            return None;
        };
        let (_, detail) = message.split_once("invalid peer certificate: ")?;
        let detail = detail.trim();
        let why = if detail.starts_with("certificate expired") {
            "the certificate has expired".to_string()
        } else if detail.starts_with("UnknownIssuer") {
            "it is not signed by an authority this machine trusts".to_string()
        } else if detail.starts_with("certificate not valid for name") {
            "it is for another host name".to_string()
        } else if detail.starts_with("certificate not valid yet") {
            "the certificate is not valid yet".to_string()
        } else {
            detail.to_string()
        };
        Some(format!(
            "ContextStream at {api_url} answered with a TLS certificate this machine does not accept ({why})"
        ))
    }
}

/// Why a call was refused, for the class telemetry reports (#490). Each says
/// what kind of mistake it was and carries nothing the caller typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationReason {
    /// The tool has no such action.
    UnknownAction,
    /// No such kind of record (an entity kind, say).
    UnknownKind,
    /// A reference by id or title named no record; the API was asked.
    ReferenceNotFound,
    /// The call needs a workspace or project that could not be resolved.
    ScopeUnresolved,
    /// A number outside what the argument allows (a negative limit).
    OutOfRange,
    /// A value that is not one of those the argument allows.
    InvalidValue,
    /// A required argument is missing or empty.
    MissingArgument,
}

impl ValidationReason {
    /// The class suffix, as in `validation:unknown_action`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnknownAction => "unknown_action",
            Self::UnknownKind => "unknown_kind",
            Self::ReferenceNotFound => "reference_not_found",
            Self::ScopeUnresolved => "scope_unresolved",
            Self::OutOfRange => "out_of_range",
            Self::InvalidValue => "invalid_value",
            Self::MissingArgument => "missing_argument",
        }
    }
}

/// Error codes matching the TypeScript implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    NetworkError,
    BadRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    ValidationError,
    RateLimited,
    PaymentRequired,
    InternalError,
    BadGateway,
    ServiceUnavailable,
    GatewayTimeout,
    UnknownError,
}

impl ErrorCode {
    /// Convert HTTP status to error code.
    pub fn from_status(status: u16) -> Self {
        match status {
            0 => Self::NetworkError,
            400 => Self::BadRequest,
            401 => Self::Unauthorized,
            402 => Self::PaymentRequired,
            403 => Self::Forbidden,
            404 => Self::NotFound,
            409 => Self::Conflict,
            422 => Self::ValidationError,
            429 => Self::RateLimited,
            500 => Self::InternalError,
            502 => Self::BadGateway,
            503 => Self::ServiceUnavailable,
            504 => Self::GatewayTimeout,
            _ => Self::UnknownError,
        }
    }

    /// Get the string representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NetworkError => "NETWORK_ERROR",
            Self::BadRequest => "BAD_REQUEST",
            Self::Unauthorized => "UNAUTHORIZED",
            Self::Forbidden => "FORBIDDEN",
            Self::NotFound => "NOT_FOUND",
            Self::Conflict => "CONFLICT",
            Self::ValidationError => "VALIDATION_ERROR",
            Self::RateLimited => "RATE_LIMITED",
            Self::PaymentRequired => "PAYMENT_REQUIRED",
            Self::InternalError => "INTERNAL_ERROR",
            Self::BadGateway => "BAD_GATEWAY",
            Self::ServiceUnavailable => "SERVICE_UNAVAILABLE",
            Self::GatewayTimeout => "GATEWAY_TIMEOUT",
            Self::UnknownError => "UNKNOWN_ERROR",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// The code the API's router answers a path it does not have with, in `x-contextstream-error-code`. A 404 without it
/// is a resource's: something named is not there, or the caller may not open it.
pub const ROUTE_NOT_FOUND_CODE: &str = "ROUTE_NOT_FOUND";

/// The source of an HTTP 404 that is the API router's own answer for a path it does not have
/// ([`ROUTE_NOT_FOUND_CODE`]): an endpoint this deployment lacks. [`Error::is_route_not_found`] reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteNotFound;

impl fmt::Display for RouteNotFound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the API has no such route")
    }
}

impl std::error::Error for RouteNotFound {}

#[cfg(test)]
mod tests {
    use super::*;

    /// The API router's own 404 for a path it lacks is told apart from a resource's 404 (something
    /// named is not there, or the caller may not open it), which every other 404 is.
    #[test]
    fn the_routers_own_404_is_told_apart_from_a_resources() {
        let route = Error::route_not_found("Endpoint not found");
        assert!(route.is_route_not_found());
        assert!(!route.is_resource_not_found());
        assert_eq!(route.code(), ErrorCode::NotFound);
        let project = Error::http(404, "Not found: Project not found");
        assert!(project.is_resource_not_found());
        assert!(!project.is_route_not_found());
        assert!(!Error::http(403, "Forbidden").is_resource_not_found());
    }

    #[test]
    fn a_refused_call_reads_as_a_validation_error_and_keeps_its_reason() {
        // #490: the reason is the class telemetry reports, while the caller
        // sees the same text as before.
        let refused = Error::refused(ValidationReason::UnknownAction, "Unknown action: search.");
        assert_eq!(
            refused.to_string(),
            "Validation error: Unknown action: search."
        );
        assert_eq!(refused.code(), ErrorCode::ValidationError);
        assert_eq!(
            refused.validation_reason(),
            Some(ValidationReason::UnknownAction)
        );
        assert_eq!(
            refused.validation_message(),
            Some("Unknown action: search.")
        );
        assert!(refused.is_validation());
        assert_eq!(
            ValidationReason::ReferenceNotFound.as_str(),
            "reference_not_found"
        );

        let plain = Error::Validation("bad".to_string());
        assert_eq!(plain.validation_reason(), None);
        assert_eq!(plain.validation_message(), Some("bad"));
        assert!(!Error::Network("down".to_string()).is_validation());
    }

    #[test]
    fn only_a_401_is_a_key_refusal() {
        // #386
        let http = |status| Error::Http {
            status,
            message: "Unauthorized".to_string(),
            code: ErrorCode::BadRequest,
            source: None,
        };
        assert!(http(401).is_key_refusal());
        assert!(http(401)
            .user_facing_message()
            .contains("ContextStream did not accept the API key"));
        for error in [http(403), http(404), Error::Network("refused".into())] {
            assert!(!error.is_key_refusal(), "{error}");
        }
    }

    #[test]
    fn an_apps_token_refusal_is_a_403_that_reads_as_any_other() {
        let refused = Error::app_token_refused("An app connected to your account can't.");
        assert!(refused.is_app_token_refusal());
        assert_eq!(
            refused.to_string(),
            "HTTP error (403): An app connected to your account can't."
        );
        assert_eq!(refused.user_facing_message(), refused.to_string());
        assert_eq!(refused.code(), ErrorCode::Forbidden);
        assert!(!refused.is_key_refusal() && !refused.is_connection_failure());
        assert!(!refused.is_retryable());
        for other in [
            Error::http(
                403,
                "A review credential cannot be made for a restricted project",
            ),
            Error::http(401, "Unauthorized"),
            Error::Validation("app_token_not_allowed".into()),
        ] {
            assert!(!other.is_app_token_refusal(), "{other}");
        }
    }

    #[test]
    fn only_reach_auth_and_server_failures_are_connection_failures() {
        // #291: a 400 for the caller's own input is not a failed connection.
        let http = |status| Error::Http {
            status,
            message: String::new(),
            code: ErrorCode::BadRequest,
            source: None,
        };
        for error in [
            http(401),
            http(500),
            http(503),
            Error::Network("refused".into()),
            Error::Timeout(30),
            Error::MissingCredentials,
        ] {
            assert!(error.is_connection_failure(), "{error}");
        }
        for error in [
            http(400),
            http(403),
            http(404),
            http(422),
            http(429),
            Error::Validation("query too long".into()),
            Error::Tool("unknown tool".into()),
        ] {
            assert!(!error.is_connection_failure(), "{error}");
        }
    }

    #[test]
    fn test_error_code_from_status() {
        assert_eq!(ErrorCode::from_status(400), ErrorCode::BadRequest);
        assert_eq!(ErrorCode::from_status(401), ErrorCode::Unauthorized);
        assert_eq!(ErrorCode::from_status(429), ErrorCode::RateLimited);
        assert_eq!(ErrorCode::from_status(999), ErrorCode::UnknownError);
    }

    #[test]
    fn test_error_retryable() {
        assert!(Error::http(429, "rate limited").is_retryable());
        assert!(Error::http(503, "service unavailable").is_retryable());
        assert!(Error::Timeout(30).is_retryable());
        assert!(Error::Network("connection reset".to_string()).is_retryable());
        assert!(!Error::http(400, "bad request").is_retryable());
        assert!(!Error::http(401, "unauthorized").is_retryable());
    }

    #[test]
    fn test_non_blocking_parser_error_is_sanitized_for_users() {
        let err = Error::http(
            500,
            "Failed with non-blocking status code: ParserError: failed to parse AST",
        );

        assert!(err.is_non_blocking_parser_error());
        assert!(!err.user_facing_message().contains("ParserError"));
        assert!(!err
            .user_facing_message()
            .contains("non-blocking status code"));
    }

    #[test]
    fn an_unreachable_server_is_named_and_a_refusal_keeps_its_fix() {
        let url = "http://127.0.0.1:9";
        let offline =
            Error::Network("Connection failed: error sending request: Connection refused".into())
                .reach_message(url);
        assert!(
            offline.starts_with("Could not reach ContextStream at http://127.0.0.1:9 ("),
            "{offline}"
        );
        assert!(offline.contains("Connection refused"), "{offline}");
        assert!(
            offline.ends_with("CONTEXTSTREAM_API_URL if you set it."),
            "{offline}"
        );
        let slow = Error::Timeout(5).reach_message(url);
        assert!(
            slow.starts_with("ContextStream at http://127.0.0.1:9 did not answer within 5 s."),
            "{slow}"
        );
        let refused = Error::http(401, "Unauthorized");
        assert_eq!(refused.reach_message(url), refused.user_facing_message());
    }

    #[test]
    fn a_refused_key_says_how_to_fix_it_and_other_errors_are_unchanged() {
        let refused = Error::http(401, "Unauthorized").user_facing_message();
        assert!(
            refused.starts_with("HTTP error (401): Unauthorized."),
            "{refused}"
        );
        assert!(refused.contains("did not accept the API key"), "{refused}");
        assert!(refused.contains("contextstream-mcp setup"), "{refused}");

        let forbidden = Error::http(403, "Forbidden");
        assert_eq!(forbidden.user_facing_message(), forbidden.to_string());
    }

    #[test]
    fn test_regular_parser_error_context_is_not_suppressed() {
        let err = Error::Validation("parser error in user input".to_string());

        assert!(!err.is_non_blocking_parser_error());
        assert_eq!(err.user_facing_message(), err.to_string());
    }
}

#[cfg(test)]
mod tls_refusal_tests {
    use super::*;

    // The client trusts the authorities the machine trusts. Behind a proxy
    // that re-signs HTTPS the hint says where the machine is told about one.
    #[test]
    fn the_hint_says_how_to_make_the_machine_trust_a_proxys_authority() {
        assert!(TLS_HINT.contains("Linux"), "{TLS_HINT}");
        assert!(TLS_HINT.contains("macOS and Windows"), "{TLS_HINT}");
        assert!(TLS_HINT.contains("SSL_CERT_FILE"), "{TLS_HINT}");
        assert!(
            TLS_HINT.contains("wrong CONTEXTSTREAM_API_URL"),
            "{TLS_HINT}"
        );
    }

    #[test]
    fn a_refused_certificate_is_named_not_reported_as_unreachable() {
        // #369: the server answered; "could not reach" sent people to their network.
        let network = |detail: &str| {
            Error::Network(format!(
                "Connection failed: error sending request for url (https://x/api/v1/auth/me): invalid peer certificate: {detail}"
            ))
        };
        let url = "https://api.example";
        for (detail, why) in [
            ("certificate expired: verification time 1 (UNIX), but certificate is not valid after 0 (1 seconds ago)", "the certificate has expired"),
            ("UnknownIssuer", "it is not signed by an authority this machine trusts"),
            ("certificate not valid for name \"x\"; certificate is only valid for DnsName(\"y\")", "it is for another host name"),
        ] {
            let error = network(detail);
            assert_eq!(
                error.tls_refusal(url).as_deref(),
                Some(format!("ContextStream at {url} answered with a TLS certificate this machine does not accept ({why})").as_str())
            );
            let message = error.reach_message(url);
            assert!(message.ends_with(TLS_HINT), "{message}");
            assert!(!message.contains("Could not reach"), "{message}");
        }
        let refused = Error::Network("Connection failed: error sending request for url (http://127.0.0.1:9/): Connection refused (os error 111)".into());
        assert_eq!(refused.tls_refusal(url), None);
        assert!(refused
            .reach_message(url)
            .starts_with("Could not reach ContextStream at"));
    }
}
