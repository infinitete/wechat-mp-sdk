//! Security hardening regression tests covering credential handling,
//! response validation, transport restrictions, and decryption safety.

use std::error::Error;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use wechat_mp_sdk::api::qrcode::QrcodeOptions;
use wechat_mp_sdk::client::WechatClient;
use wechat_mp_sdk::error::{HttpError, WechatError};
use wechat_mp_sdk::token::TokenManager;
use wechat_mp_sdk::types::{AppId, AppSecret, SessionKey};
use wechat_mp_sdk::WechatMp;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod common;
use common::encrypt_aes_128_cbc;

const TEST_APPID: &str = "wx1234567890abcdef";
const TEST_SECRET: &str = "unique-secret-value-12345";
const TEST_CODE: &str = "unique-js-code-67890";
const TEST_TOKEN: &str = "unique-access-token-abcdef";

fn build_wechat_mp(server: &MockServer, secret: &str) -> WechatMp {
    WechatMp::builder()
        .appid(AppId::new(TEST_APPID).unwrap())
        .secret(AppSecret::new(secret).unwrap())
        .base_url(server.uri())
        .build()
        .unwrap()
}

fn build_client(server: &MockServer, secret: &str) -> WechatClient {
    WechatClient::builder()
        .appid(AppId::new(TEST_APPID).unwrap())
        .secret(AppSecret::new(secret).unwrap())
        .base_url(server.uri())
        .build()
        .unwrap()
}

async fn mock_token_success(server: &MockServer, token: &str) {
    Mock::given(method("GET"))
        .and(path("/cgi-bin/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": token,
            "expires_in": 7200,
            "errcode": 0,
            "errmsg": "ok"
        })))
        .mount(server)
        .await;
}

fn assert_no_secrets(err: &WechatError, secrets: &[&str]) {
    let mut texts = vec![format!("{}", err), format!("{:?}", err)];
    let mut current = err.source();
    while let Some(source) = current {
        texts.push(format!("{}", source));
        texts.push(format!("{:?}", source));
        current = source.source();
    }

    for text in &texts {
        for secret in secrets {
            assert!(!text.contains(secret), "error leaked {secret:?}: {text}");
        }
        assert!(
            !text.contains("secret="),
            "error leaked query secret: {text}"
        );
        assert!(
            !text.contains("access_token="),
            "error leaked query access_token: {text}"
        );
        assert!(
            !text.contains("js_code="),
            "error leaked query js_code: {text}"
        );
    }
}

#[tokio::test]
async fn test_login_http_error_does_not_leak_credentials() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sns/jscode2session"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&server)
        .await;

    let wechat = build_wechat_mp(&server, TEST_SECRET);
    let err = wechat.auth_login(TEST_CODE).await.unwrap_err();

    assert!(matches!(err, WechatError::Http(HttpError::Reqwest(_))));
    assert_no_secrets(&err, &[TEST_SECRET, TEST_CODE]);
}

#[tokio::test]
async fn test_token_refresh_error_does_not_leak_secret() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/cgi-bin/token"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let client = build_client(&server, TEST_SECRET);
    let manager = TokenManager::builder(client)
        .max_retries(1)
        .retry_delay_ms(1)
        .build();
    let err = manager.get_token().await.unwrap_err();

    assert!(matches!(err, WechatError::Http(HttpError::Reqwest(_))));
    assert_no_secrets(&err, &[TEST_SECRET]);
}

#[tokio::test]
async fn test_authed_endpoint_error_does_not_leak_access_token() {
    let server = MockServer::start().await;
    mock_token_success(&server, TEST_TOKEN).await;
    Mock::given(method("POST"))
        .and(path("/wxa/msg_sec_check"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&server)
        .await;

    let wechat = build_wechat_mp(&server, TEST_SECRET);
    let err = wechat
        .msg_sec_check("openid", 1, "content")
        .await
        .unwrap_err();

    assert!(matches!(err, WechatError::Http(HttpError::Reqwest(_))));
    assert_no_secrets(&err, &[TEST_SECRET, TEST_TOKEN]);
}

#[tokio::test]
async fn test_media_and_qrcode_errors_do_not_leak_access_token() {
    let server = MockServer::start().await;
    mock_token_success(&server, TEST_TOKEN).await;
    Mock::given(method("GET"))
        .and(path("/cgi-bin/media/get"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/wxa/getwxacode"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&server)
        .await;

    let wechat = build_wechat_mp(&server, TEST_SECRET);

    let media_err = wechat.get_temp_media("media_id").await.unwrap_err();
    assert_no_secrets(&media_err, &[TEST_SECRET, TEST_TOKEN]);

    let qrcode_err = wechat.get_wxa_code(QrcodeOptions::new()).await.unwrap_err();
    assert_no_secrets(&qrcode_err, &[TEST_SECRET, TEST_TOKEN]);
}

#[tokio::test]
async fn test_stable_access_token_rejects_missing_access_token() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/cgi-bin/stable_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errcode": 0,
            "errmsg": "ok"
        })))
        .mount(&server)
        .await;

    let err = build_wechat_mp(&server, TEST_SECRET)
        .get_stable_access_token(false)
        .await
        .unwrap_err();
    assert!(matches!(err, WechatError::Http(HttpError::Decode(_))));
}

