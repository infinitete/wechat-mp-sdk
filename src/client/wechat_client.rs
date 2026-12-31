//! WeChat HTTP Client
//!
//! Provides HTTP client wrapper for WeChat API calls.

use reqwest::{redirect::Policy, Client, Url};
use serde::de::DeserializeOwned;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tower::Service;

use crate::error::{HttpError, WechatError};
use crate::types::{AppId, AppSecret};
use crate::utils::{append_access_token_to_path, redact_url_str};

pub(crate) const DEFAULT_BASE_URL: &str = "https://api.weixin.qq.com";
pub(crate) const DEFAULT_TIMEOUT_SECS: u64 = 30;
pub(crate) const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;

fn is_loopback_host(host: &str) -> bool {
    let unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || unbracketed
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

/// Validate the configured API base URL.
///
/// Credentials are sent in query/body, so plaintext HTTP is rejected except
/// for loopback addresses used by local tests and mock servers.
pub(crate) fn validate_base_url(base_url: &str) -> Result<(), WechatError> {
    let parsed = Url::parse(base_url)
        .map_err(|e| WechatError::Config(format!("invalid base_url: {}", e)))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| WechatError::Config("base_url must include a host".to_string()))?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(WechatError::Config(
            "base_url must not contain credentials".to_string(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(WechatError::Config(
            "base_url must not contain query or fragment".to_string(),
        ));
    }

    match parsed.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_host(host) => Ok(()),
        "http" => Err(WechatError::Config(
            "base_url must use https:// (http:// is only allowed for localhost)".to_string(),
        )),
        scheme => Err(WechatError::Config(format!(
            "base_url must use https://, got scheme: {}",
            scheme
        ))),
    }
}

const MAX_REDIRECTS: usize = 10;

fn is_within_redirect_limit(previous_count: usize) -> bool {
    previous_count <= MAX_REDIRECTS
}

fn is_same_origin(previous: &Url, next: &Url) -> bool {
    previous.scheme() == next.scheme()
        && previous.host_str() == next.host_str()
        && previous.port_or_known_default() == next.port_or_known_default()
}

fn safe_redirect_policy() -> Policy {
    Policy::custom(|attempt| {
        if !is_within_redirect_limit(attempt.previous().len()) {
            return attempt.error("too many redirects");
        }
        let Some(previous) = attempt.previous().last() else {
            return attempt.error("missing redirect origin");
        };
        if !is_same_origin(previous, attempt.url()) {
            return attempt.error("refusing cross-origin or downgrade redirect");
        }
        attempt.follow()
    })
}

type MiddlewareFuture =
    Pin<Box<dyn Future<Output = Result<reqwest::Response, reqwest::Error>> + Send>>;
type MiddlewareExecutor = Arc<dyn Fn(reqwest::Request) -> MiddlewareFuture + Send + Sync>;

/// WeChat API Client
///
/// Reusable HTTP client for calling WeChat APIs.
/// Built with reqwest for async HTTP requests.
#[derive(Clone)]
pub struct WechatClient {
    http: Client,
    appid: AppId,
    secret: AppSecret,
    base_url: String,
    middleware_executor: Option<MiddlewareExecutor>,
}

impl std::fmt::Debug for WechatClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WechatClient")
            .field("appid", &self.appid)
            .field("base_url", &redact_url_str(&self.base_url))
            .field(
                "middleware_executor",
                &self.middleware_executor.as_ref().map(|_| ".."),
            )
            .finish_non_exhaustive()
    }
}

impl WechatClient {
    /// Create a new client builder
    pub fn builder() -> WechatClientBuilder {
        WechatClientBuilder::default()
    }

    /// Get the appid
    pub fn appid(&self) -> &str {
        self.appid.as_str()
    }

    /// Get the app secret
    pub(crate) fn secret(&self) -> &str {
        self.secret.as_str()
    }

    /// Get the base URL
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(crate) fn append_access_token(path: &str, access_token: &str) -> String {
        append_access_token_to_path(path, access_token)
    }

    /// Returns the underlying [`reqwest::Client`] for raw HTTP requests.
    ///
    /// Note: requests made through this client bypass the middleware pipeline.
    /// Use [`get`](Self::get) or [`post`](Self::post) for middleware-aware requests.
    pub fn http(&self) -> &Client {
        &self.http
    }

    pub(crate) fn with_middleware_executor(mut self, executor: MiddlewareExecutor) -> Self {
        self.middleware_executor = Some(executor);
        self
    }

    pub(crate) async fn send_request(
        &self,
        request: reqwest::Request,
    ) -> Result<reqwest::Response, reqwest::Error> {
        if let Some(executor) = &self.middleware_executor {
            (executor)(request).await
        } else {
            self.http.execute(request).await
        }
    }

