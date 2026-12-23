//! HTTP request routing and cache protocol implementation.

use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use async_compression::tokio::bufread::{GzipEncoder, ZlibEncoder};
use bytes::Bytes;
use futures_core::Stream;
use futures_util::TryStreamExt;
use hyper::body::Incoming;
use hyper::header::{
    ACCEPT_ENCODING, CONNECTION, CONTENT_DISPOSITION, CONTENT_TYPE, ETAG, IF_NONE_MATCH, VARY,
};
use hyper::http::Uri;
use hyper::{Method, Request, Response, StatusCode};
use tokio::io::BufReader;
use tokio_util::io::{ReaderStream, StreamReader};
use tracing::{Instrument as _, debug, warn};

use rbcs_api::{ByteStream, CacheError, CacheValueMetadata};

use crate::body::{ResponseBody, full_body, incoming_body, stream_body};
use crate::state::{ConnectionInfo, HttpError, ServerState};

/// Handles one HTTP request and always yields a response.
pub async fn handle(
    state: Arc<ServerState>,
    request: Request<Incoming>,
    connection: &ConnectionInfo,
) -> Response<ResponseBody> {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let span = tracing::info_span!(
        "http.request",
        "http.request.method" = %method,
        "url.path" = %uri.path(),
        "client.address" = %connection.peer.ip(),
    );
    match route(&state, request, connection).instrument(span).await {
        Ok(response) => response,
        Err(error) => {
            debug!(
                method = %method,
                uri = %uri,
                status = error.status.as_u16(),
                "request failed: {}",
                error.message
            );
            error_response(&error)
        }
    }
}

fn error_response(error: &HttpError) -> Response<ResponseBody> {
    let mut builder = Response::builder()
        .status(error.status)
        .header(hyper::header::CONTENT_LENGTH, "0");
    if error.close {
        builder = builder.header(CONNECTION, "close");
    }
    if let Some(retry_after) = error.retry_after {
        let seconds = retry_after.as_secs();
        if seconds > 0 {
            builder = builder.header(hyper::header::RETRY_AFTER, seconds.to_string());
        }
    }
    if error.status == StatusCode::METHOD_NOT_ALLOWED {
        builder = builder.header(hyper::header::ALLOW, "GET, HEAD, PUT");
    }
    builder
        .body(full_body(Bytes::new()))
        .expect("static response is valid")
}

/// The methods the server handles; any other is answered with `405` before
/// authentication is considered.
fn is_supported_method(method: &Method) -> bool {
    matches!(method, &Method::GET | &Method::HEAD | &Method::PUT)
}

/// A `GET` or `HEAD` with an empty key is the health check.
fn is_health_check(method: &Method, key: &Result<String, HttpError>) -> bool {
    matches!(method, &Method::GET | &Method::HEAD) && matches!(key, Ok(key) if key.is_empty())
}

async fn route(
    state: &Arc<ServerState>,
    request: Request<Incoming>,
    connection: &ConnectionInfo,
) -> Result<Response<ResponseBody>, HttpError> {
    if !is_supported_method(request.method()) {
        warn!(method = %request.method(), "request with unsupported method");
        return Err(HttpError::method_not_allowed());
    }
    let key = extract_key(state, request.uri());
    let health_check = is_health_check(request.method(), &key);
    let auth_context = match &state.authenticator {
        Some(authenticator) => Some(
            authenticator
                .authenticate(&state.rbac, request.headers(), connection)
                .inspect_err(|error| {
                    debug!("authentication failed: {}", error.message);
                })?,
        ),
        None => None,
    };
    // Throttling runs before authorization so requests for forbidden
    // locations still consume quota.
    match state
        .throttling
        .check(auth_context.as_ref(), connection.peer.ip())
    {
        crate::throttling::ThrottleDecision::Allow => {}
        crate::throttling::ThrottleDecision::Delay(wait) => {
            debug!(
                "delaying request for {} ms to respect quota",
                wait.as_millis()
            );
            tokio::time::sleep(wait).await;
        }
        crate::throttling::ThrottleDecision::Reject(wait) => {
            debug!("rejecting request: quota exceeded");
            return Err(HttpError::too_many_requests(wait));
        }
    }
    if let Some(context) = &auth_context {
        let allowed = if health_check {
            crate::auth::authorize_health_check(&context.roles)
        } else {
            let path_allowed = match &key {
                Ok(key) if !key.is_empty() => {
                    crate::auth::authorize_path(&state.rbac, context, key)
                }
                _ => true,
            };
            crate::auth::authorize(&context.roles, request.method()) && path_allowed
        };
        if allowed {
            debug!(
                user = %context.label,
                method = %request.method(),
                health_check,
                "authorized request"
            );
        } else {
            debug!(
                user = %context.label,
                method = %request.method(),
                health_check,
                "forbidden request"
            );
            return Err(HttpError::forbidden(format!(
                "{} is not allowed to perform {} requests",
                context.label,
                request.method()
            )));
        }
    }
    if health_check {
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .body(full_body(Bytes::new()))
            .expect("static response is valid"));
    }
    match request.method() {
        &Method::GET => get(state, request).await,
        // HEAD answers with the headers a GET would send; dropping the stream
        // keeps the backend from reading any value bytes.
        &Method::HEAD => get(state, request)
            .await
            .map(|response| response.map(|_| full_body(Bytes::new()))),
        &Method::PUT => put(state, request).await,
        other => {
            warn!(method = %other, "request with unsupported method");
            Err(HttpError::method_not_allowed())
        }
    }
}

