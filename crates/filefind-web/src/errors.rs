//! Typed HTTP API errors and JSON-backed request extractors.
//!
//! [`ApiError`] is the single error type returned by `filefind-web` handlers and extractors.
//! Every error renders as a JSON object with a human-readable `error` message
//! and a short machine-readable `code` label.

use std::fmt;

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{FromRequest, FromRequestParts, Query, Request};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde::de::DeserializeOwned;

/// JSON body extractor that converts Axum [`JsonRejection`] failures into [`ApiError`].
#[derive(Debug, Clone, Copy, Default)]
pub struct JsonBody<T>(pub T);

/// URL query extractor that converts Axum [`QueryRejection`] failures into [`ApiError`].
#[derive(Debug, Clone, Copy, Default)]
pub struct QueryParams<T>(pub T);

/// JSON response body serialized for every failing API request.
#[derive(Debug, Clone, Serialize)]
struct ErrorResponseBody {
    /// Human-readable error message displayed by clients and the web UI.
    error: String,
    /// Short machine-readable error label such as `Not Found` or `JsonSyntaxError`.
    code: &'static str,
}

/// Typed error returned by `filefind-web` route handlers and extractors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// Request parameters or domain validation failed (`400 Bad Request`).
    BadRequest(String),
    /// Request failed authority, CSRF, origin, or read-only policy checks (`403 Forbidden`).
    Forbidden(String),
    /// Requested path or resource does not exist (`404 Not Found`).
    NotFound(String),
    /// HTTP method is not supported for the matched route (`405 Method Not Allowed`).
    MethodNotAllowed,
    /// JSON request body extraction failed.
    JsonRejection {
        /// Status code selected by Axum for this rejection.
        status: StatusCode,
        /// Short rejection kind such as `JsonSyntaxError` or `MissingJsonContentType`.
        code: &'static str,
        /// Human-readable rejection details.
        message: String,
    },
    /// Query string deserialization failed.
    QueryRejection {
        /// Status code selected by Axum for this rejection.
        status: StatusCode,
        /// Human-readable rejection details.
        message: String,
    },
    /// Unexpected internal server failure (`500 Internal Server Error`).
    Internal(String),
}

impl<S, T> FromRequest<S> for JsonBody<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        Json::<T>::from_request(request, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(ApiError::from)
    }
}

impl<S, T> FromRequestParts<S> for QueryParams<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Query::<T>::from_request_parts(parts, state)
            .await
            .map(|Query(value)| Self(value))
            .map_err(ApiError::from)
    }
}