    async fn execute<T: DeserializeOwned>(
        &self,
        request: reqwest::Request,
    ) -> Result<T, WechatError> {
        let response = self.send_request(request).await?;

        if let Err(e) = response.error_for_status_ref() {
            return Err(e.into());
        }

        let value: serde_json::Value = response.json().await?;

        if let Some(errcode) = value.get("errcode").and_then(|v| v.as_i64()) {
            if errcode != 0 {
                let errmsg = value
                    .get("errmsg")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown error");
                return Err(WechatError::Api {
                    code: errcode.try_into().unwrap_or(i32::MAX),
                    message: errmsg.to_string(),
                });
            }
        }

        serde_json::from_value(value)
            .map_err(|e| WechatError::Http(HttpError::Decode(e.to_string())))
    }

    /// Make a GET request to WeChat API
    ///
    /// # Arguments
    /// * `path` - API endpoint path (e.g., "/cgi-bin/token")
    /// * `query` - Query parameters as key-value pairs
    ///
    /// # Returns
    /// Deserialized response of type T
    ///
    /// # Errors
    /// - Returns `WechatError::Http` for non-2xx HTTP status codes or decode failures
    /// - Returns `WechatError::Api` when WeChat API returns errcode != 0
    pub async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, WechatError> {
        let url = format!("{}{}", self.base_url, path);
        let request = self.http.get(url).query(query).build()?;
        self.execute(request).await
    }

    /// Make a POST request to WeChat API
    ///
    /// # Arguments
    /// * `path` - API endpoint path (e.g., "/wxa/getwxadevinfo")
    /// * `body` - Request body to serialize as JSON
    ///
    /// # Returns
    /// Deserialized response of type T
    ///
    /// # Errors
    /// - Returns `WechatError::Http` for non-2xx HTTP status codes or decode failures
    /// - Returns `WechatError::Api` when WeChat API returns errcode != 0
    pub async fn post<T: DeserializeOwned, B: serde::Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, WechatError> {
        let url = format!("{}{}", self.base_url, path);
        let request = self.http.post(url).json(body).build()?;
        self.execute(request).await
    }
}

impl Service<reqwest::Request> for WechatClient {
    type Response = reqwest::Response;
    type Error = reqwest::Error;
    type Future = MiddlewareFuture;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: reqwest::Request) -> Self::Future {
        let client = self.http.clone();
        Box::pin(async move { client.execute(req).await })
    }
}

/// Builder for WechatClient
///
/// # Example
///
/// ```rust
/// use wechat_mp_sdk::client::WechatClient;
/// use wechat_mp_sdk::types::{AppId, AppSecret};
///
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     let appid = AppId::new("wx1234567890abcdef")?;
///     let secret = AppSecret::new("abc1234567890abcdef")?;
///
///     let client = WechatClient::builder()
///         .appid(appid)
///         .secret(secret)
///         .build()?;
///
///     Ok(())
/// }
/// ```
#[derive(Default)]
pub struct WechatClientBuilder {
    appid: Option<AppId>,
    secret: Option<AppSecret>,
    base_url: Option<String>,
    timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
}

impl std::fmt::Debug for WechatClientBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WechatClientBuilder")
            .field("appid", &self.appid)
            .field("base_url", &self.base_url.as_deref().map(redact_url_str))
            .field("timeout", &self.timeout)
            .field("connect_timeout", &self.connect_timeout)
            .finish_non_exhaustive()
    }
}

impl WechatClientBuilder {
    /// Set the WeChat AppID
    pub fn appid(mut self, appid: AppId) -> Self {
        self.appid = Some(appid);
        self
    }

    /// Set the WeChat AppSecret
    pub fn secret(mut self, secret: AppSecret) -> Self {
        self.secret = Some(secret);
        self
    }

    /// Set the base URL for API calls
    ///
    /// Default: `<https://api.weixin.qq.com>`
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    /// Set the total timeout for requests
    ///
    /// Default: 30 seconds
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Set the connection timeout
    ///
    /// Default: 10 seconds
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    /// Build the WechatClient
    ///
    /// # Errors
    /// Returns an error if appid or secret is not set, or if `base_url` is invalid.
    pub fn build(self) -> Result<WechatClient, WechatError> {
        let appid = self
            .appid
            .ok_or_else(|| WechatError::Config("appid is required".to_string()))?;
        let secret = self
            .secret
            .ok_or_else(|| WechatError::Config("secret is required".to_string()))?;

        let base_url = self
            .base_url
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        validate_base_url(&base_url)?;

        let timeout = self
            .timeout
            .unwrap_or(Duration::from_secs(DEFAULT_TIMEOUT_SECS));
        let connect_timeout = self
            .connect_timeout
            .unwrap_or(Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS));