async fn get(
    state: &Arc<ServerState>,
    request: Request<Incoming>,
) -> Result<Response<ResponseBody>, HttpError> {
    let key = extract_key(state, request.uri())?;
    let encoding = preferred_encoding(request.headers());
    match state.backend.get(&key).await {
        Ok(Some(value)) => {
            debug!(key = %key, "cache hit");
            // A negotiated transfer encoding changes the bytes sent, so the
            // ETag of such responses is weak (RFC 9110 §8.8.1).
            let etag = value.metadata.etag.as_deref().map(|etag| {
                if encoding.is_some() {
                    format!("W/\"{etag}\"")
                } else {
                    format!("\"{etag}\"")
                }
            });
            if let Some(etag) = &etag
                && matches_if_none_match(request.headers(), etag)
            {
                debug!(key = %key, "value not modified");
                return Ok(not_modified(etag));
            }
            let mut builder = Response::builder().status(StatusCode::OK).header(
                CONTENT_TYPE,
                value
                    .metadata
                    .mime_type
                    .as_deref()
                    .unwrap_or("application/octet-stream"),
            );
            if let Some(etag) = etag {
                builder = builder.header(ETAG, etag);
            }
            if let Some(disposition) = &value.metadata.content_disposition {
                builder = builder.header(CONTENT_DISPOSITION, disposition);
            }
            let body = match encoding {
                Some(encoding) => {
                    builder = builder
                        .header(VARY, "accept-encoding")
                        .header(hyper::header::CONTENT_ENCODING, encoding.name());
                    compress_stream(value.body, encoding)
                }
                None => value.body,
            };
            Ok(builder
                .body(stream_body(body))
                .expect("response headers are valid"))
        }
        Ok(None) => {
            debug!(key = %key, "cache miss");
            Err(HttpError::not_found())
        }
        Err(error) if error.is_content_too_large() => Err(HttpError::too_large()),
        Err(error) => {
            warn!(key = %key, "failed to read from cache: {error}");
            Err(HttpError::unavailable("cache backend failure"))
        }
    }
}

/// Tells whether `If-None-Match` matches `etag` with the weak comparison of
/// RFC 9110 §13.1.2, which ignores the `W/` prefix on either side.
fn matches_if_none_match(headers: &hyper::HeaderMap, etag: &str) -> bool {
    let Some(field) = headers
        .get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let opaque = etag.strip_prefix("W/").unwrap_or(etag);
    field.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == opaque
    })
}

/// Builds the `304` response for a value the client already holds.
fn not_modified(etag: &str) -> Response<ResponseBody> {
    Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(ETAG, etag)
        .body(full_body(Bytes::new()))
        .expect("static response is valid")
}

