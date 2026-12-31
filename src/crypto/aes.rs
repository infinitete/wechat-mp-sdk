//! AES-128-CBC decryption for WeChat encrypted user data

use std::fmt;

use aes::cipher::{BlockDecryptMut, KeyIvInit};
use aes::Aes128;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use cbc::cipher::block_padding::Pkcs7;
use cbc::Decryptor;

use crate::error::WechatError;
use crate::types::Watermark;
use crate::utils::REDACTED;

type Aes128CbcDecryptor = Decryptor<Aes128>;

const MAX_SESSION_KEY_B64_LEN: usize = 128;
const MAX_IV_B64_LEN: usize = 128;
const MAX_ENCRYPTED_DATA_B64_LEN: usize = 1024 * 1024;
const DECRYPTION_ERROR: &str = "Decryption failed";

/// Decrypted user data with watermark
#[non_exhaustive]
#[derive(Clone, serde::Deserialize)]
pub struct DecryptedUserData {
    /// Sensitive user data fields vary by scenario
    /// Common fields include: openId, unionId, nickName, gender, etc.
    #[serde(flatten)]
    pub data: serde_json::Value,
    /// Watermark for verification
    pub watermark: Watermark,
}

impl fmt::Debug for DecryptedUserData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecryptedUserData")
            .field("data", &REDACTED)
            .field("watermark", &self.watermark)
            .finish()
    }
}

impl DecryptedUserData {
    pub fn new(data: serde_json::Value, watermark: Watermark) -> Self {
        Self { data, watermark }
    }

    /// Get the user's OpenID from the decrypted data, if present.
    pub fn open_id(&self) -> Option<&str> {
        self.data.get("openId").and_then(|v| v.as_str())
    }

    /// Get the user's UnionID from the decrypted data, if present.
    pub fn union_id(&self) -> Option<&str> {
        self.data.get("unionId").and_then(|v| v.as_str())
    }

    /// Get the user's nickname from the decrypted data, if present.
    pub fn nick_name(&self) -> Option<&str> {
        self.data.get("nickName").and_then(|v| v.as_str())
    }

    /// Get the phone number from the decrypted data, if present.
    pub fn phone_number(&self) -> Option<&str> {
        self.data
            .get("phoneNumber")
            .or_else(|| self.data.get("purePhoneNumber"))
            .and_then(|v| v.as_str())
    }

    /// Get the country code from the decrypted data, if present.
    pub fn country_code(&self) -> Option<&str> {
        self.data.get("countryCode").and_then(|v| v.as_str())
    }
}

/// Decrypt WeChat encrypted user data.
///
/// WeChat encrypts sensitive user data using AES-128-CBC with:
/// - Key: session_key (base64 decoded, 16 bytes)
/// - IV: First 16 bytes of encrypted data (base64 decoded)
/// - Data: Rest of encrypted data (base64 decoded)
///
/// # Arguments
/// * `session_key` - Base64 encoded session key from login
/// * `encrypted_data` - Base64 encoded encrypted data from client
/// * `iv` - Base64 encoded IV from client
///
/// # Returns
/// Decrypted user data containing the user's information.
///
/// # Errors
/// Returns [`WechatError::Crypto`] if:
/// - Invalid base64 encoding
/// - Invalid key or IV length
/// - Decryption fails
/// - Parsed data is not valid JSON
pub fn decrypt_user_data(
    session_key: &str,
    encrypted_data: &str,
    iv: &str,
) -> Result<DecryptedUserData, WechatError> {
    // Bound attacker-controlled inputs before allocating decoded buffers.
    if session_key.len() > MAX_SESSION_KEY_B64_LEN {
        return Err(WechatError::Crypto(format!(
            "Invalid session_key length: max {} bytes",
            MAX_SESSION_KEY_B64_LEN
        )));
    }
    if iv.len() > MAX_IV_B64_LEN {
        return Err(WechatError::Crypto(format!(
            "Invalid IV length: max {} bytes",
            MAX_IV_B64_LEN
        )));
    }
    if encrypted_data.len() > MAX_ENCRYPTED_DATA_B64_LEN {
        return Err(WechatError::Crypto(format!(
            "Invalid encrypted_data length: max {} bytes",
            MAX_ENCRYPTED_DATA_B64_LEN
        )));
    }

    // Decode base64
    let key = BASE64
        .decode(session_key)
        .map_err(|e| WechatError::Crypto(format!("Invalid session_key: {}", e)))?;

    let encrypted = BASE64
        .decode(encrypted_data)
        .map_err(|e| WechatError::Crypto(format!("Invalid encrypted_data: {}", e)))?;

    let iv_bytes = BASE64
        .decode(iv)
        .map_err(|e| WechatError::Crypto(format!("Invalid iv: {}", e)))?;

    // AES-CBC ciphertext must be non-empty and block-aligned.
    if encrypted.is_empty() || encrypted.len() % 16 != 0 {
        return Err(WechatError::Crypto(DECRYPTION_ERROR.to_string()));
    }

    // Validate key length (16 bytes for AES-128)
    if key.len() != 16 {
        return Err(WechatError::Crypto(format!(
            "Invalid key length: expected 16, got {}",
            key.len()
        )));
    }

    // Validate IV length (16 bytes for AES-CBC)
    if iv_bytes.len() != 16 {
        return Err(WechatError::Crypto(format!(
            "Invalid IV length: expected 16, got {}",
            iv_bytes.len()
        )));
    }

    // Create decryptor
    let decryptor = Aes128CbcDecryptor::new(key.as_slice().into(), iv_bytes.as_slice().into());

    // Decrypt with PKCS7 padding.
    // Use one uniform error for padding, UTF-8, and JSON failures so callers
    // cannot distinguish valid padding from invalid plaintext (padding oracle).
    let mut buffer = encrypted;
    let decrypted = decryptor
        .decrypt_padded_mut::<Pkcs7>(&mut buffer)
        .map_err(|_| WechatError::Crypto(DECRYPTION_ERROR.to_string()))?;

    let json_str = std::str::from_utf8(decrypted)
        .map_err(|_| WechatError::Crypto(DECRYPTION_ERROR.to_string()))?;

    let user_data: DecryptedUserData = serde_json::from_str(json_str)
        .map_err(|_| WechatError::Crypto(DECRYPTION_ERROR.to_string()))?;

    Ok(user_data)
}

