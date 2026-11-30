//! Small cryptographic helpers: randomness, hashing, encodings, constant-time
//! comparison and the formats of the opaque secrets this crate hands out.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use data_encoding::BASE32_NOPAD;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::error::{AuthError, AuthResult};

/// `N` bytes from the operating system's CSPRNG.
pub fn random_bytes<const N: usize>() -> AuthResult<[u8; N]> {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).map_err(|e| AuthError::internal(format!("getrandom: {e}")))?;
    Ok(buf)
}

/// SHA-256 digest.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// base64url without padding.
pub fn b64url(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

/// Decodes base64url without padding; `None` on any error.
pub fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(s).ok()
}

/// RFC 4648 base32, upper case, no padding.
pub fn base32(data: &[u8]) -> String {
    BASE32_NOPAD.encode(data)
}

/// Decodes RFC 4648 base32 (upper case, no padding).
pub fn base32_decode(s: &str) -> Option<Vec<u8>> {
    BASE32_NOPAD.decode(s.as_bytes()).ok()
}

/// Constant-time equality of two byte strings (length is not secret).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// Longest accepted opaque token on input (anything longer is rejected unhashed).
pub const MAX_TOKEN_LEN: usize = 256;

/// A random bearer secret: `<prefix><base64url(32 random bytes)>` and its SHA-256.
/// Used for session ids and device access tokens.
pub fn new_bearer_token(prefix: &str) -> AuthResult<(String, [u8; 32])> {
    let raw = random_bytes::<32>()?;
    let token = format!("{prefix}{}", b64url(&raw));
    let hash = sha256(token.as_bytes());
    Ok((token, hash))
}

/// Hash of a presented bearer token, or `None` when it is empty or too long.
pub fn bearer_hash(token: &str) -> Option<[u8; 32]> {
    (!token.is_empty() && token.len() <= MAX_TOKEN_LEN).then(|| sha256(token.as_bytes()))
}

/// A human-typable code: `bytes` random bytes in base32, grouped by four with `-`.
/// Returns the display form and the hash of its normalised form.
pub fn new_grouped_code(bytes: usize) -> AuthResult<(String, [u8; 32])> {
    let raw = random_bytes::<32>()?;
    let n = bytes.min(raw.len());
    let plain = base32(&raw[..n]);
    let display = plain
        .as_bytes()
        .chunks(4)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join("-");
    Ok((display, sha256(plain.as_bytes())))
}

/// Normalises a typed code: drops spaces and `-`, upper-cases. `None` when the result
/// is empty, too long or contains anything but base32 characters.
pub fn normalize_code(code: &str) -> Option<String> {
    if code.len() > MAX_TOKEN_LEN {
        return None;
    }
    let n: String = code
        .chars()
        .filter(|c| !matches!(c, ' ' | '-'))
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let ok = !n.is_empty()
        && n.bytes()
            .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b));
    ok.then_some(n)
}

/// Hash of a typed code after [`normalize_code`].
pub fn code_hash(code: &str) -> Option<[u8; 32]> {
    normalize_code(code).map(|n| sha256(n.as_bytes()))
}

/// Lower-case hex.
pub fn hex(data: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(data.len() * 2);
    for b in data {
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_codes_normalise() {
        let (display, hash) = new_grouped_code(20).unwrap();
        assert_eq!(display.len(), 32 + 7);
        assert_eq!(code_hash(&display.to_lowercase()), Some(hash));
        assert_eq!(code_hash(&display.replace('-', " ")), Some(hash));
        assert_eq!(code_hash("abc!"), None);
        assert_eq!(code_hash(""), None);
    }

    #[test]
    fn bearer_tokens() {
        let (t, h) = new_bearer_token("gat_").unwrap();
        assert!(t.starts_with("gat_") && t.len() == 4 + 43);
        assert_eq!(bearer_hash(&t), Some(h));
        assert_eq!(bearer_hash(""), None);
        assert_eq!(bearer_hash(&"x".repeat(MAX_TOKEN_LEN + 1)), None);
    }

    #[test]
    fn constant_time_eq() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }
}
