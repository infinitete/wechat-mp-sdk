use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, CONTROLS};
use reqwest::Url;

const MAX_BACKOFF_MS: u64 = 30_000;

pub(crate) const REDACTED: &str = "[REDACTED]";

const QUERY_VALUE_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'&')
    .add(b'=')
    .add(b'%')
    .add(b'+')
    .add(b'#');

pub(crate) fn encode_query_value(value: &str) -> String {
    utf8_percent_encode(value, QUERY_VALUE_ENCODE_SET).to_string()
}

fn is_access_token_param(param: &str) -> bool {
    let raw_key = param.split_once('=').map_or(param, |(key, _)| key);
    if raw_key.eq_ignore_ascii_case("access_token") {
        return true;
    }
    raw_key.contains('%')
        && percent_decode_str(raw_key)
            .decode_utf8_lossy()
            .eq_ignore_ascii_case("access_token")
}

/// Rebuild a raw query string with any existing access_token parameter removed
/// and the new token appended. Existing parameters keep their exact encoding.
pub(crate) fn rebuild_query_with_access_token(raw_query: Option<&str>, token: &str) -> String {
    let encoded_token = encode_query_value(token);
    let mut result = String::new();
    if let Some(query) = raw_query {
        for param in query.split('&') {
            if param.is_empty() || is_access_token_param(param) {
                continue;
            }
            if !result.is_empty() {
                result.push('&');
            }
            result.push_str(param);
        }
    }
    if !result.is_empty() {
        result.push('&');
    }
    result.push_str("access_token=");
    result.push_str(&encoded_token);
    result
}

/// Append `access_token` to a path that may already contain a query string,
/// replacing any existing `access_token` parameter.
pub(crate) fn append_access_token_to_path(path: &str, access_token: &str) -> String {
    let (base_path, raw_query) = match path.split_once('?') {
        Some((base_path, query)) => (base_path, Some(query)),
        None => (path, None),
    };
    let mut result = String::with_capacity(path.len() + access_token.len() + 20);
    result.push_str(base_path);
    result.push('?');
    result.push_str(&rebuild_query_with_access_token(raw_query, access_token));
    result
}

/// Remove credentials, query, and fragment before showing a URL in logs or Debug output.
pub(crate) fn redact_url(url: &Url) -> String {
    if !matches!(url.scheme(), "http" | "https") {
        return "[invalid-url]".to_string();
    }
    let mut sanitized = url.clone();
    let _ = sanitized.set_username("");
    let _ = sanitized.set_password(None);
    sanitized.set_query(None);
    sanitized.set_fragment(None);
    sanitized.to_string()
}

pub(crate) fn redact_url_str(url: &str) -> String {
    match Url::parse(url) {
        Ok(url) => redact_url(&url),
        Err(_) => "[invalid-url]".to_string(),
    }
}

pub(crate) fn jittered_delay(base_delay_ms: u64, attempt: u32) -> Duration {
    let backoff_multiplier = 1u64.checked_shl(attempt).unwrap_or(u64::MAX);
    let base = base_delay_ms.saturating_mul(backoff_multiplier);

    let jitter_upper_bound = base / 2;
    let jitter = if jitter_upper_bound == 0 {
        0
    } else {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut hasher = DefaultHasher::new();
        seq.hash(&mut hasher);
        (attempt as u64).hash(&mut hasher);
        base_delay_ms.hash(&mut hasher);
        hasher.finish() % jitter_upper_bound
    };

    let total_delay_ms = base.saturating_add(jitter).min(MAX_BACKOFF_MS);
    Duration::from_millis(total_delay_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jittered_delay_bounds() {
        let base_delay_ms = 100;
        for attempt in 0..9 {
            let base = base_delay_ms * 2u64.pow(attempt);
            let delay = jittered_delay(base_delay_ms, attempt);
            assert!(delay >= Duration::from_millis(base));
            assert!(delay <= Duration::from_millis(base + (base / 2)));
        }
    }

    #[test]
    fn test_jittered_delay_max_cap() {
        let delay = jittered_delay(1_000, 20);
        assert!(delay <= Duration::from_secs(30));
    }

    #[test]
    fn test_jittered_delay_handles_overflow_safely() {
        let delay = jittered_delay(u64::MAX, u32::MAX);
        assert_eq!(delay, Duration::from_secs(30));
    }

    #[test]
    fn test_jittered_delay_varies_by_attempt() {
        let delay_a = jittered_delay(100, 0);
        let delay_b = jittered_delay(100, 1);
        assert_ne!(delay_a, delay_b);
    }
    #[test]
    fn test_jittered_delay_same_attempt_produces_varied_jitter() {
        // Call jittered_delay many times with the same attempt to verify
        // that the AtomicU64 counter produces different jitter values.
        let delays: Vec<Duration> = (0..20).map(|_| jittered_delay(1000, 3)).collect();
        let unique_count = {
            let mut sorted = delays.clone();
            sorted.sort();
            sorted.dedup();
            sorted.len()
        };
        // With 20 samples and a jitter range of [0, 4000), we expect multiple distinct values.
        assert!(
            unique_count >= 2,
            "Expected varied jitter across same-attempt calls, got {} unique out of 20",
            unique_count,
        );
    }

    #[test]
    fn test_redact_url_removes_sensitive_url_parts() {
        let url =
            Url::parse("https://user:pass@api.weixin.qq.com/cgi-bin/token?access_token=abc#frag")
                .unwrap();
        assert_eq!(redact_url(&url), "https://api.weixin.qq.com/cgi-bin/token");
        assert_eq!(redact_url_str("not a url"), "[invalid-url]");
        assert_eq!(
            redact_url_str("mailto:user:secret@example.com"),
            "[invalid-url]"
        );
    }

    #[test]
    fn test_rebuild_query_with_access_token() {
        let query = rebuild_query_with_access_token(
            Some("access%5Ftoken=old&openid=test&name=a%20b"),
            "new_token",
        );
        assert_eq!(query, "openid=test&name=a%20b&access_token=new_token");

        let appended = append_access_token_to_path("/cgi-bin/token", "new_token");
        assert_eq!(appended, "/cgi-bin/token?access_token=new_token");
    }
}
