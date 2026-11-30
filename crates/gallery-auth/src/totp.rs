//! TOTP (RFC 6238: HMAC-SHA1, 6 digits, 30 s steps, ±1 step tolerance) with
//! time-step reuse rejection, and the enrolment material (otpauth URI + QR).

use gallery_types::Timestamp;
use gallery_types::api::auth::TotpProvisioning;
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;

use crate::crypto::{base32, ct_eq, random_bytes};
use crate::error::{AuthError, AuthResult};

/// Step length, seconds.
pub const STEP_SECS: i64 = 30;
/// Code length.
pub const DIGITS: u32 = 6;
/// Accepted steps around the current one.
pub const WINDOW: i64 = 1;
/// Issuer shown by authenticator apps.
pub const ISSUER: &str = "Gallery";

/// A new 160-bit secret.
pub fn new_secret() -> AuthResult<[u8; 20]> {
    random_bytes::<20>()
}

/// The time step containing `now`.
pub fn step_at(now: Timestamp) -> i64 {
    now.as_unix_secs().div_euclid(STEP_SECS)
}

/// HOTP value (RFC 4226) of `counter`.
pub fn hotp(secret: &[u8], counter: u64) -> AuthResult<u32> {
    let mut mac = <Hmac<Sha1> as KeyInit>::new_from_slice(secret)
        .map_err(|e| AuthError::internal(format!("hmac key: {e}")))?;
    mac.update(&counter.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = usize::from(digest[digest.len() - 1] & 0x0f);
    let bin = (u32::from(digest[offset]) & 0x7f) << 24
        | u32::from(digest[offset + 1]) << 16
        | u32::from(digest[offset + 2]) << 8
        | u32::from(digest[offset + 3]);
    Ok(bin % 10u32.pow(DIGITS))
}

/// The 6-digit code of time step `step`.
pub fn code(secret: &[u8], step: i64) -> AuthResult<String> {
    let counter = u64::try_from(step).map_err(|_| AuthError::internal("negative TOTP step"))?;
    Ok(format!(
        "{:0width$}",
        hotp(secret, counter)?,
        width = DIGITS as usize
    ))
}

/// Result of checking a code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TotpCheck {
    /// Valid for this step (store it as the last used step).
    Valid(i64),
    /// Wrong code.
    Invalid,
    /// Right code, but for a step at or before the last accepted one.
    Reused,
}

/// Checks `input` (spaces ignored) against the steps around `now`.
pub fn check(
    secret: &[u8],
    input: &str,
    now: Timestamp,
    last_step: Option<i64>,
) -> AuthResult<TotpCheck> {
    let typed: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    if typed.len() != DIGITS as usize || !typed.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(TotpCheck::Invalid);
    }
    let current = step_at(now);
    // The earliest matching step after the last accepted one; adjacent steps can share
    // a code, so a used step that matches must not hide a fresh one.
    let mut fresh = None;
    let mut matched = false;
    // Compare against every candidate so timing does not reveal which step matched.
    for step in current - WINDOW..=current + WINDOW {
        let hit = step >= 0 && ct_eq(code(secret, step)?.as_bytes(), typed.as_bytes());
        matched |= hit;
        if hit && fresh.is_none() && last_step.is_none_or(|last| step > last) {
            fresh = Some(step);
        }
    }
    Ok(match (fresh, matched) {
        (Some(step), _) => TotpCheck::Valid(step),
        (None, true) => TotpCheck::Reused,
        (None, false) => TotpCheck::Invalid,
    })
}

/// Enrolment material for `account` (the username).
pub fn provisioning(secret: &[u8], account: &str) -> AuthResult<TotpProvisioning> {
    let secret_b32 = base32(secret);
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    let label = format!("{}:{}", enc(ISSUER), enc(account)).replace('+', "%20");
    let otpauth_uri = format!(
        "otpauth://totp/{label}?secret={secret_b32}&issuer={}&algorithm=SHA1&digits={DIGITS}&period={STEP_SECS}",
        enc(ISSUER)
    );
    let qr_svg = crate::qr::svg(&otpauth_uri)?;
    Ok(TotpProvisioning {
        secret: secret_b32,
        otpauth_uri,
        qr_svg,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_vectors() {
        // RFC 6238 appendix B, SHA-1 seed, truncated to 6 digits.
        let seed = b"12345678901234567890";
        for (t, want) in [
            (59, "287082"),
            (1_111_111_109, "081804"),
            (2_000_000_000, "279037"),
        ] {
            let step = t / STEP_SECS;
            assert_eq!(code(seed, step).unwrap(), want, "t={t}");
        }
    }

    #[test]
    fn a_used_step_sharing_its_code_does_not_hide_the_next() {
        // Steps 910737 and 910738 of the RFC seed both give 911617.
        let seed = b"12345678901234567890";
        assert_eq!(code(seed, 910_737).unwrap(), code(seed, 910_738).unwrap());
        let now = Timestamp::from_unix_secs(910_738 * STEP_SECS);
        assert_eq!(
            check(seed, "911617", now, Some(910_737)).unwrap(),
            TotpCheck::Valid(910_738)
        );
        assert_eq!(
            check(seed, "911617", now, Some(910_738)).unwrap(),
            TotpCheck::Reused
        );
    }

    #[test]
    fn window_and_reuse() {
        let seed = b"12345678901234567890";
        let now = Timestamp::from_unix_secs(1_111_111_109);
        let cur = step_at(now);
        let c = code(seed, cur).unwrap();
        assert_eq!(check(seed, &c, now, None).unwrap(), TotpCheck::Valid(cur));
        assert_eq!(check(seed, &c, now, Some(cur)).unwrap(), TotpCheck::Reused);
        let prev = code(seed, cur - 1).unwrap();
        assert_eq!(
            check(seed, &prev, now, None).unwrap(),
            TotpCheck::Valid(cur - 1)
        );
        let old = code(seed, cur - 2).unwrap();
        assert_eq!(check(seed, &old, now, None).unwrap(), TotpCheck::Invalid);
        assert_eq!(
            check(seed, "12a456", now, None).unwrap(),
            TotpCheck::Invalid
        );
        let spaced = format!("{} {}", &c[..3], &c[3..]);
        assert_eq!(
            check(seed, &spaced, now, None).unwrap(),
            TotpCheck::Valid(cur)
        );
    }

    #[test]
    fn provisioning_uri() {
        let p = provisioning(b"12345678901234567890", "анна k").unwrap();
        assert_eq!(p.secret, "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
        assert!(
            p.otpauth_uri.starts_with("otpauth://totp/Gallery:%D0%B0"),
            "{}",
            p.otpauth_uri
        );
        assert!(
            p.otpauth_uri
                .contains("%20k?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Gallery")
        );
        assert!(p.qr_svg.starts_with("<?xml") || p.qr_svg.starts_with("<svg"));
    }
}