async fn put(
    state: &Arc<ServerState>,
    request: Request<Incoming>,
) -> Result<Response<ResponseBody>, HttpError> {
    let key = extract_key(state, request.uri())?;
    if key.is_empty() {
        return Err(HttpError::not_found());
    }
    let metadata = CacheValueMetadata::new(
        header_string(request.headers(), CONTENT_DISPOSITION),
        header_string(request.headers(), CONTENT_TYPE),
    );
    let body = incoming_body(request.into_body());
    let body = limit_body(body, state.config.connection.max_request_size.bytes());
    match state.backend.put(&key, metadata, body).await {
        Ok(()) => {
            debug!(key = %key, "value stored");
            Ok(Response::builder()
                .status(StatusCode::CREATED)
                .header(CONTENT_TYPE, "text/plain")
                .body(full_body(Bytes::from(key)))
                .expect("response headers are valid"))
        }
        Err(error) if error.is_content_too_large() => {
            debug!(key = %key, "request body too large");
            Err(HttpError::too_large())
        }
        Err(error) => {
            warn!(key = %key, "failed to store value: {error}");
            Err(HttpError::unavailable("cache backend failure"))
        }
    }
}

fn header_string(headers: &hyper::HeaderMap, name: hyper::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Gzip,
    Deflate,
}

impl Encoding {
    fn name(self) -> &'static str {
        match self {
            Encoding::Gzip => "gzip",
            Encoding::Deflate => "deflate",
        }
    }
}

/// Negotiates the response content encoding from `Accept-Encoding`.
fn preferred_encoding(headers: &hyper::HeaderMap) -> Option<Encoding> {
    let header = headers.get(ACCEPT_ENCODING)?;
    let header = header.to_str().ok()?;
    let mut gzip = false;
    let mut deflate = false;
    for token in header.split(',') {
        let name = token.split(';').next().unwrap_or("").trim();
        match name.to_ascii_lowercase().as_str() {
            "gzip" => gzip = true,
            "deflate" => deflate = true,
            _ => {}
        }
    }
    if gzip {
        Some(Encoding::Gzip)
    } else if deflate {
        Some(Encoding::Deflate)
    } else {
        None
    }
}

/// Compresses a byte stream with the negotiated encoding.
fn compress_stream(stream: ByteStream, encoding: Encoding) -> ByteStream {
    let reader = BufReader::new(StreamReader::new(stream));
    match encoding {
        Encoding::Gzip => Box::pin(
            ReaderStream::with_capacity(GzipEncoder::new(reader), 64 * 1024).map_ok(Bytes::from),
        ),
        Encoding::Deflate => Box::pin(
            ReaderStream::with_capacity(ZlibEncoder::new(reader), 64 * 1024).map_ok(Bytes::from),
        ),
    }
}

/// Extracts the cache key from the request URI, rejecting paths outside the
/// configured prefix.
fn extract_key(state: &ServerState, uri: &Uri) -> Result<String, HttpError> {
    let raw = uri
        .path_and_query()
        .map(|path_and_query| path_and_query.as_str())
        .unwrap_or("/");
    let normalized = path_clean::clean(Path::new(raw));
    let relative = match &state.prefix {
        Some(prefix) => normalized.strip_prefix(prefix).map_err(|_| {
            HttpError::bad_request(format!(
                "request path '{}' is outside of the configured prefix '{}'",
                uri.path(),
                prefix.display()
            ))
        })?,
        None => normalized.strip_prefix("/").unwrap_or(&normalized),
    };
    Ok(relative.to_string_lossy().replace('\\', "/"))
}

/// A stream wrapper enforcing the maximum request body size.
struct LimitedBody {
    inner: ByteStream,
    limit: u64,
    seen: u64,
    failed: bool,
}

impl Stream for LimitedBody {
    type Item = std::io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(None);
        }
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                this.seen += chunk.len() as u64;
                if this.seen > this.limit {
                    this.failed = true;
                    Poll::Ready(Some(Err(std::io::Error::other(
                        rbcs_api::ContentTooLargeError,
                    ))))
                } else {
                    Poll::Ready(Some(Ok(chunk)))
                }
            }
            other => other,
        }
    }
}

fn limit_body(body: ByteStream, limit: u64) -> ByteStream {
    if limit == 0 {
        return body;
    }
    Box::pin(LimitedBody {
        inner: body,
        limit,
        seen: 0,
        failed: false,
    })
}

