//! `docs/PROTOCOL.md` cannot drift from the server: its marked examples deserialise
//! into the real wire types without unknown fields, its pairing codes and `jti` values
//! pass the server's own validators, its key is a valid P-256 JWK, and every route it
//! names is served (per the route catalogue the router is tested against).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use gallery_types::api::catalog::{HttpMethod, routes};
use gallery_types::api::{account, devices, sync, uploads};

const DOC: &str = include_str!("../../../docs/PROTOCOL.md");

/// `(type name, block body)` of every `<!-- dto: T -->` marked code block.
fn marked_blocks() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut lines = DOC.lines().peekable();
    while let Some(line) = lines.next() {
        let Some(name) = line
            .trim()
            .strip_prefix("<!-- dto:")
            .and_then(|r| r.strip_suffix("-->"))
        else {
            continue;
        };
        let fence = lines.next().expect("a code block follows the marker");
        assert!(
            fence.starts_with("```"),
            "marker {name} not followed by a code block"
        );
        let http = fence.trim() == "```http";
        let mut body = Vec::new();
        for l in lines.by_ref() {
            if l.starts_with("```") {
                break;
            }
            body.push(l);
        }
        let text = if http {
            // Headers, a blank line, then the JSON body.
            let pos = body
                .iter()
                .position(|l| l.trim().is_empty())
                .expect("http example with a body");
            body[pos + 1..].join("\n")
        } else {
            body.join("\n")
        };
        out.push((name.trim().to_owned(), text));
    }
    out
}

/// Every key of `doc` exists in `full` with an equal value (numbers approximately).
fn subset(doc: &Value, full: &Value, path: &str) {
    match (doc, full) {
        (Value::Object(d), Value::Object(f)) => {
            for (k, v) in d {
                let fv = f
                    .get(k)
                    .unwrap_or_else(|| panic!("{path}.{k}: not a field of the wire type"));
                subset(v, fv, &format!("{path}.{k}"));
            }
        }
        (Value::Array(d), Value::Array(f)) => {
            assert_eq!(d.len(), f.len(), "{path}: array length");
            for (i, (a, b)) in d.iter().zip(f).enumerate() {
                subset(a, b, &format!("{path}[{i}]"));
            }
        }
        (Value::Number(a), Value::Number(b)) => {
            let (a, b) = (a.as_f64().unwrap(), b.as_f64().unwrap());
            assert!((a - b).abs() < 1e-6, "{path}: {a} != {b}");
        }
        (a, b) => assert_eq!(a, b, "{path}"),
    }
}

fn check<T: DeserializeOwned + Serialize>(name: &str, text: &str) -> T {
    let doc: Value = serde_json::from_str(text)
        .unwrap_or_else(|e| panic!("{name}: example is not JSON: {e}\n{text}"));
    let parsed: T = serde_json::from_value(doc.clone())
        .unwrap_or_else(|e| panic!("{name}: example does not deserialise: {e}\n{text}"));
    let full = serde_json::to_value(&parsed).unwrap();
    subset(&doc, &full, name);
    parsed
}

#[test]
fn marked_examples_match_the_wire_types() {
    let blocks = marked_blocks();
    let mut seen = Vec::new();
    for (name, text) in &blocks {
        match name.as_str() {
            "PairingResponse" => {
                check::<account::PairingResponse>(name, text);
            }
            "PairDeviceRequest" => {
                let r = check::<devices::PairDeviceRequest>(name, text);
                gallery_auth::dpop::PublicJwk::from_wire(&r.public_key_jwk)
                    .expect("the example key is a valid P-256 point");
                assert_pairing_code(&r.code);
            }
            "PairDeviceResponse" => {
                check::<devices::PairDeviceResponse>(name, text);
            }
            "DeviceTokenResponse" => {
                check::<devices::DeviceTokenResponse>(name, text);
            }
            "UploadCheckRequest" => {
                check::<uploads::UploadCheckRequest>(name, text);
            }
            "UploadCheckResponse" => {
                check::<uploads::UploadCheckResponse>(name, text);
            }
            "CreateUploadRequest" => {
                let r = check::<uploads::CreateUploadRequest>(name, text);
                gallery_library::ingest::uploads::validate_client_meta(&r.client_meta)
                    .expect("the example client_meta passes the server's validation");
            }
            "FinishUploadResponse" => {
                check::<uploads::FinishUploadResponse>(name, text);
            }
            "SyncStateResponse" => {
                check::<sync::SyncStateResponse>(name, text);
            }
            "SyncAssetsRequest" => {
                let r = check::<sync::SyncAssetsRequest>(name, text);
                for a in &r.assets {
                    assert_eq!(
                        gallery_library::sync::delta::validate(a),
                        None,
                        "the example item {} passes the server's validation",
                        a.local_id
                    );
                }
            }
            "SyncAssetsResponse" => {
                check::<sync::SyncAssetsResponse>(name, text);
            }
            "ReferenceFaceResponse" => {
                check::<sync::ReferenceFaceResponse>(name, text);
            }
            "ContactMatchesResponse" => {
                check::<sync::ContactMatchesResponse>(name, text);
            }
            other => panic!("unknown dto marker {other}: add it to this test"),
        }
        seen.push(name.as_str());
    }
    for required in [
        "PairDeviceRequest",
        "SyncAssetsRequest",
        "SyncAssetsResponse",
        "CreateUploadRequest",
    ] {
        assert!(seen.contains(&required), "{required} example is missing");
    }
}

