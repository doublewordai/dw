use crate::error::DwError;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_AI_BASE_URL: &str = "https://api.doubleword.ai";
const DEFAULT_ADMIN_BASE_URL: &str = "https://app.doubleword.ai";
const USER_AGENT: &str = "dw-cli";

/// Which API surface an endpoint targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiSurface {
    /// AI/inference endpoints at api.doubleword.ai (/ai/v1/*)
    Ai,
    /// Admin/management endpoints at app.doubleword.ai (/admin/api/v1/*)
    Admin,
}

/// Supplies a current bearer token immediately before a request is sent.
pub trait TokenProvider: Send + Sync + std::fmt::Debug {
    fn bearer_token<'a>(
        &'a self,
        surface: ApiSurface,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, DwError>> + Send + 'a>>;
}

/// A request bound to a Doubleword API surface.
///
/// Requests can only be executed through [`DwClient`], which applies the
/// appropriate static key or fresh provider token immediately before sending.
#[derive(Debug)]
pub struct DwRequest {
    builder: reqwest::RequestBuilder,
    surface: ApiSurface,
}

impl DwRequest {
    pub fn header<K, V>(self, key: K, value: V) -> Self
    where
        reqwest::header::HeaderName: TryFrom<K>,
        <reqwest::header::HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        reqwest::header::HeaderValue: TryFrom<V>,
        <reqwest::header::HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        Self {
            builder: self.builder.header(key, value),
            surface: self.surface,
        }
    }

    pub fn headers(self, headers: HeaderMap) -> Self {
        Self {
            builder: self.builder.headers(headers),
            surface: self.surface,
        }
    }

    pub fn query<T: serde::Serialize + ?Sized>(self, query: &T) -> Self {
        Self {
            builder: self.builder.query(query),
            surface: self.surface,
        }
    }

    pub fn json<T: serde::Serialize + ?Sized>(self, json: &T) -> Self {
        Self {
            builder: self.builder.json(json),
            surface: self.surface,
        }
    }

    pub fn form<T: serde::Serialize + ?Sized>(self, form: &T) -> Self {
        Self {
            builder: self.builder.form(form),
            surface: self.surface,
        }
    }

    pub fn multipart(self, multipart: reqwest::multipart::Form) -> Self {
        Self {
            builder: self.builder.multipart(multipart),
            surface: self.surface,
        }
    }

    pub fn body<T: Into<reqwest::Body>>(self, body: T) -> Self {
        Self {
            builder: self.builder.body(body),
            surface: self.surface,
        }
    }

    pub fn timeout(self, timeout: Duration) -> Self {
        Self {
            builder: self.builder.timeout(timeout),
            surface: self.surface,
        }
    }

    fn try_clone(&self) -> Option<Self> {
        self.builder.try_clone().map(|builder| Self {
            builder,
            surface: self.surface,
        })
    }
}

/// Configuration for the Doubleword API client.
///
/// Use the builder pattern to construct:
/// ```ignore
/// let config = DwClientConfig::builder()
///     .ai_base_url("https://api.example.com")
///     .inference_key("sk-...")
///     .build();
/// ```
#[derive(Debug, Clone)]
pub struct DwClientConfig {
    pub(crate) ai_base_url: String,
    pub(crate) admin_base_url: String,
    pub(crate) inference_key: Option<String>,
    pub(crate) platform_key: Option<String>,
    pub(crate) token_provider: Option<Arc<dyn TokenProvider>>,
    pub(crate) cli_version: String,
    pub(crate) timeout: Duration,
    pub(crate) connect_timeout: Duration,
    pub(crate) max_retries: u32,
}

impl DwClientConfig {
    /// Create a new builder with sensible defaults.
    pub fn builder() -> DwClientConfigBuilder {
        DwClientConfigBuilder::default()
    }
}

