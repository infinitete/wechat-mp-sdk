use std::future::Future;
use std::pin::Pin;
use std::time::Instant;

use log::{debug, info};
use reqwest::{Request, Response};
use tower::{Layer, Service};

#[derive(Clone)]
pub struct LoggingMiddleware {
    verbose: bool,
}

impl LoggingMiddleware {
    pub fn new() -> Self {
        Self { verbose: false }
    }

    pub fn verbose(mut self) -> Self {
        self.verbose = true;
        self
    }
}

impl Default for LoggingMiddleware {
    fn default() -> Self {
        Self::new()
    }
}

impl<S> Layer<S> for LoggingMiddleware
where
    S: Service<Request, Response = Response> + Clone + Send + 'static,
    S::Future: Send,
{
    type Service = LoggingMiddlewareService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        LoggingMiddlewareService {
            inner,
            verbose: self.verbose,
        }
    }
}

#[derive(Clone)]
pub struct LoggingMiddlewareService<S> {
    inner: S,
    verbose: bool,
}

impl<S> LoggingMiddlewareService<S> {
    fn log_response(status: u16, duration: std::time::Duration, verbose: bool) {
        if verbose {
            debug!(
                "[WechatMp] <<< {} - {} ({:?})",
                status,
                Self::status_text(status),
                duration
            );
        } else {
            info!("[WechatMp] {} ({:?})", status, duration);
        }
    }

    fn status_text(status: u16) -> &'static str {
        match status {
            200 => "OK",
            201 => "Created",
            204 => "No Content",
            301 => "Moved Permanently",
            307 => "Temporary Redirect",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            408 => "Request Timeout",
            422 => "Unprocessable Entity",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            502 => "Bad Gateway",
            503 => "Service Unavailable",
            504 => "Gateway Timeout",
            _ => "",
        }
    }
}

