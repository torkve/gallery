//! DPoP proofs (RFC 9449 profile of `docs/PROTOCOL.md` §1–2): ES256 compact JWS
//! verification, canonical P-256 JWKs and their RFC 7638 thumbprints, server nonces
//! and the `jti` replay cache.
//!
//! **Nonces** are stateless: `<bucket>.<base64url(HMAC-SHA256(key, bucket))[..16 bytes]>`
//! with 5-minute buckets; the current and the previous bucket are accepted, so a nonce
//! lives 5–10 minutes. The HMAC key is random per process and never persisted: a
//! restart invalidates every outstanding nonce, which is what makes the in-memory
//! replay cache sufficient (a proof from before a restart fails the nonce check). Never
//! persist the nonce key without also persisting the replay cache.
//!
//! **Check order** (§2.2–2.3): syntax → nonce (before anything else, so a missing
//! nonce has no side effects) → signature → `htm`/`htu` → `iat` → `ath` → replay
//! cache lookup. [`DpopVerifier::check`] stops there; the caller records the proof in
//! the replay cache with [`DpopVerifier::commit`] only once the proof key is known to
//! belong to a device (or a valid pairing code is presented). Unauthenticated clients
//! can sign valid proofs with keys of their own, so recording before that point would
//! let anyone fill the bounded cache and lock every device out. A concurrent replay is
//! still caught: `commit` inserts atomically and fails for a `(jkt, jti)` already
//! present.

use std::time::Duration;

use gallery_types::Timestamp;
use gallery_types::api::devices::EcPublicJwk;
use hmac::{Hmac, KeyInit, Mac};
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
use serde_json::{Map, Value};
use sha2::Sha256;

use crate::crypto::{b64url, b64url_decode, ct_eq, random_bytes, sha256};
use crate::error::{AuthError, AuthResult};
use crate::ttl::TtlMap;

/// Longest accepted proof.
pub const MAX_PROOF_LEN: usize = 4096;
/// Nonce bucket length.
pub const NONCE_BUCKET_SECS: i64 = 300;
/// Replay cache capacity.
pub const REPLAY_CAPACITY: usize = 200_000;

fn bad(what: &'static str) -> AuthError {
    AuthError::InvalidDpopProof(what)
}

/// A validated P-256 public key in canonical form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicJwk {
    x: [u8; 32],
    y: [u8; 32],
}

impl PublicJwk {
    fn from_coords(x: &str, y: &str) -> AuthResult<PublicJwk> {
        let x: [u8; 32] = b64url_decode(x)
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| bad("jwk x must be 32 bytes of base64url"))?;
        let y: [u8; 32] = b64url_decode(y)
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| bad("jwk y must be 32 bytes of base64url"))?;
        let jwk = PublicJwk { x, y };
        jwk.verifying_key()?;
        Ok(jwk)
    }

    /// Parses a JWK object with exactly `kty`, `crv`, `x`, `y` (a `d` member or any
    /// other member is rejected) and validates the point.
    pub fn from_value(v: &Value) -> AuthResult<PublicJwk> {
        let obj = v.as_object().ok_or_else(|| bad("jwk must be an object"))?;
        if obj.len() != 4
            || !["kty", "crv", "x", "y"]
                .iter()
                .all(|k| obj.contains_key(*k))
        {
            return Err(bad("jwk must have exactly kty, crv, x and y"));
        }
        let s = |k: &str| {
            obj.get(k)
                .and_then(Value::as_str)
                .ok_or_else(|| bad("jwk members must be strings"))
        };
        if s("kty")? != "EC" || s("crv")? != "P-256" {
            return Err(bad("jwk must be an EC P-256 key"));
        }
        PublicJwk::from_coords(s("x")?, s("y")?)
    }

    /// Validates the wire DTO.
    pub fn from_wire(w: &EcPublicJwk) -> AuthResult<PublicJwk> {
        if w.kty != "EC" || w.crv != "P-256" {
            return Err(bad("jwk must be an EC P-256 key"));
        }
        PublicJwk::from_coords(&w.x, &w.y)
    }

    /// The wire DTO.
    pub fn to_wire(&self) -> EcPublicJwk {
        EcPublicJwk {
            kty: "EC".into(),
            crv: "P-256".into(),
            x: b64url(&self.x),
            y: b64url(&self.y),
        }
    }

    /// RFC 7638 JSON: `{"crv":"P-256","kty":"EC","x":"…","y":"…"}`.
    pub fn canonical_json(&self) -> String {
        format!(
            r#"{{"crv":"P-256","kty":"EC","x":"{}","y":"{}"}}"#,
            b64url(&self.x),
            b64url(&self.y)
        )
    }

    /// RFC 7638 SHA-256 thumbprint, base64url (`jkt`).
    pub fn thumbprint(&self) -> String {
        b64url(&sha256(self.canonical_json().as_bytes()))
    }

    fn verifying_key(&self) -> AuthResult<VerifyingKey> {
        let mut sec1 = [0u8; 65];
        sec1[0] = 4;
        sec1[1..33].copy_from_slice(&self.x);
        sec1[33..].copy_from_slice(&self.y);
        VerifyingKey::from_sec1_bytes(&sec1).map_err(|_| bad("jwk is not a point on P-256"))
    }
}

