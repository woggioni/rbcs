//! Minimal S3 HTTP/1.1 client covering the object operations needed by the
//! cache. Every request is signed with AWS Signature Version 4.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use reqwest::header::{AUTHORIZATION, CONTENT_LENGTH, HOST};
use reqwest::{Body, Method, Response};
use tokio::io::AsyncRead;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::io::ReaderStream;
use url::Url;

use rbcs_api::CacheError;
use rbcs_common::ConfigError;
use rbcs_common::config::S3CacheConfig;

use crate::sigv4::{EMPTY_SHA256, SigV4Signer, encode_key, format_amz_date};

/// Object metadata header carrying the RFC 3339 expiry timestamp.
pub const EXPIRES_METADATA: &str = "x-amz-meta-expires";

/// Chunk size used when streaming files and responses.
pub use rbcs_common::backend::STREAM_CHUNK_SIZE;

pub struct S3Client {
    http: reqwest::Client,
    origin: String,
    host_header: String,
    path_prefix: String,
    signer: SigV4Signer,
    permits: Arc<Semaphore>,
}

impl S3Client {
    pub fn new(config: &S3CacheConfig) -> Result<Self, ConfigError> {
        if config.bucket.trim().is_empty() {
            return Err(ConfigError::Validation(
                "s3 cache 'bucket' must not be empty".to_string(),
            ));
        }
        if config.region.trim().is_empty() {
            return Err(ConfigError::Validation(
                "s3 cache 'region' must not be empty".to_string(),
            ));
        }
        if config.access_key.trim().is_empty() {
            return Err(ConfigError::Validation(
                "s3 cache 'access-key' must not be empty".to_string(),
            ));
        }
        if config.secret_key.trim().is_empty() {
            return Err(ConfigError::Validation(
                "s3 cache 'secret-key' must not be empty".to_string(),
            ));
        }
        if config.max_connections == 0 {
            return Err(ConfigError::Validation(
                "s3 cache 'max-connections' must be greater than zero".to_string(),
            ));
        }

        // Requests go to the bucket's virtual host on AWS and to
        // `<endpoint>/<bucket>/<object>` on a custom endpoint.
        let (origin, host_header, path_prefix) = match &config.endpoint {
            Some(endpoint) => {
                let parsed = Url::parse(endpoint).map_err(|error| {
                    ConfigError::Validation(format!("invalid s3 endpoint '{endpoint}': {error}"))
                })?;
                if parsed.scheme() != "http" && parsed.scheme() != "https" {
                    return Err(ConfigError::Validation(format!(
                        "s3 endpoint scheme '{}' is not supported, use http or https",
                        parsed.scheme()
                    )));
                }
                let host = parsed.host_str().ok_or_else(|| {
                    ConfigError::Validation(format!("s3 endpoint '{endpoint}' must include a host"))
                })?;
                let host_header = match parsed.port() {
                    Some(port) => format!("{host}:{port}"),
                    None => host.to_string(),
                };
                let origin = format!("{}://{host_header}", parsed.scheme());
                let path_prefix =
                    format!("{}/{}", parsed.path().trim_end_matches('/'), config.bucket);
                (origin, host_header, path_prefix)
            }
            None => {
                let host_header = format!("{}.s3.{}.amazonaws.com", config.bucket, config.region);
                let origin = format!("https://{host_header}");
                (origin, host_header, String::new())
            }
        };

        let http = reqwest::Client::builder()
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .no_deflate()
            .pool_max_idle_per_host(config.max_connections)
            .connect_timeout(config.connection_timeout)
            .tcp_keepalive(Some(Duration::from_secs(60)))
            .build()
            .map_err(|error| {
                ConfigError::Validation(format!("failed to initialize S3 HTTP client: {error}"))
            })?;

        Ok(Self {
            http,
            origin,
            host_header,
            path_prefix,
            signer: SigV4Signer::new(
                config.access_key.clone(),
                config.secret_key.clone(),
                config.region.clone(),
            ),
            permits: Arc::new(Semaphore::new(config.max_connections)),
        })
    }