/// Builder for [`DwClientConfig`].
#[derive(Debug, Clone)]
pub struct DwClientConfigBuilder {
    ai_base_url: String,
    admin_base_url: String,
    inference_key: Option<String>,
    platform_key: Option<String>,
    token_provider: Option<Arc<dyn TokenProvider>>,
    cli_version: String,
    timeout: Duration,
    connect_timeout: Duration,
    max_retries: u32,
}

impl Default for DwClientConfigBuilder {
    fn default() -> Self {
        Self {
            ai_base_url: DEFAULT_AI_BASE_URL.to_string(),
            admin_base_url: DEFAULT_ADMIN_BASE_URL.to_string(),
            inference_key: None,
            platform_key: None,
            token_provider: None,
            cli_version: env!("CARGO_PKG_VERSION").to_string(),
            timeout: Duration::from_secs(300),
            connect_timeout: Duration::from_secs(10),
            max_retries: 1,
        }
    }
}

impl DwClientConfigBuilder {
    pub fn ai_base_url(mut self, url: impl Into<String>) -> Self {
        self.ai_base_url = url.into();
        self
    }

    pub fn admin_base_url(mut self, url: impl Into<String>) -> Self {
        self.admin_base_url = url.into();
        self
    }

    pub fn inference_key(mut self, key: impl Into<String>) -> Self {
        self.inference_key = Some(key.into());
        self
    }

    pub fn platform_key(mut self, key: impl Into<String>) -> Self {
        self.platform_key = Some(key.into());
        self
    }

    /// Use a dynamic token source to refresh authentication before each send.
    pub fn token_provider(mut self, provider: Arc<dyn TokenProvider>) -> Self {
        self.token_provider = Some(provider);
        self
    }

    pub fn cli_version(mut self, version: impl Into<String>) -> Self {
        self.cli_version = version.into();
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn max_retries(mut self, retries: u32) -> Self {
        self.max_retries = retries;
        self
    }

    /// Build the configuration.
    pub fn build(self) -> DwClientConfig {
        DwClientConfig {
            ai_base_url: self.ai_base_url,
            admin_base_url: self.admin_base_url,
            inference_key: self.inference_key,
            platform_key: self.platform_key,
            token_provider: self.token_provider,
            cli_version: self.cli_version,
            timeout: self.timeout,
            connect_timeout: self.connect_timeout,
            max_retries: self.max_retries,
        }
    }
}

/// The Doubleword API client.
///
/// Wraps HTTP interactions with both the AI and Admin API surfaces.
/// Each method knows which surface (and therefore which base URL + API key)
/// to use for its endpoint.
#[derive(Debug, Clone)]
pub struct DwClient {
    http: reqwest::Client,
    config: DwClientConfig,
}

impl DwClient {
    /// Create a new client with the given configuration.
    pub fn new(config: DwClientConfig) -> Result<Self, DwError> {
        let mut default_headers = HeaderMap::new();
        default_headers.insert(
            "X-DW-CLI-Version",
            HeaderValue::from_str(&config.cli_version)
                .unwrap_or_else(|_| HeaderValue::from_static("unknown")),
        );

        let http = crate::tls::client_builder()
            .user_agent(format!("{}/{}", USER_AGENT, config.cli_version))
            .default_headers(default_headers)
            .timeout(config.timeout)
            .connect_timeout(config.connect_timeout)
            .build()?;

        Ok(Self { http, config })
    }

    /// Create a client configured with just an inference key (e.g. for agent use).
    pub fn with_inference_key(key: String) -> Result<Self, DwError> {
        Self::new(DwClientConfig::builder().inference_key(key).build())
    }

    /// Get the base URL for a given API surface.
    pub fn base_url(&self, surface: ApiSurface) -> &str {
        match surface {
            ApiSurface::Ai => &self.config.ai_base_url,
            ApiSurface::Admin => &self.config.admin_base_url,
        }
    }