/// A syntactically valid proof (signature not yet checked).
#[derive(Debug, Clone)]
pub struct Proof {
    /// The proof key.
    pub jwk: PublicJwk,
    /// Its thumbprint.
    pub jkt: String,
    /// `jti`.
    pub jti: String,
    /// `htm`.
    pub htm: String,
    /// `htu`.
    pub htu: String,
    /// `iat`, Unix seconds.
    pub iat: i64,
    /// `nonce`.
    pub nonce: Option<String>,
    /// `ath`.
    pub ath: Option<String>,
    signing_input: String,
    signature: Vec<u8>,
}

fn decode_json(part: &str) -> AuthResult<Map<String, Value>> {
    let bytes = b64url_decode(part).ok_or_else(|| bad("proof parts must be base64url"))?;
    match serde_json::from_slice(&bytes) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(bad("proof header and payload must be JSON objects")),
    }
}

/// Whether `jti` is an acceptable proof id: base64url (no padding) of at least 16
/// bytes, at most 64 characters (PROTOCOL.md §2; also used by the documentation
/// tests of `docs/PROTOCOL.md`).
pub fn valid_jti(jti: &str) -> bool {
    jti.len() <= 64
        && jti
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && b64url_decode(jti).is_some_and(|v| v.len() >= 16)
}

impl Proof {
    /// Parses a compact JWS and checks its syntax, `typ`, `alg` and `jwk`.
    pub fn parse(compact: &str) -> AuthResult<Proof> {
        if compact.len() > MAX_PROOF_LEN {
            return Err(bad("proof is too long"));
        }
        let mut parts = compact.split('.');
        let (Some(h), Some(p), Some(s), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(bad("proof must be a compact JWS"));
        };
        let header = decode_json(h)?;
        if header.get("typ").and_then(Value::as_str) != Some("dpop+jwt") {
            return Err(bad("typ must be dpop+jwt"));
        }
        if header.get("alg").and_then(Value::as_str) != Some("ES256") {
            return Err(bad("alg must be ES256"));
        }
        // RFC 7515 §4.1.11: no extension is understood, so `crit` cannot be honoured.
        if header.contains_key("crit") {
            return Err(bad("crit header parameters are not supported"));
        }
        let jwk =
            PublicJwk::from_value(header.get("jwk").ok_or_else(|| bad("jwk header missing"))?)?;
        let claims = decode_json(p)?;
        let string = |k: &'static str| -> AuthResult<Option<String>> {
            match claims.get(k) {
                None => Ok(None),
                Some(Value::String(v)) => Ok(Some(v.clone())),
                Some(_) => Err(bad("claims must be strings")),
            }
        };
        let jti = string("jti")?
            .filter(|j| valid_jti(j))
            .ok_or_else(|| bad("jti missing or malformed"))?;
        let htm = string("htm")?.ok_or_else(|| bad("htm missing"))?;
        let htu = string("htu")?.ok_or_else(|| bad("htu missing"))?;
        let iat = claims
            .get("iat")
            .and_then(Value::as_i64)
            .ok_or_else(|| bad("iat must be an integer"))?;
        let nonce = string("nonce")?;
        let ath = string("ath")?;
        let signature = b64url_decode(s).ok_or_else(|| bad("signature must be base64url"))?;
        if signature.len() != 64 {
            return Err(bad("signature must be the 64-byte R||S form"));
        }
        let jkt = jwk.thumbprint();
        Ok(Proof {
            jwk,
            jkt,
            jti,
            htm,
            htu,
            iat,
            nonce,
            ath,
            signing_input: format!("{h}.{p}"),
            signature,
        })
    }

    /// Verifies the ES256 signature.
    pub fn verify_signature(&self) -> AuthResult<()> {
        let sig = Signature::from_slice(&self.signature).map_err(|_| bad("malformed signature"))?;
        self.jwk
            .verifying_key()?
            .verify(self.signing_input.as_bytes(), &sig)
            .map_err(|_| bad("signature does not verify"))
    }
}

