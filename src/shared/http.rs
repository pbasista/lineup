//! HTTP request validation and admission policy for both controller servers.
use super::Instant;
use axum::{
    Json,
    http::{HeaderMap, HeaderName, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::json;

pub(super) type HttpResult<T> = Result<T, ApiError>;

pub(super) struct ApiError(pub(super) StatusCode, pub(super) String);

impl ApiError {
    pub(super) fn new(code: StatusCode, message: impl Into<String>) -> Self {
        Self(code, message.into())
    }
    pub(super) fn bad(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
    pub(super) fn busy() -> Self {
        Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests; try again shortly",
        )
    }
    pub(super) fn unavailable() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "The playback controller is unavailable",
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

pub(super) struct Budget {
    pub(super) tokens: f64,
    pub(super) updated: Instant,
}

impl Budget {
    pub(super) const BURST: f64 = 24.0;

    pub(super) fn take(&mut self, now: Instant) -> HttpResult<()> {
        self.tokens =
            (self.tokens + 12.0 * now.duration_since(self.updated).as_secs_f64()).min(Self::BURST);
        self.updated = now;
        if self.tokens < 1.0 {
            return Err(ApiError::busy());
        }
        self.tokens -= 1.0;
        Ok(())
    }
}

pub(super) fn single_header(headers: &HeaderMap, name: HeaderName) -> HttpResult<Option<&str>> {
    let all = headers.get_all(name);
    let mut values = all.into_iter();
    match (values.next(), values.next()) {
        (None, _) => Ok(None),
        (Some(value), None) => value
            .to_str()
            .map(Some)
            .map_err(|_| ApiError::bad("Invalid HTTP header")),
        _ => Err(ApiError::bad("Duplicate HTTP header")),
    }
}

pub(super) fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(super) fn check_key(key: &str) -> HttpResult<()> {
    if !valid_key(key) {
        return Err(ApiError::bad("Invalid entry or playlist key"));
    }
    Ok(())
}