    /// Get the API key for a given surface, or return an error if missing.
    fn api_key(&self, surface: ApiSurface) -> Result<&str, DwError> {
        match surface {
            ApiSurface::Ai => self.config.inference_key.as_deref().ok_or(DwError::MissingKey {
                key_type: "inference".to_string(),
                hint: "Run `dw login` or `dw login --api-key <key>` to authenticate.".to_string(),
            }),
            ApiSurface::Admin => {
                self.config
                    .platform_key
                    .as_deref()
                    .ok_or(DwError::MissingKey {
                        key_type: "platform".to_string(),
                        hint: "This command requires full authentication. Run `dw login` (browser flow) to get a platform key.".to_string(),
                    })
            }
        }
    }

    /// Build a request to the given path on the specified surface.
    fn request(
        &self,
        method: reqwest::Method,
        surface: ApiSurface,
        path: &str,
    ) -> Result<DwRequest, DwError> {
        let url = format!("{}{}", self.base_url(surface), path);
        let builder = self.http.request(method, &url);

        // A dynamic provider takes precedence and supplies the token just before
        // execution. Only static-key clients need a key while building requests.
        if self.config.token_provider.is_some() {
            return Ok(DwRequest { builder, surface });
        }
        let key = self.api_key(surface)?;
        let mut auth_value = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|error| {
            DwError::Config(format!("Invalid API key for Authorization header: {error}"))
        })?;
        auth_value.set_sensitive(true);
        Ok(DwRequest {
            builder: builder.header(AUTHORIZATION, auth_value),
            surface,
        })
    }

    /// Build a GET request to the given path on the specified surface.
    pub fn get(&self, surface: ApiSurface, path: &str) -> Result<DwRequest, DwError> {
        self.request(reqwest::Method::GET, surface, path)
    }

    /// Build a POST request to the given path on the specified surface.
    pub fn post(&self, surface: ApiSurface, path: &str) -> Result<DwRequest, DwError> {
        self.request(reqwest::Method::POST, surface, path)
    }

    /// Build a DELETE request to the given path on the specified surface.
    pub fn delete(&self, surface: ApiSurface, path: &str) -> Result<DwRequest, DwError> {
        self.request(reqwest::Method::DELETE, surface, path)
    }

    /// Build a PATCH request to the given path on the specified surface.
    pub fn patch(&self, surface: ApiSurface, path: &str) -> Result<DwRequest, DwError> {
        self.request(reqwest::Method::PATCH, surface, path)
    }

    /// Build an executable request and replace its authorization with a fresh
    /// provider token.
    async fn apply_fresh_token(&self, request: DwRequest) -> Result<reqwest::Request, DwError> {
        let DwRequest { builder, surface } = request;
        let mut request = builder.build()?;

        if let Some(provider) = self.config.token_provider.as_ref() {
            let fresh_token = provider.bearer_token(surface).await?;
            let mut value =
                HeaderValue::from_str(&format!("Bearer {fresh_token}")).map_err(|error| {
                    DwError::Config(format!(
                        "Token provider returned an invalid bearer token: {error}"
                    ))
                })?;
            value.set_sensitive(true);
            request.headers_mut().insert(AUTHORIZATION, value);
        }
        Ok(request)
    }

    /// Send a request with a fresh provider token, returning the raw response.
    pub async fn send_raw(&self, request: DwRequest) -> Result<reqwest::Response, DwError> {
        let request = self.apply_fresh_token(request).await?;
        self.http.execute(request).await.map_err(Into::into)
    }

    /// Send a request and parse the JSON response, handling errors.
    /// Retries on transient errors (429, 5xx, network) up to `config.max_retries` times.
    pub async fn send<T: serde::de::DeserializeOwned>(
        &self,
        request: DwRequest,
    ) -> Result<T, DwError> {
        let response = self.send_with_retry(request).await?;
        Ok(response.json().await?)
    }