#[tokio::test]
async fn test_login_rejects_missing_identity_fields() {
    let empty_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sns/jscode2session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&empty_server)
        .await;

    let err = build_wechat_mp(&empty_server, TEST_SECRET)
        .auth_login(TEST_CODE)
        .await
        .unwrap_err();
    assert!(matches!(err, WechatError::Http(HttpError::Decode(_))));

    let missing_key_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sns/jscode2session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "openid": "o1234567890123456789",
            "errcode": 0,
            "errmsg": "ok"
        })))
        .mount(&missing_key_server)
        .await;

    let err = build_wechat_mp(&missing_key_server, TEST_SECRET)
        .auth_login(TEST_CODE)
        .await
        .unwrap_err();
    assert!(matches!(err, WechatError::Http(HttpError::Decode(_))));
}

#[tokio::test]
async fn test_login_accepts_legitimate_response_without_errcode() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sns/jscode2session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "openid": "o1234567890123456789",
            "session_key": "unique-session-key-value"
        })))
        .mount(&server)
        .await;

    let response = build_wechat_mp(&server, TEST_SECRET)
        .auth_login(TEST_CODE)
        .await
        .unwrap();
    assert!(response.is_success());
    assert_eq!(response.openid, "o1234567890123456789");
    assert!(!format!("{:?}", response).contains("unique-session-key-value"));
}

#[tokio::test]
async fn test_check_session_key_requires_explicit_errcode() {
    let server = MockServer::start().await;
    mock_token_success(&server, TEST_TOKEN).await;
    Mock::given(method("POST"))
        .and(path("/wxa/checksession"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;

    let err = build_wechat_mp(&server, TEST_SECRET)
        .check_session_key("openid", "signature", "hmac_sha256")
        .await
        .unwrap_err();
    assert!(matches!(err, WechatError::Http(HttpError::Decode(_))));
}

#[tokio::test]
async fn test_reset_session_key_rejects_missing_identity_or_key() {
    let server = MockServer::start().await;
    mock_token_success(&server, TEST_TOKEN).await;
    Mock::given(method("POST"))
        .and(path("/wxa/resetusersessionkey"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errcode": 0,
            "errmsg": "ok"
        })))
        .mount(&server)
        .await;

    let err = build_wechat_mp(&server, TEST_SECRET)
        .reset_user_session_key("openid", "signature", "hmac_sha256")
        .await
        .unwrap_err();
    assert!(matches!(err, WechatError::Http(HttpError::Decode(_))));
}

#[tokio::test]
async fn test_risk_rank_requires_explicit_valid_value() {
    let cases = [
        (serde_json::json!({"errcode": 0, "errmsg": "ok"}), false),
        (
            serde_json::json!({"risk_rank": 5, "errcode": 0, "errmsg": "ok"}),
            false,
        ),
        (
            serde_json::json!({"risk_rank": -1, "errcode": 0, "errmsg": "ok"}),
            false,
        ),
        (
            serde_json::json!({"risk_rank": 0, "errcode": 0, "errmsg": "ok"}),
            true,
        ),
    ];

    for (body, expect_ok) in cases {
        let server = MockServer::start().await;
        mock_token_success(&server, TEST_TOKEN).await;
        Mock::given(method("POST"))
            .and(path("/wxa/getuserriskrank"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;

        let result = build_wechat_mp(&server, TEST_SECRET)
            .get_user_risk_rank("openid", 0, None)
            .await;
        if expect_ok {
            assert_eq!(result.unwrap().risk_rank, 0);
        } else {
            assert!(
                matches!(result, Err(WechatError::Http(HttpError::Decode(_)))),
                "expected decode error, got: {:?}",
                result
            );
        }
    }
}

#[tokio::test]
async fn test_msg_sec_check_rejects_missing_suggestion() {
    let server = MockServer::start().await;
    mock_token_success(&server, TEST_TOKEN).await;
    Mock::given(method("POST"))
        .and(path("/wxa/msg_sec_check"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errcode": 0,
            "errmsg": "ok"
        })))
        .mount(&server)
        .await;

    let err = build_wechat_mp(&server, TEST_SECRET)
        .msg_sec_check("openid", 1, "content")
        .await
        .unwrap_err();
    assert!(matches!(err, WechatError::Http(HttpError::Decode(_))));
}

