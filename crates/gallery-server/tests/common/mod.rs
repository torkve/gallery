//! Test clients for the auth flows: a browser with a cookie jar, a minimal software
//! WebAuthn authenticator (ES256, `none` attestation, discoverable credentials) and a
//! DPoP device client.

#![allow(dead_code)]

use axum::body::Body;
use axum::http::Request;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use gallery_server::testing::{TEST_ORIGIN, TestApp, TestResponse, browser_request};

pub fn b64(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

pub fn unb64(s: &str) -> Vec<u8> {
    URL_SAFE_NO_PAD.decode(s).expect("base64url")
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("getrandom");
    b
}

pub fn new_key() -> SigningKey {
    loop {
        if let Ok(k) = SigningKey::from_slice(&random::<32>()) {
            return k;
        }
    }
}

fn coords(key: &SigningKey) -> ([u8; 32], [u8; 32]) {
    let p = key.verifying_key().to_sec1_point(false);
    let b = p.as_bytes();
    let mut x = [0u8; 32];
    let mut y = [0u8; 32];
    x.copy_from_slice(&b[1..33]);
    y.copy_from_slice(&b[33..65]);
    (x, y)
}

/// The value of `name` in a `Set-Cookie` header.
pub fn set_cookie_value(r: &TestResponse, name: &str) -> Option<String> {
    r.headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split(';').next())
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_owned())
}

/// A browser: CSRF headers on every request and the `__Host-gallery` cookie.
pub struct Browser<'a> {
    pub app: &'a TestApp,
    pub cookie: Option<String>,
}

impl<'a> Browser<'a> {
    pub fn new(app: &'a TestApp) -> Self {
        Self { app, cookie: None }
    }

    pub async fn send(&mut self, method: &str, path: &str, body: Option<&Value>) -> TestResponse {
        let mut b = browser_request(method, path);
        if let Some(c) = &self.cookie {
            b = b.header("cookie", format!("__Host-gallery={c}"));
        }
        let req = match body {
            Some(v) => b
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(v).unwrap())),
            None => b.body(Body::empty()),
        }
        .unwrap();
        let r = self.app.send(req).await;
        if let Some(v) = set_cookie_value(&r, "__Host-gallery") {
            self.cookie = (!v.is_empty()).then_some(v);
        }
        r
    }

    pub async fn get(&mut self, path: &str) -> TestResponse {
        self.send("GET", path, None).await
    }

    pub async fn post(&mut self, path: &str, body: &Value) -> TestResponse {
        self.send("POST", path, Some(body)).await
    }
}

fn cbor_bytes(out: &mut Vec<u8>, data: &[u8]) {
    let n = data.len();
    if n < 24 {
        out.push(0x40 | n as u8);
    } else if n < 256 {
        out.extend_from_slice(&[0x58, n as u8]);
    } else {
        out.push(0x59);
        out.extend_from_slice(&(n as u16).to_be_bytes());
    }
    out.extend_from_slice(data);
}

fn cbor_text(out: &mut Vec<u8>, s: &str) {
    assert!(s.len() < 24);
    out.push(0x60 | s.len() as u8);
    out.extend_from_slice(s.as_bytes());
}

pub struct SoftCredential {
    pub id: Vec<u8>,
    pub key: SigningKey,
    pub user_handle: Vec<u8>,
    pub counter: u32,
}

/// A software authenticator that always performs user verification.
pub struct SoftAuthenticator {
    pub origin: String,
    pub creds: Vec<SoftCredential>,
}

impl SoftAuthenticator {
    pub fn new() -> Self {
        Self {
            origin: TEST_ORIGIN.to_owned(),
            creds: Vec::new(),
        }
    }

    fn client_data(&self, kind: &str, challenge: &str) -> Vec<u8> {
        json!({"type": kind, "challenge": challenge, "origin": self.origin, "crossOrigin": false})
            .to_string()
            .into_bytes()
    }