    /// Send a request and parse the JSON response, without retries.
    /// Use this in polling loops that handle their own retry logic.
    /// On 429, determines `Retry-After` by first checking the response headers,
    /// then falling back to the JSON body, and finally defaulting to 30s if no
    /// explicit delay is provided, so callers can honor the suggested wait time.
    pub async fn send_once<T: serde::de::DeserializeOwned>(
        &self,
        request: DwRequest,
    ) -> Result<T, DwError> {
        let response = self.send_raw(request).await?;
        if response.status().is_success() {
            Ok(response.json().await?)
        } else if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let retry_after = Self::extract_retry_after(response).await;
            Err(DwError::RateLimited {
                retry_after: Some(retry_after),
            })
        } else {
            Err(DwError::from_response(response).await)
        }
    }

    /// Send a request and return raw bytes (for file content downloads).
    /// Retries on transient errors (429, 5xx, network) up to `config.max_retries` times.
    pub async fn send_bytes(&self, request: DwRequest) -> Result<bytes::Bytes, DwError> {
        let response = self.send_with_retry(request).await?;
        Ok(response.bytes().await?)
    }

    /// Send a request expecting no response body (204, etc).
    /// Retries on transient errors (429, 5xx, network) up to `config.max_retries` times.
    pub async fn send_empty(&self, request: DwRequest) -> Result<(), DwError> {
        self.send_with_retry(request).await?;
        Ok(())
    }

    /// Capped backoff delay: 2^(attempt+1) seconds, max 60s.
    fn backoff_delay(attempt: u32) -> Duration {
        let secs = 2u64.saturating_pow(attempt + 1).min(60);
        Duration::from_secs(secs)
    }

    /// Extract retry-after delay from a 429 response (header or body).
    /// Always consumes the response body to allow connection reuse.
    pub(crate) async fn extract_retry_after(response: reqwest::Response) -> u64 {
        let header_retry = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());

        if let Some(secs) = header_retry {
            let _ = response.bytes().await;
            secs
        } else {
            let body = response
                .json::<crate::error::ApiErrorBody>()
                .await
                .unwrap_or(crate::error::ApiErrorBody {
                    error: None,
                    message: None,
                    retry_after_seconds: None,
                });
            body.retry_after_seconds.unwrap_or(30)
        }
    }

    /// Send a request, retrying on transient errors (429, 5xx, network).
    ///
    /// Uses `config.max_retries` (default: 1, clamped to max 10). Set to 0 to
    /// disable retries. On 429, extracts retry delay from the `Retry-After`
    /// header (integer seconds only — HTTP-date values are ignored and fall back
    /// to `retry_after_seconds` in the JSON body, or 30s default).
    /// On 5xx/network errors, uses exponential backoff (2s, 4s, 8s... capped at 60s).
    ///
    /// Retries only occur when `try_clone()` succeeds. Streamed/multipart bodies
    /// (e.g. file uploads) cannot be cloned and are never retried. Small JSON
    /// POST bodies can be cloned and may be retried — the server returns 409 on
    /// duplicate resource creation.
    async fn send_with_retry(&self, request: DwRequest) -> Result<reqwest::Response, DwError> {
        let max_retries = self.config.max_retries.min(10);

        // Lazy cloning: keep at most one "next attempt" clone at a time
        let mut current = request;
        let mut attempt: u32 = 0;

        loop {
            // Clone lazily before sending — only if we might need to retry
            let next = if attempt < max_retries {
                current.try_clone()
            } else {
                None
            };

            let response = match self.send_raw(current).await {
                Ok(r) => r,
                Err(e) => {
                    if let Some(retry) = next
                        && e.is_transient()
                    {
                        let delay = Self::backoff_delay(attempt);
                        tracing::warn!(attempt, ?delay, "Network error, retrying: {}", e);
                        tokio::time::sleep(delay).await;
                        current = retry;
                        attempt += 1;
                        continue;
                    }
                    return Err(e);
                }
            };

            if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                let retry_after = Self::extract_retry_after(response).await;
                if let Some(retry) = next {
                    tracing::warn!(attempt, retry_after, "Rate limited (429), retrying");
                    tokio::time::sleep(Duration::from_secs(retry_after)).await;
                    current = retry;
                    attempt += 1;
                    continue;
                }
                return Err(DwError::RateLimited {
                    retry_after: Some(retry_after),
                });
            }

            if response.status().is_server_error()
                && let Some(retry) = next
            {
                let delay = Self::backoff_delay(attempt);
                tracing::warn!(
                    attempt,
                    ?delay,
                    "Server error ({}), retrying",
                    response.status()
                );
                let _ = response.bytes().await;
                tokio::time::sleep(delay).await;
                current = retry;
                attempt += 1;
                continue;
            }

            if response.status().is_success() {
                return Ok(response);
            }
            return Err(DwError::from_response(response).await);
        }
    }

    /// Get the config.
    pub fn config(&self) -> &DwClientConfig {
        &self.config
    }

    /// Check if a platform key is configured.
    pub fn has_platform_key(&self) -> bool {
        self.config.platform_key.is_some() || self.config.token_provider.is_some()
    }

    /// Check if an inference key is configured.
    pub fn has_inference_key(&self) -> bool {
        self.config.inference_key.is_some() || self.config.token_provider.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn synthetic_ml_dsa_87_jwt() -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"ML-DSA-87","typ":"JWT","kid":"pqc-2026"}"#);
        let payload = URL_SAFE_NO_PAD.encode(
            r#"{"sub":"33333333-3333-3333-3333-333333333333","org_id":"11111111-1111-1111-1111-111111111111","scope":"inference batches files models:read profile offline_access","exp":1999999999}"#,
        );
        // FIPS 204 ML-DSA-87 signature is 4,627 bytes (~6,170 base64url chars -> ~6.5 KiB JWT).
        let sig = URL_SAFE_NO_PAD.encode(vec![0xa5u8; 4627]);
        let token = format!("{header}.{payload}.{sig}");
        assert!(
            token.len() > 6400,
            "expected ~6.5 KiB ML-DSA-87 JWT, got {}",
            token.len()
        );
        token
    }

    #[derive(Debug)]
    struct FixedTokenProvider(String);

    impl TokenProvider for FixedTokenProvider {
        fn bearer_token<'a>(
            &'a self,
            _surface: ApiSurface,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, DwError>> + Send + 'a>>
        {
            Box::pin(async move { Ok(self.0.clone()) })
        }
    }

    #[tokio::test]
    async fn sends_large_pqc_ml_dsa_87_bearer_tokens_and_marks_header_sensitive() {
        let server = MockServer::start().await;
        let pqc_jwt = synthetic_ml_dsa_87_jwt();
        let expected_auth = format!("Bearer {pqc_jwt}");

        Mock::given(method("GET"))
            .and(path("/ai/v1/models"))
            .and(header("authorization", expected_auth.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .expect(2)
            .mount(&server)
            .await;

        let static_client = DwClient::new(
            DwClientConfig::builder()
                .ai_base_url(server.uri())
                .inference_key(pqc_jwt.clone())
                .build(),
        )
        .unwrap();
        let req = static_client.get(ApiSurface::Ai, "/ai/v1/models").unwrap();
        assert!(
            !format!("{req:?}").contains(&pqc_jwt),
            "Authorization header must be marked sensitive in Debug output"
        );
        let resp: serde_json::Value = static_client.send(req).await.unwrap();
        assert_eq!(resp["ok"], true);

        let dynamic_client = DwClient::new(
            DwClientConfig::builder()
                .ai_base_url(server.uri())
                .token_provider(Arc::new(FixedTokenProvider(pqc_jwt.clone())))
                .build(),
        )
        .unwrap();
        let built = dynamic_client
            .apply_fresh_token(dynamic_client.get(ApiSurface::Ai, "/ai/v1/models").unwrap())
            .await
            .unwrap();
        assert!(built.headers().get(AUTHORIZATION).unwrap().is_sensitive());
        let resp: serde_json::Value = dynamic_client
            .send(dynamic_client.get(ApiSurface::Ai, "/ai/v1/models").unwrap())
            .await
            .unwrap();
        assert_eq!(resp["ok"], true);
        server.verify().await;
    }
}