/// Lower-cases scheme and host and drops a default `:443`; `None` when `url` is not an
/// absolute `scheme://authority/path` URL.
fn normalize_htu(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let scheme = scheme.to_ascii_lowercase();
    let mut authority = authority.to_ascii_lowercase();
    if scheme == "https" && authority.ends_with(":443") {
        authority.truncate(authority.len() - 4);
    }
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(format!("{scheme}://{authority}{path}"))
}

/// The expected `htu`: the configured origin followed by the raw request path (no
/// query), normalised like the claim.
pub fn expected_htu(public_origin: &str, raw_path: &str) -> String {
    let origin = public_origin.trim_end_matches('/');
    let url = format!("{origin}{raw_path}");
    normalize_htu(&url).unwrap_or(url)
}

/// `ath` of an access token.
pub fn ath(access_token: &str) -> String {
    b64url(&sha256(access_token.as_bytes()))
}

/// Stateless nonce issuer (see module docs).
pub struct NonceIssuer {
    key: [u8; 32],
}

impl std::fmt::Debug for NonceIssuer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NonceIssuer")
    }
}

impl NonceIssuer {
    /// An issuer with a fresh random key.
    pub fn new() -> AuthResult<NonceIssuer> {
        Ok(NonceIssuer {
            key: random_bytes::<32>()?,
        })
    }

    fn mac(&self, bucket: i64) -> AuthResult<String> {
        let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.key)
            .map_err(|e| AuthError::internal(format!("hmac key: {e}")))?;
        m.update(b"gallery dpop nonce");
        m.update(&bucket.to_be_bytes());
        Ok(b64url(&m.finalize().into_bytes()[..16]))
    }

    /// The nonce to hand out now.
    pub fn current(&self, now: Timestamp) -> AuthResult<String> {
        let bucket = now.as_unix_secs().div_euclid(NONCE_BUCKET_SECS);
        Ok(format!("{bucket}.{}", self.mac(bucket)?))
    }

    /// Whether `nonce` was issued by this process in the current or previous bucket.
    pub fn is_valid(&self, nonce: &str, now: Timestamp) -> bool {
        if nonce.len() > 128 {
            return false;
        }
        let Some((b, mac)) = nonce.split_once('.') else {
            return false;
        };
        let Ok(bucket) = b.parse::<i64>() else {
            return false;
        };
        let current = now.as_unix_secs().div_euclid(NONCE_BUCKET_SECS);
        if bucket != current && bucket != current - 1 {
            return false;
        }
        self.mac(bucket)
            .is_ok_and(|expected| ct_eq(expected.as_bytes(), mac.as_bytes()))
    }
}

/// What the request looked like.
#[derive(Debug, Clone, Copy)]
pub struct DpopRequest<'a> {
    /// Method, upper case.
    pub method: &'a str,
    /// Expected `htu` ([`expected_htu`]).
    pub htu: &'a str,
    /// The access token the request carries (`Authorization: DPoP …`), if any.
    pub access_token: Option<&'a str>,
}

/// Proof verification with nonce and replay state.
#[derive(Debug)]
pub struct DpopVerifier {
    nonces: NonceIssuer,
    replay: TtlMap<(String, String), ()>,
    skew: Duration,
}

impl DpopVerifier {
    /// A verifier allowing `skew` between `iat` and the server clock.
    pub fn new(skew: Duration) -> AuthResult<DpopVerifier> {
        Ok(DpopVerifier {
            nonces: NonceIssuer::new()?,
            replay: TtlMap::new(REPLAY_CAPACITY),
            skew,
        })
    }

    /// The nonce to send in `DPoP-Nonce`.
    pub fn current_nonce(&self, now: Timestamp) -> AuthResult<String> {
        self.nonces.current(now)
    }

