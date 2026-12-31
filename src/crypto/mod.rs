//! Cryptography utilities for WeChat Mini Program data decryption
//!
//! Provides utilities for decrypting user data received from WeChat Mini Program.
//!
//! ## Security
//!
//! The session key used for decryption should be handled securely and never
//! exposed to the client-side code.
//!
//! ## Usage
//!
//! ```rust,ignore
//! use wechat_mp_sdk::crypto;
//!
//! let session_key = "session_key_from_login";
//! let encrypted_data = "encrypted_data_from_miniprogram";
//! let iv = "iv_from_miniprogram";
//!
//! // Prefer the WechatMp facade, which verifies the watermark AppID automatically.
//! // When using the free function, verify the watermark and freshness explicitly:
//! let decrypted = crypto::decrypt_user_data(session_key, encrypted_data, iv)?;
//! let now_ts = std::time::SystemTime::now()
//!     .duration_since(std::time::UNIX_EPOCH)?
//!     .as_secs() as i64;
//! crypto::verify_watermark_with_max_skew(&decrypted, "wx_your_appid", now_ts, 300)?;
//! ```

pub mod aes;

pub use crate::types::Watermark;
pub use aes::{
    decrypt_user_data, verify_watermark, verify_watermark_with_max_skew, DecryptedUserData,
};
