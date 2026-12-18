use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

/// An API error: HTTP status, a stable code and a message safe to show (never document contents or secrets).
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> ApiError {
        ApiError { status, code, message: message.into() }
    }
    pub fn bad_request(m: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", m)
    }
    pub fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", "a valid API key is required")
    }
    pub fn forbidden(m: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", m)
    }
    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", "not found")
    }
    pub fn conflict(m: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", m)
    }
    pub fn internal(e: impl std::fmt::Display) -> Self {
        tracing::error!(error = %e, "internal error");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "internal error")
    }
}

/// The database is unreachable, restarting, failing over, full or overloaded: worth retrying later, unlike a
/// query that is wrong.
pub fn db_unavailable(e: &sqlx::Error) -> bool {
    match e {
        sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::Protocol(_)
        | sqlx::Error::WorkerCrashed => true,
        // Connection exceptions (08), shutdown or start-up (57P01-03), a statement or lock timeout (57014,
        // 55P03), insufficient resources such as a full disk (53), serialization failures and deadlocks (40),
        // and writes reaching a standby after a failover (25006).
        sqlx::Error::Database(d) => d.code().is_some_and(|c| {
            c.starts_with("08")
                || c.starts_with("53")
                || c.starts_with("40")
                || matches!(c.as_ref(), "57P01" | "57P02" | "57P03" | "57014" | "55P03" | "25006")
        }),
        _ => false,
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        // A character PostgreSQL cannot store (U+0000) is the client's input, not our failure.
        if let sqlx::Error::Database(d) = &e
            && d.code().as_deref() == Some("22021")
        {
            return ApiError::bad_request("text must not contain NUL characters");
        }
        if db_unavailable(&e) {
            tracing::warn!(error = %e, "database unavailable");
            return ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "the service is temporarily unavailable; nothing was changed, retry later",
            );
        }
        ApiError::internal(e)
    }
}

/// A JSON body whose rejection is this API's JSON error (docs/API.md), not the framework's plain text.
pub struct JsonBody<T>(pub T);

/// An optional JSON body: empty or whitespace-only bodies produce `T::default()`, and non-empty bodies are parsed
/// through Axum's [`Json`] extractor (defaulting a missing `Content-Type` to `application/json`).
pub struct OptionalJsonBody<T>(pub T);

/// Query parameters, likewise.
pub struct Params<T>(pub T);

/// A raw body (a document), likewise: a body over the limit without a declared length (`413`) or one cut off for
/// arriving too slowly (`400`) is refused in the API's JSON, not as the framework's text.
pub struct RawBody(pub axum::body::Bytes);

fn rejected(status: StatusCode, text: String) -> ApiError {
    let code = match status {
        StatusCode::UNSUPPORTED_MEDIA_TYPE => "unsupported_media_type",
        StatusCode::PAYLOAD_TOO_LARGE => "payload_too_large",
        _ => "bad_request",
    };
    ApiError::new(status, code, text)
}

impl<T: serde::de::DeserializeOwned, S: Send + Sync> axum::extract::FromRequest<S> for JsonBody<T> {
    type Rejection = ApiError;

    async fn from_request(req: axum::extract::Request, st: &S) -> Result<Self, ApiError> {
        Json::<T>::from_request(req, st)
            .await
            .map(|Json(v)| JsonBody(v))
            .map_err(|e| rejected(e.status(), e.body_text()))
    }
}

impl<T: serde::de::DeserializeOwned + Default, S: Send + Sync> axum::extract::FromRequest<S> for OptionalJsonBody<T> {
    type Rejection = ApiError;

    async fn from_request(req: axum::extract::Request, st: &S) -> Result<Self, ApiError> {
        let content_type = req.headers().get(axum::http::header::CONTENT_TYPE).cloned();
        let bytes = axum::body::Bytes::from_request(req, st).await.map_err(|e| rejected(e.status(), e.body_text()))?;
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(OptionalJsonBody(T::default()));
        }
        let mut builder = axum::extract::Request::builder();
        match content_type {
            Some(ct) => builder = builder.header(axum::http::header::CONTENT_TYPE, ct),
            None => builder = builder.header(axum::http::header::CONTENT_TYPE, "application/json"),
        }
        let req = builder
            .body(axum::body::Body::from(bytes))
            .map_err(|e| rejected(StatusCode::BAD_REQUEST, e.to_string()))?;
        Json::<T>::from_request(req, st).await.map(|Json(v)| OptionalJsonBody(v)).map_err(|e| match e {
            axum::extract::rejection::JsonRejection::JsonDataError(_) => ApiError::bad_request(e.body_text()),
            other => rejected(other.status(), other.body_text()),
        })
    }
}

impl<S: Send + Sync> axum::extract::FromRequest<S> for RawBody {
    type Rejection = ApiError;

    async fn from_request(req: axum::extract::Request, st: &S) -> Result<Self, ApiError> {
        axum::body::Bytes::from_request(req, st).await.map(RawBody).map_err(|e| rejected(e.status(), e.body_text()))
    }
}

impl<T: serde::de::DeserializeOwned, S: Send + Sync> axum::extract::FromRequestParts<S> for Params<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut axum::http::request::Parts, st: &S) -> Result<Self, ApiError> {
        axum::extract::Query::<T>::from_request_parts(parts, st)
            .await
            .map(|q| Params(q.0))
            .map_err(|e| rejected(e.status(), e.body_text()))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Json(json!({ "error": self.code, "message": self.message }));
        // Every 503 is temporary: say when to come back (clients and load balancers honour it).
        if self.status == StatusCode::SERVICE_UNAVAILABLE {
            return (self.status, [(axum::http::header::RETRY_AFTER, "5")], body).into_response();
        }
        (self.status, body).into_response()
    }
}