    /// Verifies `proof` for `req` up to and including the replay-cache lookup (see
    /// the module docs); the proof is not recorded. Call [`DpopVerifier::commit`] once
    /// the request is known to come from a registered key.
    pub fn check(&self, proof: &str, req: &DpopRequest<'_>, now: Timestamp) -> AuthResult<Proof> {
        let p = Proof::parse(proof)?;
        if !p
            .nonce
            .as_deref()
            .is_some_and(|n| self.nonces.is_valid(n, now))
        {
            return Err(AuthError::UseDpopNonce {
                nonce: self.current_nonce(now)?,
            });
        }
        p.verify_signature()?;
        if p.htm != req.method {
            return Err(bad("htm does not match the request method"));
        }
        if normalize_htu(&p.htu).as_deref() != Some(req.htu) {
            return Err(bad("htu does not match the request URL"));
        }
        let skew = i64::try_from(self.skew.as_secs()).unwrap_or(i64::MAX);
        if now.as_unix_secs().saturating_sub(p.iat).saturating_abs() > skew {
            return Err(bad("iat is outside the allowed clock skew"));
        }
        if let Some(token) = req.access_token {
            let ok = p
                .ath
                .as_deref()
                .is_some_and(|a| ct_eq(a.as_bytes(), ath(token).as_bytes()));
            if !ok {
                return Err(bad("ath missing or does not match the access token"));
            }
        }
        if self.replay.contains(&(p.jkt.clone(), p.jti.clone()), now) {
            return Err(bad("jti was already used"));
        }
        Ok(p)
    }

    /// Records a checked proof in the replay cache. Fails when the same `(jkt, jti)`
    /// was recorded meanwhile (a concurrent replay).
    ///
    /// The entry lives as long as the proof's `iat` passes the skew check: until
    /// `iat + skew` (inclusive, in whole seconds), and at least `2 × skew` from now.
    pub fn commit(&self, p: &Proof, now: Timestamp) -> AuthResult<()> {
        let skew = i64::try_from(self.skew.as_secs()).unwrap_or(i64::MAX);
        let accepted_until =
            Timestamp::from_unix_secs(p.iat.saturating_add(skew).saturating_add(1));
        let expires = now
            .saturating_add(self.skew.saturating_mul(2))
            .max(accepted_until);
        match self
            .replay
            .insert_if_absent((p.jkt.clone(), p.jti.clone()), (), expires, now)
        {
            Ok(true) => Ok(()),
            Ok(false) => Err(bad("jti was already used")),
            Err(_) => Err(AuthError::RateLimited {
                retry_after_secs: 5,
            }),
        }
    }

    /// [`DpopVerifier::check`] followed by [`DpopVerifier::commit`].
    pub fn verify(&self, proof: &str, req: &DpopRequest<'_>, now: Timestamp) -> AuthResult<Proof> {
        let p = self.check(proof, req, now)?;
        self.commit(&p, now)?;
        Ok(p)
    }
}

#[cfg(test)]
pub(crate) mod test_client {
    //! A minimal DPoP client for tests.

    use p256::ecdsa::signature::Signer;
    use p256::ecdsa::{Signature, SigningKey};

    use super::*;

    /// A device key.
    pub struct TestKey(pub SigningKey);

    impl TestKey {
        pub fn new() -> TestKey {
            loop {
                let bytes = random_bytes::<32>().unwrap();
                if let Ok(k) = SigningKey::from_slice(&bytes) {
                    return TestKey(k);
                }
            }
        }

        pub fn jwk(&self) -> serde_json::Value {
            let point = self.0.verifying_key().to_sec1_point(false);
            let bytes = point.as_bytes();
            serde_json::json!({"kty": "EC", "crv": "P-256", "x": b64url(&bytes[1..33]), "y": b64url(&bytes[33..65])})
        }

        pub fn sign(&self, header: &serde_json::Value, claims: &serde_json::Value) -> String {
            let input = format!(
                "{}.{}",
                b64url(header.to_string().as_bytes()),
                b64url(claims.to_string().as_bytes())
            );
            let sig: Signature = self.0.sign(input.as_bytes());
            format!("{input}.{}", b64url(&sig.to_bytes()))
        }

