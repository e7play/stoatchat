//! Secrets at rest (Headscale api keys, network secrets).
//!
//! AES-256-GCM with a key from the env var E7_SECRET_KEY (base64 or hex, 32 bytes).
//! Without it an ephemeral key is generated and a warning is logged: fine for
//! local development, unusable in production (secrets unreadable after restart).

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;

use base64::engine::general_purpose::STANDARD as B64;

fn decode_key(value: &str) -> Option<[u8; 32]> {
    let trimmed = value.trim();
    if let Ok(bytes) = B64.decode(trimmed) {
        return bytes.try_into().ok();
    }
    if trimmed.len() == 64 {
        let mut key = [0u8; 32];
        for (i, chunk) in trimmed.as_bytes().chunks(2).enumerate() {
            let hex = std::str::from_utf8(chunk).ok()?;
            key[i] = u8::from_str_radix(hex, 16).ok()?;
        }
        return Some(key);
    }
    None
}

static KEY: std::sync::LazyLock<[u8; 32]> = std::sync::LazyLock::new(|| {
    if let Ok(value) = std::env::var("E7_SECRET_KEY") {
        if let Some(key) = decode_key(&value) {
            return key;
        }
        log::warn!("E7_SECRET_KEY is set but not a 32-byte base64 / 64-hex value; ignoring it");
    }
    log::warn!("E7_SECRET_KEY not set; using an ephemeral key (stored secrets will not survive a restart)");
    rand::random::<[u8; 32]>()
});

static CIPHER: std::sync::LazyLock<Aes256Gcm> =
    std::sync::LazyLock::new(|| Aes256Gcm::new_from_slice(&*KEY).expect("32-byte key"));

/// "v1.<nonce b64>.<ciphertext b64>"
pub fn encrypt(plain: &str) -> String {
    let nonce_bytes: [u8; 12] = rand::random();
    let ciphertext = CIPHER
        .encrypt(Nonce::from_slice(&nonce_bytes), plain.as_bytes())
        .expect("aes-gcm encrypt");
    format!("v1.{}.{}", B64.encode(nonce_bytes), B64.encode(ciphertext))
}

/// Accepts "v1." payloads; anything else is returned as-is (plain, pre-encryption data).
pub fn decrypt(stored: &str) -> Option<String> {
    let rest = match stored.strip_prefix("v1.") {
        Some(rest) => rest,
        None => return Some(stored.to_string()),
    };
    let (nonce, ciphertext) = rest.split_once('.')?;
    let nonce = B64.decode(nonce).ok()?;
    let ciphertext = B64.decode(ciphertext).ok()?;
    let plain = CIPHER.decrypt(Nonce::from_slice(&nonce), ciphertext.as_ref()).ok()?;
    String::from_utf8(plain).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_plain_passthrough() {
        let sealed = encrypt("headscale-key-123");
        assert!(sealed.starts_with("v1."));
        assert_eq!(decrypt(&sealed).as_deref(), Some("headscale-key-123"));
        assert_eq!(decrypt("plain").as_deref(), Some("plain"));
        assert_eq!(decrypt("v1.broken"), None);
    }
}