#[test]
fn test_facade_decrypt_succeeds_with_matching_watermark() {
    let key = b"abcdefghijklmnop";
    let iv = b"1234567890123456";
    let plaintext = serde_json::json!({
        "openId": "o123",
        "watermark": {"timestamp": 1700000000, "appid": TEST_APPID}
    })
    .to_string();
    let encrypted = encrypt_aes_128_cbc(key, iv, &plaintext);

    let wechat = WechatMp::builder()
        .appid(AppId::new(TEST_APPID).unwrap())
        .secret(AppSecret::new(TEST_SECRET).unwrap())
        .build()
        .unwrap();
    let session_key = SessionKey::new(BASE64.encode(key)).unwrap();

    let data = wechat
        .decrypt_user_data(&session_key, &BASE64.encode(&encrypted), &BASE64.encode(iv))
        .unwrap();
    assert_eq!(data.open_id(), Some("o123"));
    assert_eq!(data.watermark.appid(), TEST_APPID);
}

#[test]
fn test_facade_decrypt_rejects_watermark_mismatch() {
    let key = b"abcdefghijklmnop";
    let iv = b"1234567890123456";
    let plaintext =
        r#"{"openId":"o123","watermark":{"timestamp":1700000000,"appid":"wx0000000000000000"}}"#;
    let encrypted = encrypt_aes_128_cbc(key, iv, plaintext);

    let wechat = WechatMp::builder()
        .appid(AppId::new(TEST_APPID).unwrap())
        .secret(AppSecret::new(TEST_SECRET).unwrap())
        .build()
        .unwrap();
    let session_key = SessionKey::new(BASE64.encode(key)).unwrap();

    let result =
        wechat.decrypt_user_data(&session_key, &BASE64.encode(&encrypted), &BASE64.encode(iv));
    assert!(matches!(result, Err(WechatError::Signature(_))));
}

#[test]
fn test_base_url_rejects_plaintext_http_to_remote_host() {
    let appid = AppId::new(TEST_APPID).unwrap();
    let secret = AppSecret::new(TEST_SECRET).unwrap();

    let client_err = WechatClient::builder()
        .appid(appid.clone())
        .secret(secret.clone())
        .base_url("http://api.weixin.qq.com")
        .build();
    assert!(matches!(client_err, Err(WechatError::Config(_))));

    let mp_err = WechatMp::builder()
        .appid(appid)
        .secret(secret)
        .base_url("http://api.weixin.qq.com")
        .build();
    assert!(matches!(mp_err, Err(WechatError::Config(_))));
}

#[tokio::test]
async fn test_same_origin_redirect_is_followed_without_referer() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sns/jscode2session"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", "/redirected-login"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/redirected-login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "openid": "o1234567890123456789",
            "session_key": "YWJjZGVmZ2hpamtsbW5vcA==",
            "errcode": 0,
            "errmsg": "ok"
        })))
        .mount(&server)
        .await;

    let response = build_wechat_mp(&server, TEST_SECRET)
        .auth_login(TEST_CODE)
        .await
        .unwrap();
    assert_eq!(response.openid, "o1234567890123456789");

    let requests = server.received_requests().await.unwrap_or_default();
    let redirected = requests
        .iter()
        .find(|request| request.url.path() == "/redirected-login")
        .expect("same-origin redirect should be followed");
    assert!(
        redirected.headers.get("referer").is_none(),
        "redirect request must not include Referer"
    );
}

#[tokio::test]
async fn test_cross_origin_redirect_is_rejected_without_contacting_target() {
    let server = MockServer::start().await;
    let target = MockServer::start().await;
    let target_url = format!("{}/steal?secret={}", target.uri(), TEST_SECRET);

    Mock::given(method("GET"))
        .and(path("/sns/jscode2session"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", target_url))
        .mount(&server)
        .await;

    let err = build_wechat_mp(&server, TEST_SECRET)
        .auth_login(TEST_CODE)
        .await
        .unwrap_err();
    assert!(matches!(err, WechatError::Http(HttpError::Reqwest(_))));
    assert_no_secrets(&err, &[TEST_SECRET, TEST_CODE]);

    let requests = target.received_requests().await.unwrap_or_default();
    assert!(
        requests.is_empty(),
        "cross-origin redirect target should not receive requests"
    );
}

#[tokio::test]
async fn test_redirect_limit_is_enforced_end_to_end() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/loop"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", "/loop"))
        .mount(&server)
        .await;

    let client = build_client(&server, TEST_SECRET);
    let err = client
        .get::<serde_json::Value>("/loop", &[])
        .await
        .unwrap_err();
    assert!(matches!(err, WechatError::Http(HttpError::Reqwest(_))));
    assert_no_secrets(&err, &[TEST_SECRET]);

    let requests = server.received_requests().await.unwrap_or_default();
    assert!(requests.len() > 1, "expected redirect chain to be followed");
    assert!(
        requests.len() < 20,
        "redirect loop should stop at the configured limit, got {} requests",
        requests.len()
    );
}