impl ApiError {
    /// Return the HTTP status code associated with this error.
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            Self::JsonRejection { status, .. } | Self::QueryRejection { status, .. } => *status,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Return the short machine-readable error code emitted in the JSON `code` field.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::JsonRejection { code, .. } => code,
            Self::QueryRejection { .. } => "QueryRejection",
            _ => self.status().canonical_reason().unwrap_or("Error"),
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MethodNotAllowed => formatter.write_str("HTTP method is not supported for this path"),
            Self::BadRequest(message)
            | Self::Forbidden(message)
            | Self::NotFound(message)
            | Self::Internal(message)
            | Self::JsonRejection { message, .. }
            | Self::QueryRejection { message, .. } => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ApiError {}

impl From<JsonRejection> for ApiError {
    fn from(rejection: JsonRejection) -> Self {
        let code = match &rejection {
            JsonRejection::JsonDataError(_) => "JsonDataError",
            JsonRejection::JsonSyntaxError(_) => "JsonSyntaxError",
            JsonRejection::MissingJsonContentType(_) => "MissingJsonContentType",
            JsonRejection::BytesRejection(_) => "BytesRejection",
            _ => "UnknownJsonRejection",
        };
        Self::JsonRejection {
            status: rejection.status(),
            code,
            message: rejection.body_text(),
        }
    }
}

impl From<QueryRejection> for ApiError {
    fn from(rejection: QueryRejection) -> Self {
        Self::QueryRejection {
            status: rejection.status(),
            message: rejection.body_text(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status();
        let code = self.code();
        let error = match &self {
            Self::Internal(detail) => {
                tracing::error!(error = %detail, "filefind-web internal server error");
                "An internal server error occurred.".to_string()
            }
            _ => self.to_string(),
        };
        (status, Json(ErrorResponseBody { error, code })).into_response()
    }
}

#[cfg(test)]
mod test_api_error {
    use axum::body::Body;
    use axum::http::header;
    use http_body_util::BodyExt;
    use serde::Deserialize;
    use serde_json::Value;

    use super::*;

    #[derive(Debug, Deserialize)]
    struct SamplePayload {
        #[expect(dead_code, reason = "field exists solely to exercise JSON deserialization errors")]
        name: String,
    }

    #[derive(Debug, Deserialize)]
    struct SampleQuery {
        #[expect(dead_code, reason = "field exists solely to exercise query deserialization errors")]
        limit: usize,
    }

    async fn response_json(response: Response) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn api_error_variants_map_status_code_and_redact_internal_details() {
        for (error, expected_status, expected_code, expected_message) in [
            (
                ApiError::BadRequest("invalid filter".to_string()),
                StatusCode::BAD_REQUEST,
                "Bad Request",
                "invalid filter",
            ),
            (
                ApiError::Forbidden("missing csrf".to_string()),
                StatusCode::FORBIDDEN,
                "Forbidden",
                "missing csrf",
            ),
            (
                ApiError::NotFound("Path does not exist".to_string()),
                StatusCode::NOT_FOUND,
                "Not Found",
                "Path does not exist",
            ),
            (
                ApiError::MethodNotAllowed,
                StatusCode::METHOD_NOT_ALLOWED,
                "Method Not Allowed",
                "HTTP method is not supported for this path",
            ),
            (
                ApiError::Internal("secret database detail".to_string()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
                "An internal server error occurred.",
            ),
        ] {
            let response = error.into_response();
            assert_eq!(response.status(), expected_status);
            let body = response_json(response).await;
            assert_eq!(body["code"], expected_code);
            assert_eq!(body["error"], expected_message);
            assert!(!body.to_string().contains("secret database detail"));
        }
    }

    #[tokio::test]
    async fn json_body_extractor_maps_syntax_data_and_content_type_rejections() {
        let syntax_req = Request::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"name":"broken",}"#))
            .unwrap();
        let syntax_err = JsonBody::<SamplePayload>::from_request(syntax_req, &())
            .await
            .unwrap_err();
        let syntax_resp = syntax_err.into_response();
        assert_eq!(syntax_resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(response_json(syntax_resp).await["code"], "JsonSyntaxError");

        let data_req = Request::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"wrong":123}"#))
            .unwrap();
        let data_err = JsonBody::<SamplePayload>::from_request(data_req, &())
            .await
            .unwrap_err();
        let data_resp = data_err.into_response();
        assert_eq!(data_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(response_json(data_resp).await["code"], "JsonDataError");

        let missing_ct_req = Request::builder().body(Body::from(r#"{"name":"ok"}"#)).unwrap();
        let missing_ct_err = JsonBody::<SamplePayload>::from_request(missing_ct_req, &())
            .await
            .unwrap_err();
        let missing_ct_resp = missing_ct_err.into_response();
        assert_eq!(missing_ct_resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(response_json(missing_ct_resp).await["code"], "MissingJsonContentType");
    }

    #[tokio::test]
    async fn query_params_extractor_maps_invalid_query_to_bad_request_json() {
        let request = Request::builder()
            .uri("/api/search?limit=abc")
            .body(Body::empty())
            .unwrap();
        let (mut parts, _body) = request.into_parts();
        let error = QueryParams::<SampleQuery>::from_request_parts(&mut parts, &())
            .await
            .unwrap_err();
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(response_json(response).await["code"], "QueryRejection");
    }
}