/// Maps cache errors to HTTP errors, used by tests and the auth layer.
pub fn cache_error_to_http(error: &CacheError) -> HttpError {
    if error.is_content_too_large() {
        HttpError::too_large()
    } else {
        HttpError::unavailable("cache backend failure")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::Uri;
    use rbcs_common::config::{CacheConfig, InMemoryCacheConfig, ServerConfig};

    async fn state_with_prefix(prefix: Option<&str>) -> ServerState {
        let config = ServerConfig {
            path: prefix.map(str::to_owned),
            bind: Default::default(),
            connection: Default::default(),
            rate_limiter: Default::default(),
            cache: CacheConfig::InMemory(InMemoryCacheConfig {
                max_age: std::time::Duration::from_secs(60),
                digest: None,
                enable_compression: false,
                compression_level: -1,
                max_size: rbcs_common::bytesize::ByteSize(1 << 20),
            }),
            tls: None,
            authentication: Default::default(),
            users: Vec::new(),
            anonymous: None,
            groups: Vec::new(),
        };
        let backend = crate::cache::create_backend(&config.cache).await.unwrap();
        ServerState::new(config, backend)
    }

    fn key(state: &ServerState, uri: &str) -> Result<String, HttpError> {
        extract_key(state, &uri.parse::<Uri>().unwrap())
    }

    #[tokio::test]
    async fn extracts_keys_without_prefix() {
        let state = state_with_prefix(None).await;
        assert_eq!(key(&state, "/").unwrap(), "");
        assert_eq!(key(&state, "/abc").unwrap(), "abc");
        assert_eq!(key(&state, "/a/b/c").unwrap(), "a/b/c");
    }

    #[tokio::test]
    async fn extracts_keys_with_prefix() {
        let state = state_with_prefix(Some("/some/nested/path")).await;
        assert_eq!(key(&state, "/some/nested/path/key").unwrap(), "key");
        assert_eq!(key(&state, "/some/nested/path").unwrap(), "");
        assert!(key(&state, "/some/other/path/key").is_err());
    }

    #[tokio::test]
    async fn normalizes_relative_segments() {
        let state = state_with_prefix(Some("/some/nested/path")).await;
        assert_eq!(
            key(&state, "/some/other/path/../../nested/path/key").unwrap(),
            "key"
        );
        assert!(key(&state, "/some/nested/path/../../../some/other/path/key").is_err());
    }

    #[test]
    fn negotiates_content_encoding() {
        let mut headers = hyper::HeaderMap::new();
        assert_eq!(preferred_encoding(&headers), None);
        headers.insert(ACCEPT_ENCODING, "br;q=1, gzip;q=0.5".parse().unwrap());
        assert_eq!(preferred_encoding(&headers), Some(Encoding::Gzip));
        headers.insert(ACCEPT_ENCODING, "deflate".parse().unwrap());
        assert_eq!(preferred_encoding(&headers), Some(Encoding::Deflate));
        headers.insert(ACCEPT_ENCODING, "identity".parse().unwrap());
        assert_eq!(preferred_encoding(&headers), None);
    }

    #[test]
    fn if_none_match_uses_weak_comparison() {
        let mut headers = hyper::HeaderMap::new();
        assert!(!matches_if_none_match(&headers, "\"abc\""));
        headers.insert(IF_NONE_MATCH, "\"abc\"".parse().unwrap());
        assert!(matches_if_none_match(&headers, "\"abc\""));
        assert!(matches_if_none_match(&headers, "W/\"abc\""));
        headers.insert(IF_NONE_MATCH, "W/\"abc\"".parse().unwrap());
        assert!(matches_if_none_match(&headers, "\"abc\""));
        headers.insert(IF_NONE_MATCH, "\"x\", \"abc\"".parse().unwrap());
        assert!(matches_if_none_match(&headers, "\"abc\""));
        headers.insert(IF_NONE_MATCH, "*".parse().unwrap());
        assert!(matches_if_none_match(&headers, "\"abc\""));
        headers.insert(IF_NONE_MATCH, "\"abcd\"".parse().unwrap());
        assert!(!matches_if_none_match(&headers, "\"abc\""));
    }
}