        let client = Client::builder()
            .timeout(timeout)
            .connect_timeout(connect_timeout)
            .redirect(safe_redirect_policy())
            .referer(false)
            .build()?;

        Ok(WechatClient {
            http: client,
            appid,
            secret,
            base_url,
            middleware_executor: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_builder_default_values() {
        let appid = AppId::new("wx1234567890abcdef").unwrap();
        let secret = AppSecret::new("secret1234567890ab").unwrap();

        let client = WechatClient::builder()
            .appid(appid.clone())
            .secret(secret.clone())
            .build()
            .unwrap();

        assert_eq!(client.appid(), appid.as_str());
        assert_eq!(client.base_url(), DEFAULT_BASE_URL);
    }

    #[test]
    fn test_builder_custom_base_url() {
        let appid = AppId::new("wx1234567890abcdef").unwrap();
        let secret = AppSecret::new("secret1234567890ab").unwrap();

        let client = WechatClient::builder()
            .appid(appid)
            .secret(secret)
            .base_url("https://custom.api.example.com")
            .build()
            .unwrap();

        assert_eq!(client.base_url(), "https://custom.api.example.com");
    }

    #[test]
    fn test_builder_custom_timeouts() {
        let appid = AppId::new("wx1234567890abcdef").unwrap();
        let secret = AppSecret::new("secret1234567890ab").unwrap();

        let client = WechatClient::builder()
            .appid(appid)
            .secret(secret)
            .timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap();

        // Verify client was built successfully with custom timeouts.
        // reqwest::Client doesn't expose timeout getters, so we verify
        // the builder accepted the values and produced a valid client.
        assert_eq!(client.base_url(), DEFAULT_BASE_URL);
        assert_eq!(client.appid(), "wx1234567890abcdef");
    }

    #[test]
    fn test_builder_missing_appid() {
        let secret = AppSecret::new("secret1234567890ab").unwrap();

        let result = WechatClient::builder().secret(secret).build();

        assert!(result.is_err());
    }

    #[test]
    fn test_builder_missing_secret() {
        let appid = AppId::new("wx1234567890abcdef").unwrap();

        let result = WechatClient::builder().appid(appid).build();

        assert!(result.is_err());
    }

    #[test]
    fn test_validate_base_url_allows_https_and_loopback_http() {
        assert!(validate_base_url("https://api.weixin.qq.com").is_ok());
        assert!(validate_base_url("http://localhost:8080").is_ok());
        assert!(validate_base_url("http://127.0.0.1:18234").is_ok());
        assert!(validate_base_url("http://[::1]:8080").is_ok());
    }

    #[test]
    fn test_validate_base_url_rejects_unsafe_urls() {
        for url in [
            "http://api.weixin.qq.com",
            "ftp://api.weixin.qq.com",
            "file:///etc/passwd",
            "https://user:pass@api.weixin.qq.com",
            "https://api.weixin.qq.com?secret=1",
            "https://api.weixin.qq.com/#frag",
            "not-a-url",
        ] {
            assert!(validate_base_url(url).is_err(), "{url} should be rejected");
        }
    }

    #[test]
    fn test_redirect_allowed_only_same_origin() {
        let previous = Url::parse("https://api.weixin.qq.com/cgi-bin/token").unwrap();

        assert!(is_same_origin(
            &previous,
            &Url::parse("https://api.weixin.qq.com/other").unwrap()
        ));
        assert!(is_same_origin(
            &previous,
            &Url::parse("https://api.weixin.qq.com:443/other").unwrap()
        ));
        assert!(!is_same_origin(
            &previous,
            &Url::parse("https://evil.example.com/other").unwrap()
        ));
        assert!(!is_same_origin(
            &previous,
            &Url::parse("http://api.weixin.qq.com/other").unwrap()
        ));
        assert!(!is_same_origin(
            &previous,
            &Url::parse("https://api.weixin.qq.com:8443/other").unwrap()
        ));
    }

    #[test]
    fn test_builder_debug_redacts_base_url_userinfo_and_query() {
        let debug = format!(
            "{:?}",
            WechatClient::builder()
                .base_url("https://user:supersecret@api.weixin.qq.com?secret=query-secret#frag")
        );
        assert!(!debug.contains("supersecret"));
        assert!(!debug.contains("query-secret"));
        assert!(!debug.contains("frag"));
        assert!(debug.contains("api.weixin.qq.com"));

        let debug = format!(
            "{:?}",
            WechatClient::builder().base_url("mailto:user:secret@example.com")
        );
        assert!(!debug.contains("secret"));
        assert!(debug.contains("[invalid-url]"));
    }

    #[test]
    fn test_redirect_limit() {
        assert!(is_within_redirect_limit(MAX_REDIRECTS));
        assert!(!is_within_redirect_limit(MAX_REDIRECTS + 1));
    }
}