        pub fn proof(&self, claims: &serde_json::Value) -> String {
            self.sign(
                &serde_json::json!({"typ": "dpop+jwt", "alg": "ES256", "jwk": self.jwk()}),
                claims,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_client::TestKey;
    use super::*;

    const ORIGIN: &str = "https://photos.example.org";

    fn now() -> Timestamp {
        Timestamp::from_unix_secs(1_715_938_230)
    }

    fn claims(nonce: &str, jti: &str) -> Value {
        serde_json::json!({
            "jti": jti, "htm": "POST", "htu": format!("{ORIGIN}/api/v1/devices/token"),
            "iat": now().as_unix_secs(), "nonce": nonce,
        })
    }

    fn jti() -> String {
        b64url(&random_bytes::<16>().unwrap())
    }

    #[test]
    fn rfc7638_thumbprint_vector() {
        // RFC 7638 §3.1 uses an RSA key; this checks the EC member order instead.
        let jwk = PublicJwk::from_value(&TestKey::new().jwk()).unwrap();
        let json = jwk.canonical_json();
        assert!(json.starts_with(r#"{"crv":"P-256","kty":"EC","x":""#));
        assert_eq!(jwk.thumbprint(), b64url(&sha256(json.as_bytes())));
    }

    #[test]
    fn jwk_rejects_private_and_extra_members() {
        let mut v = TestKey::new().jwk();
        PublicJwk::from_value(&v).unwrap();
        v["d"] = "AAAA".into();
        assert!(PublicJwk::from_value(&v).is_err());
        let mut v = TestKey::new().jwk();
        v["x"] = b64url(&[0u8; 32]).into();
        assert!(PublicJwk::from_value(&v).is_err(), "not on the curve");
    }

    #[test]
    fn full_verification_and_negative_cases() {
        let v = DpopVerifier::new(Duration::from_secs(60)).unwrap();
        let key = TestKey::new();
        let htu = expected_htu(ORIGIN, "/api/v1/devices/token");
        let req = DpopRequest {
            method: "POST",
            htu: &htu,
            access_token: None,
        };

        // No nonce -> use_dpop_nonce with a fresh one.
        let mut c = claims("", &jti());
        c.as_object_mut().unwrap().remove("nonce");
        let nonce = match v.verify(&key.proof(&c), &req, now()) {
            Err(AuthError::UseDpopNonce { nonce }) => nonce,
            other => panic!("{other:?}"),
        };
        let good = key.proof(&claims(&nonce, &jti()));
        let p = v.verify(&good, &req, now()).unwrap();
        assert_eq!(
            p.jkt,
            PublicJwk::from_value(&key.jwk()).unwrap().thumbprint()
        );
        assert!(
            matches!(
                v.verify(&good, &req, now()),
                Err(AuthError::InvalidDpopProof(_))
            ),
            "replay"
        );

        // Wrong htu, wrong method, stale iat, bad signature.
        let mut c = claims(&nonce, &jti());
        c["htu"] = format!("{ORIGIN}/api/v1/devices/pair").into();
        assert!(matches!(
            v.verify(&key.proof(&c), &req, now()),
            Err(AuthError::InvalidDpopProof(_))
        ));
        let mut c = claims(&nonce, &jti());
        c["htm"] = "GET".into();
        assert!(matches!(
            v.verify(&key.proof(&c), &req, now()),
            Err(AuthError::InvalidDpopProof(_))
        ));
        let mut c = claims(&nonce, &jti());
        c["iat"] = (now().as_unix_secs() - 61).into();
        assert!(matches!(
            v.verify(&key.proof(&c), &req, now()),
            Err(AuthError::InvalidDpopProof(_))
        ));
        let other = TestKey::new();
        let forged = other.sign(
            &serde_json::json!({"typ": "dpop+jwt", "alg": "ES256", "jwk": key.jwk()}),
            &claims(&nonce, &jti()),
        );
        assert!(matches!(
            v.verify(&forged, &req, now()),
            Err(AuthError::InvalidDpopProof(_))
        ));

        // Host case and default port are normalised.
        let mut c = claims(&nonce, &jti());
        c["htu"] = "HTTPS://Photos.Example.ORG:443/api/v1/devices/token".into();
        v.verify(&key.proof(&c), &req, now()).unwrap();

        // ath is required with an access token.
        let req_tok = DpopRequest {
            access_token: Some("gat_x"),
            ..req
        };
        assert!(matches!(
            v.verify(&key.proof(&claims(&nonce, &jti())), &req_tok, now()),
            Err(AuthError::InvalidDpopProof(_))
        ));
        let mut c = claims(&nonce, &jti());
        c["ath"] = ath("gat_x").into();
        v.verify(&key.proof(&c), &req_tok, now()).unwrap();
    }

    #[test]
    fn check_does_not_record_and_commit_catches_replays() {
        let v = DpopVerifier::new(Duration::from_secs(60)).unwrap();
        let key = TestKey::new();
        let htu = expected_htu(ORIGIN, "/api/v1/devices/token");
        let req = DpopRequest {
            method: "POST",
            htu: &htu,
            access_token: None,
        };
        let nonce = v.current_nonce(now()).unwrap();
        let proof = key.proof(&claims(&nonce, &jti()));

        // Checking alone leaves no trace: an unauthenticated caller cannot fill the cache.
        let p = v.check(&proof, &req, now()).unwrap();
        v.check(&proof, &req, now()).unwrap();
        assert!(v.replay.is_empty());
        // Two concurrent requests with one proof: only the first commit wins.
        let p2 = v.check(&proof, &req, now()).unwrap();
        v.commit(&p, now()).unwrap();
        assert!(matches!(
            v.commit(&p2, now()),
            Err(AuthError::InvalidDpopProof(_))
        ));
        assert!(matches!(
            v.check(&proof, &req, now()),
            Err(AuthError::InvalidDpopProof(_))
        ));
    }

    #[test]
    fn replays_are_remembered_while_iat_is_acceptable() {
        let skew = Duration::from_secs(60);
        let v = DpopVerifier::new(skew).unwrap();
        let key = TestKey::new();
        let htu = expected_htu(ORIGIN, "/api/v1/devices/token");
        let req = DpopRequest {
            method: "POST",
            htu: &htu,
            access_token: None,
        };
        // A proof dated at the far end of the allowed skew ...
        let t0 = Timestamp::from_unix_ms(now().as_unix_ms() + 999);
        let mut c = claims(&v.current_nonce(t0).unwrap(), &jti());
        c["iat"] = (t0.as_unix_secs() + 60).into();
        let proof = key.proof(&c);
        v.verify(&proof, &req, t0).unwrap();
        // ... stays acceptable by `iat` until `iat + skew`; the replay must fail throughout.
        let mut t = t0;
        let end = Timestamp::from_unix_secs(t0.as_unix_secs() + 121);
        while t < end {
            assert!(
                matches!(
                    v.check(&proof, &req, t),
                    Err(AuthError::InvalidDpopProof(_) | AuthError::UseDpopNonce { .. })
                ),
                "replay accepted at {t:?}"
            );
            t = t.saturating_add(Duration::from_millis(250));
        }
    }

    #[test]
    fn extreme_iat_and_crit_are_rejected_without_panicking() {
        let v = DpopVerifier::new(Duration::from_secs(60)).unwrap();
        let key = TestKey::new();
        let htu = expected_htu(ORIGIN, "/api/v1/devices/token");
        let req = DpopRequest {
            method: "POST",
            htu: &htu,
            access_token: None,
        };
        let nonce = v.current_nonce(now()).unwrap();
        for iat in [i64::MIN, i64::MAX] {
            let mut c = claims(&nonce, &jti());
            c["iat"] = iat.into();
            assert!(matches!(
                v.verify(&key.proof(&c), &req, now()),
                Err(AuthError::InvalidDpopProof(_))
            ));
        }
        let crit = key.sign(
            &serde_json::json!({"typ": "dpop+jwt", "alg": "ES256", "jwk": key.jwk(), "crit": ["x"], "x": 1}),
            &claims(&nonce, &jti()),
        );
        assert!(matches!(
            v.verify(&crit, &req, now()),
            Err(AuthError::InvalidDpopProof(_))
        ));
    }

    #[test]
    fn nonces_roll_over_and_do_not_survive_a_restart() {
        let a = NonceIssuer::new().unwrap();
        let n = a.current(now()).unwrap();
        assert!(a.is_valid(&n, now()));
        assert!(a.is_valid(&n, now().saturating_add(Duration::from_secs(300))));
        assert!(!a.is_valid(&n, now().saturating_add(Duration::from_secs(600))));
        let restarted = NonceIssuer::new().unwrap();
        assert!(!restarted.is_valid(&n, now()));
        assert!(!a.is_valid("garbage", now()));
    }

    #[test]
    fn htu_normalisation() {
        assert_eq!(
            expected_htu("https://Photos.example.org:443", "/api/v1/uploads/%D0%90"),
            "https://photos.example.org/api/v1/uploads/%D0%90"
        );
        assert_eq!(expected_htu("https://h:8443/", "/a"), "https://h:8443/a");
    }
}