    /// `navigator.credentials.create()` for the L3 JSON `options`.
    pub fn register(&mut self, options: &Value) -> Value {
        let rp_id = options["rp"]["id"].as_str().expect("rp.id");
        let challenge = options["challenge"].as_str().expect("challenge");
        let user_handle = unb64(options["user"]["id"].as_str().expect("user.id"));
        let key = new_key();
        let id = random::<16>().to_vec();
        let (x, y) = coords(&key);

        let mut cose = vec![0xa5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21];
        cbor_bytes(&mut cose, &x);
        cose.push(0x22);
        cbor_bytes(&mut cose, &y);

        let mut auth_data = sha256(rp_id.as_bytes()).to_vec();
        auth_data.push(0x01 | 0x04 | 0x40); // UP | UV | AT
        auth_data.extend_from_slice(&0u32.to_be_bytes());
        auth_data.extend_from_slice(&[0u8; 16]);
        auth_data.extend_from_slice(&(id.len() as u16).to_be_bytes());
        auth_data.extend_from_slice(&id);
        auth_data.extend_from_slice(&cose);

        let mut att = vec![0xa3];
        cbor_text(&mut att, "fmt");
        cbor_text(&mut att, "none");
        cbor_text(&mut att, "attStmt");
        att.push(0xa0);
        cbor_text(&mut att, "authData");
        cbor_bytes(&mut att, &auth_data);

        let client_data = self.client_data("webauthn.create", challenge);
        self.creds.push(SoftCredential {
            id: id.clone(),
            key,
            user_handle,
            counter: 0,
        });
        json!({
            "id": b64(&id), "rawId": b64(&id), "type": "public-key",
            "response": {"attestationObject": b64(&att), "clientDataJSON": b64(&client_data), "transports": ["internal"]},
            "clientExtensionResults": {}
        })
    }

    /// `navigator.credentials.get()` for the L3 JSON `options`, using credential
    /// `index` (or the first allowed one).
    pub fn assert(&mut self, options: &Value, index: Option<usize>) -> Value {
        let rp_id = options["rpId"].as_str().expect("rpId");
        let challenge = options["challenge"].as_str().expect("challenge");
        let allowed: Vec<Vec<u8>> = options["allowCredentials"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|c| c["id"].as_str())
                    .map(unb64)
                    .collect()
            })
            .unwrap_or_default();
        let i = index.unwrap_or_else(|| {
            self.creds
                .iter()
                .position(|c| allowed.is_empty() || allowed.contains(&c.id))
                .expect("a usable credential")
        });
        let client_data = self.client_data("webauthn.get", challenge);
        let cred = &mut self.creds[i];
        cred.counter += 1;
        let mut auth_data = sha256(rp_id.as_bytes()).to_vec();
        auth_data.push(0x01 | 0x04);
        auth_data.extend_from_slice(&cred.counter.to_be_bytes());
        let mut signed = auth_data.clone();
        signed.extend_from_slice(&sha256(&client_data));
        let sig: Signature = cred.key.sign(&signed);
        json!({
            "id": b64(&cred.id), "rawId": b64(&cred.id), "type": "public-key",
            "response": {
                "authenticatorData": b64(&auth_data), "clientDataJSON": b64(&client_data),
                "signature": b64(sig.to_der().as_bytes()), "userHandle": b64(&cred.user_handle)
            },
            "clientExtensionResults": {}
        })
    }
}

/// A paired phone: P-256 key, last nonce, access token.
pub struct Device {
    pub key: SigningKey,
    pub nonce: Option<String>,
    pub token: Option<String>,
}

impl Device {
    pub fn new() -> Self {
        Self {
            key: new_key(),
            nonce: None,
            token: None,
        }
    }

    pub fn jwk(&self) -> Value {
        let (x, y) = coords(&self.key);
        json!({"kty": "EC", "crv": "P-256", "x": b64(&x), "y": b64(&y)})
    }

    pub fn jti() -> String {
        b64(&random::<16>())
    }