fn assert_pairing_code(code: &str) {
    let n = gallery_auth::crypto::normalize_code(code)
        .unwrap_or_else(|| panic!("pairing code {code:?} is not base32"));
    assert_eq!(n.len(), 26, "pairing code {code:?}: 26 characters");
    let raw = gallery_auth::crypto::base32_decode(&n)
        .unwrap_or_else(|| panic!("pairing code {code:?} does not decode"));
    assert_eq!(raw.len(), 16, "pairing code {code:?}: 128 bits");
}

/// Values of `"key": "<value>"` in the document.
fn string_values<'a>(key: &str) -> Vec<&'a str> {
    let pat = format!("\"{key}\": \"");
    let mut out = Vec::new();
    let mut rest = DOC;
    while let Some(i) = rest.find(&pat) {
        rest = &rest[i + pat.len()..];
        let end = rest.find('"').unwrap();
        out.push(&rest[..end]);
    }
    out
}

#[test]
fn pairing_codes_and_jti_are_valid_for_the_server() {
    // `"code": "..."` is the error envelope's placeholder, not a pairing code.
    let mut codes: Vec<&str> = string_values("code")
        .into_iter()
        .filter(|c| *c != "...")
        .collect();
    let mut rest = DOC;
    while let Some(i) = rest.find("&code=") {
        rest = &rest[i + 6..];
        let end = rest
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(rest.len());
        // `&code=<code>` is the payload template.
        if end > 0 {
            codes.push(&rest[..end]);
        }
    }
    assert!(codes.len() >= 3, "{codes:?}");
    for c in codes {
        assert_pairing_code(c);
    }
    let jtis = string_values("jti");
    assert!(!jtis.is_empty());
    for j in jtis {
        assert!(
            gallery_auth::dpop::valid_jti(j),
            "jti {j:?} is rejected by the server"
        );
    }
}

fn method_of(s: &str) -> Option<HttpMethod> {
    Some(match s {
        "GET" => HttpMethod::Get,
        "HEAD" => HttpMethod::Head,
        "POST" => HttpMethod::Post,
        "PUT" => HttpMethod::Put,
        "PATCH" => HttpMethod::Patch,
        "DELETE" => HttpMethod::Delete,
        _ => return None,
    })
}

fn path_matches(doc: &str, catalog: &str) -> bool {
    let d: Vec<&str> = doc.trim_end_matches('/').split('/').collect();
    let c: Vec<&str> = catalog.split('/').collect();
    d.len() == c.len()
        && d.iter()
            .zip(&c)
            .all(|(a, b)| a == b || (b.starts_with('{') && b.ends_with('}')))
}

#[test]
fn every_named_route_is_served() {
    let catalog = routes();
    let mut checked = 0;
    for span in DOC.split('`').skip(1).step_by(2) {
        let Some((m, rest)) = span.split_once(' ') else {
            continue;
        };
        let Some(method) = method_of(m) else {
            continue;
        };
        if !rest.starts_with('/') {
            continue;
        }
        let path = rest
            .split(['?', ' '])
            .next()
            .unwrap()
            .trim_start_matches("/api/v1");
        assert!(
            catalog
                .iter()
                .any(|r| r.method == method && path_matches(path, r.path)),
            "PROTOCOL.md names `{m} {path}`, which the server does not serve"
        );
        checked += 1;
    }
    assert!(checked >= 10, "only {checked} routes found");
    // HEAD /uploads/{id} answers 200 (follow-up 3).
    let head = catalog
        .iter()
        .find(|r| r.method == HttpMethod::Head && r.path == "/uploads/{id}")
        .unwrap();
    assert_eq!(head.status, 200);
}
