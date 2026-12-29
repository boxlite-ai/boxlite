use super::*;
use std::borrow::Cow;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    Api,
    Transition,
    Readiness,
    Runner,
}

/// The public exec response depends on where a failure occurred. In
/// particular, an API validation of command fields has the Runner shape.
#[derive(Debug)]
pub(crate) struct Failure {
    pub status: u16,
    pub code: &'static str,
    pub message: Cow<'static, str>,
    pub origin: Origin,
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        let message = match error.code {
            "idempotency_request_mismatch" => {
                "Idempotency-Key was already used with a different request"
            }
            "idempotency_in_progress" => {
                "The original request has not recorded a response yet. Retry with the same Idempotency-Key."
            }
            "idempotency_outcome_unknown" => {
                "The original request has no recorded response and its outcome is unknown. This request was not executed again."
            }
            "idempotency_storage_unavailable" => "Request replay storage is unavailable",
            "insufficient_balance" => "Insufficient balance. Top up your organization to continue.",
            "invalid_state" => "Box unavailable or ambiguous; use the full Box ID",
            "invalid_argument" if error.status == 413 => "request entity too large",
            "invalid_argument" => "Bad Request",
            "unsupported" if error.status == 415 => "Unsupported Media Type",
            "unsupported" => "Only synchronous execution is supported; set sync to true",
            "unauthorized" | "unauthenticated" => "Unauthorized",
            "forbidden" | "permission_denied" => "Forbidden",
            "resource_exhausted" => "Too Many Requests",
            "not_found" => "Box not found",
            "timeout" => "Gateway Timeout",
            _ if error.status == 503 => "A dependency is temporarily unavailable.",
            _ => "An unexpected error occurred.",
        };
        Self::api(error, message)
    }
}