    /// Signs `claims` with this key, embedding `jwk` (normally the own key).
    pub fn sign(&self, jwk: &Value, claims: &Value) -> String {
        let header = json!({"typ": "dpop+jwt", "alg": "ES256", "jwk": jwk});
        let input = format!(
            "{}.{}",
            b64(header.to_string().as_bytes()),
            b64(claims.to_string().as_bytes())
        );
        let sig: Signature = self.key.sign(input.as_bytes());
        format!("{input}.{}", b64(&sig.to_bytes()))
    }

    /// Standard claims for `method path` at the app's current time (`htu` without the
    /// query string).
    pub fn claims(&self, app: &TestApp, method: &str, path: &str) -> Value {
        let path = path.split('?').next().unwrap_or(path);
        let mut c = json!({
            "jti": Self::jti(), "htm": method, "htu": format!("{TEST_ORIGIN}{path}"),
            "iat": app.now().as_unix_secs(),
        });
        if let Some(n) = &self.nonce {
            c["nonce"] = n.clone().into();
        }
        if let Some(t) = &self.token {
            c["ath"] = b64(&sha256(t.as_bytes())).into();
        }
        c
    }

    pub fn proof(&self, app: &TestApp, method: &str, path: &str) -> String {
        self.sign(&self.jwk(), &self.claims(app, method, path))
    }

    /// Sends a request with `proof` (and the access token, if any); records the
    /// returned nonce.
    pub async fn send_with(
        &mut self,
        app: &TestApp,
        method: &str,
        path: &str,
        proof: String,
        body: Option<&Value>,
    ) -> TestResponse {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header("dpop", proof);
        if let Some(t) = &self.token {
            b = b.header("authorization", format!("DPoP {t}"));
        }
        let req = match body {
            Some(v) => b
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(v).unwrap())),
            None => b.body(Body::empty()),
        }
        .unwrap();
        let r = app.send(req).await;
        if let Some(n) = r.header("dpop-nonce") {
            self.nonce = Some(n.to_owned());
        }
        r
    }

    pub async fn send(
        &mut self,
        app: &TestApp,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> TestResponse {
        let proof = self.proof(app, method, path);
        self.send_with(app, method, path, proof, body).await
    }
}

/// Completes first-run setup with a password + TOTP admin; returns the browser
/// (logged in) and the TOTP secret.
pub async fn setup_password_admin<'a>(
    app: &'a TestApp,
    username: &str,
    password: &str,
) -> (Browser<'a>, Vec<u8>) {
    let token = app
        .state()
        .auth()
        .service()
        .ensure_setup_token()
        .await
        .unwrap()
        .expect("setup required");
    let mut b = Browser::new(app);
    let r = b
        .post(
            "/api/v1/auth/setup/begin",
            &json!({"setup_token": token, "username": username, "display_name": "Admin", "method": "password"}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let v: Value = r.json();
    let secret = data_encoding_base32(v["totp"]["secret"].as_str().unwrap());
    let code = totp_now(app, &secret);
    let r = b
        .post(
            "/api/v1/auth/setup",
            &json!({"setup_token": token, "ceremony_id": v["ceremony_id"],
                    "proof": {"method": "password", "password": password, "totp_code": code}}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert!(b.cookie.is_some());
    (b, secret)
}

pub fn data_encoding_base32(s: &str) -> Vec<u8> {
    gallery_auth::crypto::base32_decode(s).expect("base32 secret")
}

pub fn totp_now(app: &TestApp, secret: &[u8]) -> String {
    gallery_auth::totp::code(secret, gallery_auth::totp::step_at(app.now())).unwrap()
}

/// Password + TOTP login in a fresh browser (or `b`, keeping its cookie).
pub async fn login_password(
    b: &mut Browser<'_>,
    username: &str,
    password: &str,
    secret: &[u8],
) -> TestResponse {
    let r = b
        .post(
            "/api/v1/auth/password/login",
            &json!({"username": username, "password": password}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let v: Value = r.json();
    assert_eq!(v["status"], "second_factor_required");
    let code = totp_now(b.app, secret);
    b.post(
        "/api/v1/auth/totp/verify",
        &json!({"login_ticket": v["login_ticket"], "code": code}),
    )
    .await
}