    async fn acquire_permit(&self) -> Result<OwnedSemaphorePermit, CacheError> {
        self.permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| CacheError::backend("S3 connection pool closed"))
    }

    fn build_request(
        &self,
        method: Method,
        object_key: &str,
        payload_hash: &str,
        extra_headers: &[(&str, &str)],
    ) -> Result<reqwest::RequestBuilder, CacheError> {
        let raw_path = format!("{}/{}", self.path_prefix, encode_key(object_key));
        let url = Url::parse(&format!("{}{raw_path}", self.origin))
            .map_err(|error| CacheError::backend(format!("invalid S3 request URL: {error}")))?;
        let amz_date = format_amz_date(SystemTime::now());
        let mut signed_headers = BTreeMap::from([
            ("host".to_string(), self.host_header.clone()),
            ("x-amz-date".to_string(), amz_date),
            ("x-amz-content-sha256".to_string(), payload_hash.to_string()),
        ]);
        for (name, value) in extra_headers {
            signed_headers.insert(name.to_ascii_lowercase(), (*value).to_string());
        }
        // Sign `url.path()` so the canonical path always matches what reqwest sends on the wire.
        let authorization =
            self.signer
                .authorization_header(method.as_str(), url.path(), &signed_headers);

        let mut builder = self.http.request(method, url);
        for (name, value) in &signed_headers {
            if name == "host" {
                builder = builder.header(HOST, value);
            } else {
                builder = builder.header(name.as_str(), value.as_str());
            }
        }
        Ok(builder.header(AUTHORIZATION, authorization))
    }

    /// Sends a prepared request. Transport failures are reported with the full
    /// cause chain and an explicit note that S3 returned no HTTP response.
    async fn send(
        request: reqwest::RequestBuilder,
        operation: &str,
        object_key: &str,
    ) -> Result<Response, CacheError> {
        request.send().await.map_err(|error| {
            CacheError::backend(format!(
                "S3 {operation} of object '{object_key}' failed without an HTTP response: {}",
                error_chain(&error)
            ))
        })
    }

    /// Sends a signed `GET` request, returning the response along with the
    /// semaphore permit that must stay held while reading the response stream.
    pub async fn get(
        &self,
        object_key: &str,
    ) -> Result<(Response, OwnedSemaphorePermit), CacheError> {
        let permit = self.acquire_permit().await?;
        let request = self.build_request(Method::GET, object_key, EMPTY_SHA256, &[])?;
        let response = Self::send(request, "GET", object_key).await?;
        Ok((response, permit))
    }

    /// Streams `reader` to S3 with a signed `PUT` request.
    pub async fn put<R: AsyncRead + Unpin + Send + 'static>(
        &self,
        object_key: &str,
        reader: R,
        content_length: u64,
        payload_hash: &str,
        expires: &str,
    ) -> Result<(Response, OwnedSemaphorePermit), CacheError> {
        let permit = self.acquire_permit().await?;
        let body = Body::wrap_stream(ReaderStream::with_capacity(reader, STREAM_CHUNK_SIZE));
        let request = self
            .build_request(
                Method::PUT,
                object_key,
                payload_hash,
                &[(EXPIRES_METADATA, expires)],
            )?
            .header(CONTENT_LENGTH, content_length)
            .body(body);
        let response = Self::send(request, "PUT", object_key).await?;
        Ok((response, permit))
    }

    /// Sends a signed `DELETE` request.
    pub async fn delete(
        &self,
        object_key: &str,
    ) -> Result<(Response, OwnedSemaphorePermit), CacheError> {
        let permit = self.acquire_permit().await?;
        let request = self.build_request(Method::DELETE, object_key, EMPTY_SHA256, &[])?;
        let response = Self::send(request, "DELETE", object_key).await?;
        Ok((response, permit))
    }
}

/// Formats `error` plus every cause linked through `source()`, since reqwest's
/// own `Display` hides the underlying reason (connection refused, timeouts...).
pub(crate) fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}