impl Failure {
    pub(super) fn api(error: ApiError, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            status: error.status,
            code: error.code,
            message: message.into(),
            origin: Origin::Api,
        }
    }

    pub(super) fn readiness(error: ApiError) -> Self {
        // Creation receipts retain a category but no public reason or job.
        let cause = match error.code {
            "image_pull_failed" => "Image pull failed",
            "invalid_argument" => "Invalid Box configuration",
            "invalid_state" => "Box name conflict",
            _ => "Unknown error",
        };
        Self {
            origin: Origin::Readiness,
            ..Self::api(error, format!("Box state transition failed: {cause}"))
        }
    }

    pub(super) fn pending(id: &str) -> Self {
        Self {
            origin: Origin::Transition,
            ..Self::api(
                STATE,
                format!("Box {id} state change is already in progress"),
            )
        }
    }

    pub(super) fn wake(error: ApiError, id: &str) -> Self {
        // Start has its own operation ID. A conflict here belongs to the
        // Box transition, not to the caller's Idempotency-Key.
        match error.code {
            "idempotency_in_progress" | "stale_box_version" => Self::pending(id),
            "startup_failed" | "runner_operation_failed" => {
                Self::readiness(ApiError::new(503, "engine_unavailable"))
            }
            "not_found" => Self {
                origin: Origin::Transition,
                ..Self::api(NOT_FOUND, format!("Box {id} not found"))
            },
            "queue_full" => BUSY.into(),
            "scheduler_unavailable" | "no_capacity" | "idempotency_outcome_unknown" => {
                UPSTREAM.into()
            }
            _ => error.into(),
        }
    }

    pub(super) fn field(field: &str, value: &Value, expected: &str) -> Self {
        // Keep the Go decoder's public diagnostic without quoting strings,
        // argument values, or keys from the environment map.
        let actual = match value {
            Value::Null => "null",
            Value::Bool(_) => "bool",
            Value::Number(n) if field == "max_output_bytes" => &format!("number {n}"),
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        };
        Self::runner(
            INVALID,
            format!(
                "invalid request: json: cannot unmarshal {actual} into Go struct field ExecRequest.{field} of type {expected}"
            ),
        )
    }

    pub(super) fn runner(error: ApiError, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            origin: Origin::Runner,
            ..Self::api(error, message)
        }
    }

    pub(super) fn transport(kind: io::ErrorKind) -> Self {
        match kind {
            io::ErrorKind::TimedOut => {
                Self::runner(GATEWAY_TIMEOUT, "Runner did not respond in time")
            }
            io::ErrorKind::PermissionDenied => Self::runner(LOST, "Bad Gateway"),
            _ => Self::runner(LOST, "Failed to reach Runner"),
        }
    }

    pub(super) fn from_runner(code: &str, user: Option<&str>) -> Self {
        // The Runner sends categories only. Reconstruct identifying details
        // from the caller's user spec, never from guest paths or error text.
        if matches!(code, "user_not_found" | "group_not_found") {
            let mut parts = user.unwrap_or_default().split(':');
            let (kind, name) = if code == "user_not_found" {
                ("User", parts.next())
            } else {
                ("Group", parts.nth(1))
            };
            let name = name
                .filter(|s| !s.is_empty() && s.len() <= 128 && !s.contains(char::is_control))
                .map(|s| format!(" '{s}'"))
                .unwrap_or_default();
            return Self::runner(
                INVALID,
                format!("boxlite: invalid argument: {kind}{name} not found (code=5)"),
            );
        }
        let (error, message) = match code {
            "timeout" => (ApiError::new(408, "timeout"), "execution timed out"),
            "lookup_timeout" => (GATEWAY_TIMEOUT, "context deadline exceeded"),
            "unsupported" => (UNSUPPORTED, "Synchronous execution is unsupported"),
            "invalid_state" => (STATE, "Box is not in a valid state for execution"),
            "stopped" => (ApiError::new(409, "stopped"), "Box stopped"),
            "invalid_argument" => (INVALID, "Invalid command or user"),
            "invalid_uid" => (
                INVALID,
                "boxlite: invalid argument: Invalid UID '4294967295': reserved credential ID (code=5)",
            ),
            "invalid_gid" => (
                INVALID,
                "boxlite: invalid argument: Invalid GID '4294967295': reserved credential ID (code=5)",
            ),
            "resource_exhausted" => (BUSY, "Execution resources exhausted"),
            "upstream_unavailable" => (UPSTREAM, "Execution service unavailable"),
            "runtime_closed" => (UPSTREAM, "boxlite: runtime closed (code=4)"),
            "instance_missing" => (LOST, "assigned box missing from runner"),
            "execution_failed" => (
                ApiError::new(422, "execution_failed"),
                "Command execution failed",
            ),
            "database_error" => (
                ApiError::new(503, "database_error"),
                "Runtime database unavailable",
            ),
            "engine_unavailable" => (
                ApiError::new(503, "engine_unavailable"),
                "Execution engine unavailable",
            ),
            "network_unavailable" => (
                ApiError::new(503, "network_unavailable"),
                "Network unavailable",
            ),
            "not_found" => (NOT_FOUND, "Resource not found"),
            "already_exists" => (
                ApiError::new(409, "already_exists"),
                "Resource already exists",
            ),
            "session_reaped" => (
                ApiError::new(410, "session_reaped"),
                "Execution session reaped",
            ),
            "insufficient_balance" => (
                ApiError::new(403, "insufficient_balance"),
                "Insufficient balance. Top up your organization to continue.",
            ),
            "image_pull_failed" => (ApiError::new(422, "image_pull_failed"), "Image pull failed"),
            "config_error" => (
                ApiError::new(500, "config_error"),
                "Runtime configuration error",
            ),
            "storage_error" => (ApiError::new(500, "storage_error"), "Runtime storage error"),
            "metadata_error" => (
                ApiError::new(500, "metadata_error"),
                "Runtime metadata error",
            ),
            "internal" => (ApiError::new(500, "internal"), "Internal Server Error"),
            _ => (LOST, "Bad Gateway"),
        };
        Self::runner(error, message)
    }
}