/// Verify watermark appid matches expected appid.
///
/// This should be called after decryption to ensure the data came from
/// the correct Mini Program (prevents attacks using data from other apps).
///
/// # Arguments
/// * `data` - Decrypted user data containing watermark
/// * `expected_appid` - Your Mini Program's appid
///
/// # Errors
/// Returns [`WechatError::Signature`] if the watermark appid does not match.
pub fn verify_watermark(data: &DecryptedUserData, expected_appid: &str) -> Result<(), WechatError> {
    if data.watermark.appid() != expected_appid {
        return Err(WechatError::Signature(format!(
            "Watermark appid mismatch: expected {}, got {}",
            expected_appid,
            data.watermark.appid()
        )));
    }
    Ok(())
}

/// Verify watermark appid and timestamp freshness.
///
/// `max_skew_seconds` defines the maximum allowed difference between
/// `now_timestamp` and `watermark.timestamp`.
pub fn verify_watermark_with_max_skew(
    data: &DecryptedUserData,
    expected_appid: &str,
    now_timestamp: i64,
    max_skew_seconds: i64,
) -> Result<(), WechatError> {
    verify_watermark(data, expected_appid)?;
    data.watermark
        .verify_timestamp_freshness(now_timestamp, max_skew_seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Test vectors would require actual WeChat test data
    // These are placeholder tests

    #[test]
    fn test_invalid_base64_session_key() {
        let result = decrypt_user_data("not-valid-base64!!!", "data", "iv");
        assert!(result.is_err());
    }

    #[test]
    fn test_invalid_base64_encrypted_data() {
        let result = decrypt_user_data("MTIzNDU2Nzg5MDEyMzQ1Ng==", "not-valid!!!", "iv");
        assert!(result.is_err());
    }

    #[test]
    fn test_verify_watermark_with_max_skew_success() {
        let data = DecryptedUserData::new(
            serde_json::json!({ "openId": "o123" }),
            Watermark::new(1_700_000_000, "wx1234567890abcdef"),
        );

        let result =
            verify_watermark_with_max_skew(&data, "wx1234567890abcdef", 1_700_000_120, 180);
        assert!(result.is_ok());
    }

    #[test]
    fn test_verify_watermark_with_max_skew_rejects_stale() {
        let data = DecryptedUserData::new(
            serde_json::json!({ "openId": "o123" }),
            Watermark::new(1_700_000_000, "wx1234567890abcdef"),
        );

        let result =
            verify_watermark_with_max_skew(&data, "wx1234567890abcdef", 1_700_000_301, 300);
        assert!(result.is_err());
    }
}
