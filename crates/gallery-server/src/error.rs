//! Error → HTTP mapping: every error response is a [`ErrorEnvelope`] with the status
//! given by [`ErrorCode::http_status`].

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

use gallery_types::api::{ErrorBody, ErrorCode, ErrorEnvelope};

/// An API error. Converts into an envelope response. Boxed so that `Result<T, ApiError>`
/// stays small.
#[derive(Debug, Clone)]
pub struct ApiError(Box<Inner>);

#[derive(Debug, Clone)]
struct Inner {
    code: ErrorCode,
    message: String,
    details: Option<serde_json::Value>,
    headers: Vec<(HeaderName, HeaderValue)>,
}

/// Result alias for handlers.
pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    /// An error with a code and message.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> ApiError {
        ApiError(Box::new(Inner {
            code,
            message: message.into(),
            details: None,
            headers: Vec::new(),
        }))
    }

    /// The error code (determines the status).
    pub fn code(&self) -> ErrorCode {
        self.0.code
    }

    /// The human-readable message.
    pub fn message(&self) -> &str {
        &self.0.message
    }

    /// Adds structured details.
    pub fn with_details(mut self, details: serde_json::Value) -> ApiError {
        self.0.details = Some(details);
        self
    }

    /// Adds a response header (`WWW-Authenticate`, `DPoP-Nonce`, `Upload-Offset`,
    /// `Retry-After`, …).
    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> ApiError {
        self.0.headers.push((name, value));
        self
    }

    /// 501 for a route whose handler lands in a later phase.
    pub fn not_implemented(route: &str) -> ApiError {
        ApiError::new(
            ErrorCode::NotImplemented,
            format!("{route} is not implemented yet"),
        )
    }

    /// 401 without credentials.
    pub fn unauthenticated() -> ApiError {
        ApiError::new(ErrorCode::Unauthenticated, "authentication required")
    }

    /// 403 for an insufficient role.
    pub fn forbidden(message: impl Into<String>) -> ApiError {
        ApiError::new(ErrorCode::Forbidden, message)
    }

    /// 404.
    pub fn not_found() -> ApiError {
        ApiError::new(ErrorCode::NotFound, "not found")
    }

    /// 400.
    pub fn bad_request(message: impl Into<String>) -> ApiError {
        ApiError::new(ErrorCode::BadRequest, message)
    }

    /// 500: logs `err` and answers with a generic message.
    pub fn internal(err: impl std::fmt::Display) -> ApiError {
        tracing::error!(error = %err, "internal error");
        ApiError::new(ErrorCode::Internal, "internal server error")
    }

    /// The envelope body.
    pub fn envelope(&self) -> ErrorEnvelope {
        ErrorEnvelope {
            error: ErrorBody {
                code: self.0.code,
                message: self.0.message.clone(),
                details: self.0.details.clone(),
            },
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.0.code, self.0.message)
    }
}

impl std::error::Error for ApiError {}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.0.code.http_status())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut response = (status, Json(self.envelope())).into_response();
        for (name, value) in self.0.headers {
            response.headers_mut().append(name, value);
        }
        response
    }
}

impl From<gallery_db::Error> for ApiError {
    fn from(e: gallery_db::Error) -> ApiError {
        match e {
            gallery_db::Error::Closed => {
                ApiError::new(ErrorCode::ServiceUnavailable, "database is shutting down")
            }
            // Shed load instead of queueing without bound (DESIGN.md §4.1).
            gallery_db::Error::Overloaded(queue) => {
                tracing::warn!(queue, "database overloaded; shedding a request");
                ApiError::new(
                    ErrorCode::ServiceUnavailable,
                    "the server is busy; try again",
                )
                .with_header(
                    axum::http::header::RETRY_AFTER,
                    HeaderValue::from_static("2"),
                )
            }
            gallery_db::Error::ReadTimeout => {
                tracing::warn!("database read timed out");
                ApiError::new(
                    ErrorCode::ServiceUnavailable,
                    "the query took too long; try again",
                )
                .with_header(
                    axum::http::header::RETRY_AFTER,
                    HeaderValue::from_static("5"),
                )
            }
            // A write for a device revoked meanwhile (guard triggers of the
            // `phone_people` 0002 migration, `gallery_library::sync::authority`).
            gallery_db::Error::Sqlite(e)
                if gallery_library::sync::authority::is_device_revoked(&e) =>
            {
                ApiError::new(ErrorCode::DeviceRevoked, "the device was revoked")
            }
            other => ApiError::internal(other),
        }
    }
}

fn from_status(status: StatusCode, message: String) -> ApiError {
    let code = match status {
        StatusCode::PAYLOAD_TOO_LARGE => ErrorCode::PayloadTooLarge,
        StatusCode::UNSUPPORTED_MEDIA_TYPE => ErrorCode::UnsupportedMediaType,
        StatusCode::UNPROCESSABLE_ENTITY => ErrorCode::ValidationFailed,
        _ => ErrorCode::BadRequest,
    };
    ApiError::new(code, message)
}

impl From<JsonRejection> for ApiError {
    fn from(r: JsonRejection) -> ApiError {
        from_status(r.status(), r.body_text())
    }
}

impl From<QueryRejection> for ApiError {
    fn from(r: QueryRejection) -> ApiError {
        ApiError::bad_request(r.body_text())
    }
}

impl From<PathRejection> for ApiError {
    fn from(r: PathRejection) -> ApiError {
        ApiError::bad_request(r.body_text())
    }
}
