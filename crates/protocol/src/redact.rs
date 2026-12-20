use serde_json::Value;
use sha2::{Digest, Sha256};

/// Default stdout JSON cap in bytes (matches `agent-cli`'s 12 KB bound).
pub const MAX_STDOUT_BYTES: usize = 12 * 1024;

/// Replaces any known secret strings in `text` with `[REDACTED]`.
pub fn redact_text(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if !secret.is_empty() && secret.len() >= 6 {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    out
}

/// Redacts sensitive JSON keys (tokens, secrets, passwords, private keys, tickets) recursively.
pub fn redact_json(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_sensitive_key(k) {
                    *v = Value::String("[REDACTED]".to_string());
                } else {
                    redact_json(v);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_json(item);
            }
        }
        _ => {}
    }
}

pub fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("password")
        || lower.contains("secret")
        || lower.contains("private_key")
        || lower.contains("authorization")
        || lower.ends_with("_token")
        || lower == "token"
        || lower == "ticket"
}

/// Computes lowercase hex `sha256:<64 hex>` digest for bytes.
pub fn sha256_prefixed(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    format!("sha256:{}", hex::encode(digest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_tokens_and_secrets() {
        let mut v = serde_json::json!({
            "ticket": "eyJhbGciOi.secret.sig",
            "nested": { "api_token": "tok_123456", "name": "ok" }
        });
        redact_json(&mut v);
        assert_eq!(v["ticket"], "[REDACTED]");
        assert_eq!(v["nested"]["api_token"], "[REDACTED]");
        assert_eq!(v["nested"]["name"], "ok");

        let s = redact_text("Bearer supersecret123 ok", &["supersecret123"]);
        assert_eq!(s, "Bearer [REDACTED] ok");
    }

    #[test]
    fn sha256_format_matches_catalog_validator() {
        let d = sha256_prefixed(b"hello");
        assert!(crate::catalog::is_sha256_prefixed(&d));
    }
}