impl<S, Error> Service<Request> for LoggingMiddlewareService<S>
where
    S: Service<Request, Response = Response, Error = Error> + Send + Clone + 'static,
    S::Future: Send,
    Error: Send + 'static,
{
    type Response = Response;
    type Error = Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request) -> Self::Future {
        let verbose = self.verbose;
        let log_level = if verbose {
            log::Level::Debug
        } else {
            log::Level::Info
        };
        let log_request = log::log_enabled!(log_level);
        let method = log_request.then(|| req.method().clone());
        let safe_url = log_request.then(|| crate::utils::redact_url(req.url()));
        let mut inner = self.inner.clone();

        Box::pin(async move {
            if let (Some(method), Some(safe_url)) = (method, safe_url) {
                if verbose {
                    debug!("[WechatMp] >>> {} {}", method, safe_url);
                } else {
                    info!("[WechatMp] {} {}", method, safe_url);
                }
            }

            let start = Instant::now();
            let response = inner.call(req).await?;
            let duration = start.elapsed();

            Self::log_response(response.status().as_u16(), duration, verbose);

            Ok(response)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::{Mutex, Once, OnceLock};

    use reqwest::Client;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::utils::redact_url_str;

    thread_local! {
        static LOGS_DISABLED: Cell<bool> = const { Cell::new(false) };
    }

    static CAPTURED_LOGS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    static LOGGER_INIT: Once = Once::new();
    static CAPTURE_LOGGER: CaptureLogger = CaptureLogger;

    struct CaptureLogger;

    impl log::Log for CaptureLogger {
        fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
            !LOGS_DISABLED.with(Cell::get)
        }

        fn log(&self, record: &log::Record<'_>) {
            if let Some(logs) = CAPTURED_LOGS.get() {
                if let Ok(mut logs) = logs.lock() {
                    logs.push(format!("{}", record.args()));
                }
            }
        }

        fn flush(&self) {}
    }

    fn init_capture_logger() -> &'static Mutex<Vec<String>> {
        let logs = CAPTURED_LOGS.get_or_init(|| Mutex::new(Vec::new()));
        LOGGER_INIT.call_once(|| {
            log::set_logger(&CAPTURE_LOGGER).expect("capture logger already installed");
            log::set_max_level(log::LevelFilter::Debug);
        });
        logs
    }

    struct DisableLogs;

    impl DisableLogs {
        fn new() -> Self {
            LOGS_DISABLED.with(|disabled| disabled.set(true));
            Self
        }
    }

    impl Drop for DisableLogs {
        fn drop(&mut self) {
            LOGS_DISABLED.with(|disabled| disabled.set(false));
        }
    }

    #[test]
    fn test_redact_url_drops_query_even_when_not_sensitive() {
        let url = "https://api.weixin.qq.com/cgi-bin/token?grant_type=client_credential";
        let redacted = redact_url_str(url);
        assert_eq!(redacted, "https://api.weixin.qq.com/cgi-bin/token");
    }

    #[test]
    fn test_redact_url_with_access_token() {
        let url = "https://api.weixin.qq.com/cgi-bin/token?access_token=abc123&grant_type=client_credential";
        let redacted = redact_url_str(url);
        assert!(!redacted.contains("abc123"));
        assert!(!redacted.contains("access_token"));
        assert_eq!(redacted, "https://api.weixin.qq.com/cgi-bin/token");
    }

    #[test]
    fn test_redact_url_with_secret_and_js_code() {
        let url = "https://api.weixin.qq.com/sns/jscode2session?appid=wx123&secret=mysecret&js_code=code123&grant_type=authorization_code";
        let redacted = redact_url_str(url);
        assert!(!redacted.contains("mysecret"));
        assert!(!redacted.contains("code123"));
        assert!(!redacted.contains("secret"));
        assert!(!redacted.contains("js_code"));
    }

    #[test]
    fn test_redact_url_with_encoded_sensitive_params() {
        let url =
            "https://api.weixin.qq.com/wxa/test?access%5Ftoken=encoded123&js%5Fcode=encoded456";
        let redacted = redact_url_str(url);
        assert!(!redacted.contains("encoded123"));
        assert!(!redacted.contains("encoded456"));
        assert_eq!(redacted, "https://api.weixin.qq.com/wxa/test");
    }

    #[test]
    fn test_redact_url_strips_userinfo_and_fragment() {
        let url = "https://user:pass@api.weixin.qq.com/cgi-bin/token?session_key=key123#frag";
        let redacted = redact_url_str(url);
        assert_eq!(redacted, "https://api.weixin.qq.com/cgi-bin/token");
        for secret in ["user", "pass", "key123", "frag"] {
            assert!(!redacted.contains(secret));
        }
    }

    #[test]
    fn test_status_text() {
        assert_eq!(LoggingMiddlewareService::<()>::status_text(200), "OK");
        assert_eq!(
            LoggingMiddlewareService::<()>::status_text(400),
            "Bad Request"
        );
        assert_eq!(
            LoggingMiddlewareService::<()>::status_text(401),
            "Unauthorized"
        );
        assert_eq!(
            LoggingMiddlewareService::<()>::status_text(500),
            "Internal Server Error"
        );
    }

    #[tokio::test]
    async fn test_logging_middleware_logs_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await.unwrap();

            let response = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let client = Client::builder().build().unwrap();

        let middleware = LoggingMiddleware::new();
        let mut service = middleware.layer(client.clone());

        let url = format!("http://{}/test", addr);
        let req = client.get(&url).build().unwrap();

        let _ = service.call(req).await;

        tokio::select! {
            _ = server => {}
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
        }
    }

    #[tokio::test]
    async fn test_logging_does_not_expose_secrets() {
        let captured = init_capture_logger();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await.unwrap();

            let response = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let client = Client::builder().build().unwrap();

        let middleware = LoggingMiddleware::new().verbose();
        let mut service = middleware.layer(client.clone());

        let url = format!(
            "http://{}/protected-log-marker?access_token=secret123&appsecret=mysecret&js_code=login-code-secret&grant_type=client_credential",
            addr
        );
        let req = client.get(&url).build().unwrap();

        let _ = service.call(req).await;
        let _ = tokio::time::timeout(std::time::Duration::from_millis(500), server).await;

        let logs = captured.lock().unwrap();
        let marker_lines: Vec<&String> = logs
            .iter()
            .filter(|line| line.contains("protected-log-marker"))
            .collect();
        assert!(
            !marker_lines.is_empty(),
            "expected safe path to be logged: {:?}",
            *logs
        );
        for line in marker_lines {
            assert!(!line.contains("secret123"), "leaked access_token: {line}");
            assert!(!line.contains("mysecret"), "leaked appsecret: {line}");
            assert!(
                !line.contains("login-code-secret"),
                "leaked js_code: {line}"
            );
            assert!(!line.contains("access_token"), "leaked query key: {line}");
            assert!(!line.contains("appsecret"), "leaked query key: {line}");
            assert!(!line.contains("js_code"), "leaked query key: {line}");
        }
    }

    #[tokio::test]
    async fn test_logging_skips_url_when_level_disabled() {
        let captured = init_capture_logger();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await.unwrap();

            let response = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let client = Client::builder().build().unwrap();
        let middleware = LoggingMiddleware::new().verbose();
        let mut service = middleware.layer(client.clone());

        let url = format!(
            "http://{}/disabled-log-marker?access_token=disabled-secret",
            addr
        );
        let req = client.get(&url).build().unwrap();

        let future = {
            let _guard = DisableLogs::new();
            service.call(req)
        };
        let _ = future.await;
        let _ = tokio::time::timeout(std::time::Duration::from_millis(500), server).await;

        let logs = captured.lock().unwrap();
        assert!(
            !logs.iter().any(|line| {
                line.contains("disabled-log-marker") || line.contains("disabled-secret")
            }),
            "disabled logging must not emit request URL: {:?}",
            *logs
        );
    }
}
