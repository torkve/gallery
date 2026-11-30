//! The embedded web client: content types, ETags, SPA fallback, security headers,
//! and static checks of the client sources (CSP-safe HTML/JS, no markup sinks).

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, StatusCode};

use gallery_server::testing::{TestApp, TestResponse, browser_request};
use gallery_server::web::{asset_paths, content_type};
use gallery_types::api::ErrorCode;

fn web_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web")
}

async fn get_with(app: &TestApp, path: &str, headers: &[(&str, &str)]) -> TestResponse {
    let mut b = Request::get(path);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    app.send(b.body(Body::empty()).unwrap()).await
}

fn assert_csp(r: &TestResponse) {
    let csp = r.header("content-security-policy").expect("CSP header");
    assert!(csp.contains("default-src 'self'"), "{csp}");
    assert!(
        csp.contains("script-src 'self'") && !csp.contains("unsafe-inline"),
        "{csp}"
    );
    assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let p = entry.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn rel(path: &Path) -> String {
    path.strip_prefix(web_dir())
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/")
}

#[tokio::test]
async fn index_is_served_with_csp_etag_and_revalidation() {
    let app = TestApp::new();
    let r = app.get("/").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.header("content-type"), Some("text/html; charset=utf-8"));
    assert_eq!(r.header("cache-control"), Some("no-cache"));
    assert_csp(&r);
    let etag = r.header("etag").expect("etag").to_owned();
    assert!(
        etag.starts_with('"') && etag.ends_with('"') && etag.len() == 34,
        "{etag}"
    );
    let body = String::from_utf8(r.body.to_vec()).unwrap();
    assert!(body.contains("<script type=\"module\" src=\"/app.js\"></script>"));

    let r = get_with(&app, "/", &[("if-none-match", &etag)]).await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);
    assert!(r.body.is_empty());
    assert_eq!(r.header("etag"), Some(etag.as_str()));

    let weak = format!("\"0000\", W/{etag}");
    let r = get_with(&app, "/index.html", &[("if-none-match", &weak)]).await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);

    let r = get_with(&app, "/", &[("if-none-match", "\"different\"")]).await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn assets_have_explicit_types() {
    let app = TestApp::new();
    for (path, ty) in [
        ("/app.js", "text/javascript; charset=utf-8"),
        ("/sw.js", "text/javascript; charset=utf-8"),
        ("/js/core/router.js", "text/javascript; charset=utf-8"),
        ("/css/app.css", "text/css; charset=utf-8"),
        ("/manifest.webmanifest", "application/manifest+json"),
        ("/icons/icon.svg", "image/svg+xml"),
    ] {
        let r = app.get(path).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
        assert_eq!(r.header("content-type"), Some(ty), "{path}");
        assert!(r.header("etag").is_some(), "{path}");
        assert_eq!(r.header("cache-control"), Some("no-cache"), "{path}");
        assert_csp(&r);
    }
}

#[tokio::test]
async fn every_web_file_is_embedded_and_served_byte_for_byte() {
    let app = TestApp::new();
    let embedded = asset_paths();
    let mut checked = 0;
    for path in files_under(&web_dir()) {
        let rel = rel(&path);
        if rel == "README.md" {
            assert!(!embedded.contains(&rel), "README.md must not be embedded");
            continue;
        }
        let ty = content_type(&rel).unwrap_or_else(|| {
            panic!("{rel}: no content type; add it to web::content_type or remove the file")
        });
        let url = format!("/{rel}");
        let r = app.get(&url).await;
        if rel.starts_with("mock/") && !cfg!(debug_assertions) {
            // Release builds ship no mock mode (also unit-tested in web.rs).
            assert_eq!(r.status, StatusCode::NOT_FOUND, "{url}");
            continue;
        }
        assert_eq!(r.status, StatusCode::OK, "{url}");
        assert_eq!(r.header("content-type"), Some(ty), "{url}");
        assert_eq!(
            r.body.as_ref(),
            std::fs::read(&path).unwrap().as_slice(),
            "{url}"
        );
        if rel.starts_with("mock/") {
            // Mock mode is development-only and not part of the release embed.
            assert!(!embedded.contains(&rel), "{rel} must not be in WebAssets");
        } else {
            assert!(embedded.contains(&rel), "{rel} missing from WebAssets");
        }
        checked += 1;
    }
    assert!(checked > 30, "only {checked} files checked");
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn debug_builds_serve_the_api_examples_to_the_mock() {
    let app = TestApp::new();
    let r = app
        .get("/mock/api-examples/get_auth_state.response.json")
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.header("content-type"), Some("application/json"));
    let v: serde_json::Value = r.json();
    assert!(v.get("setup_required").is_some());
    let r = app.get("/mock/api-examples/../../Cargo.toml").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn spa_fallback_only_for_html_navigations() {
    let app = TestApp::new();
    let index = app.get("/").await;
    for path in [
        "/settings/security",
        "/admin/users",
        "/events/12",
        "/people/%D0%90%D0%BD%D0%BD%D0%B0",
    ] {
        let r = get_with(
            &app,
            path,
            &[("accept", "text/html,application/xhtml+xml,*/*;q=0.8")],
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
        assert_eq!(r.header("content-type"), Some("text/html; charset=utf-8"));
        assert_eq!(r.body, index.body, "{path}");
        assert_csp(&r);
    }
    // Not a navigation: plain 404 envelope.
    let r = app.get("/settings/security").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.error_code(), ErrorCode::NotFound);
    // A missing file (has an extension) is never answered with HTML.
    let r = get_with(&app, "/js/core/missing.js", &[("accept", "text/html")]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(
        r.header("content-type")
            .unwrap()
            .starts_with("application/json")
    );
}

#[tokio::test]
async fn api_paths_never_fall_back_to_the_client() {
    let app = TestApp::new();
    for path in ["/api", "/api/", "/api/v2/media", "/api/v1/nope"] {
        let r = get_with(&app, path, &[("accept", "text/html")]).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(r.error_code(), ErrorCode::NotFound, "{path}");
    }
}

#[tokio::test]
async fn traversal_and_hidden_paths_are_not_served() {
    let app = TestApp::new();
    for path in [
        "/../Cargo.toml",
        "/js/../../Cargo.toml",
        "/%2e%2e/Cargo.toml",
        "/js/%2e%2e/%2e%2e/Cargo.toml",
        "/.git/config",
        "/README.md",
        "/js//core/api.js",
        "/mock/../../Cargo.toml",
    ] {
        let r = get_with(&app, path, &[("accept", "text/html")]).await;
        let body = String::from_utf8_lossy(&r.body);
        assert!(
            !body.contains("[workspace]") && !body.contains("[package]"),
            "{path} leaked a file"
        );
        if r.status == StatusCode::OK {
            // Only the SPA entry point may come back.
            assert_eq!(
                r.header("content-type"),
                Some("text/html; charset=utf-8"),
                "{path}"
            );
            assert!(body.contains("/app.js"), "{path}");
        }
    }
}

#[tokio::test]
async fn head_and_other_methods() {
    let app = TestApp::new();
    let r = app
        .send(Request::head("/app.js").body(Body::empty()).unwrap())
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.is_empty());
    assert_eq!(
        r.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );

    let r = app
        .send(
            browser_request("POST", "/settings")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(r.error_code(), ErrorCode::MethodNotAllowed);
    assert_eq!(r.header("allow"), Some("GET, HEAD"));
}

// ---- static checks of the client sources --------------------------------------

/// Index.html works under `default-src 'self'` without 'unsafe-inline': no inline
/// scripts, styles, style attributes or event-handler attributes.
#[test]
fn index_html_is_csp_clean() {
    let html = std::fs::read_to_string(web_dir().join("index.html")).unwrap();
    let lower = html.to_ascii_lowercase();
    assert!(!lower.contains("<style"), "inline <style>");
    assert!(!lower.contains(" style="), "style attribute");
    for (i, _) in lower.match_indices("<script") {
        let tag_end = lower[i..].find('>').unwrap() + i;
        assert!(
            lower[i..tag_end].contains(" src="),
            "inline <script> at byte {i}"
        );
    }
    let mut rest = lower.as_str();
    while let Some(pos) = rest.find(" on") {
        let after = &rest[pos + 3..];
        let name_len = after.bytes().take_while(u8::is_ascii_alphabetic).count();
        assert!(
            name_len == 0 || !after[name_len..].starts_with('='),
            "inline event handler attribute near {:?}",
            &after[..after.len().min(30)]
        );
        rest = after;
    }
}

/// The client never writes markup from strings and never evaluates code.
#[test]
fn client_javascript_avoids_markup_and_eval_sinks() {
    let forbidden = [
        ".innerHTML",
        ".outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "eval(",
        "new Function",
        "setAttribute('style'",
        "setAttribute(\"style\"",
        ".cssText",
        "createContextualFragment",
        "javascript:",
    ];
    let mut checked = 0;
    for path in files_under(&web_dir()) {
        if path.extension().and_then(|e| e.to_str()) != Some("js") {
            continue;
        }
        let rel = rel(&path);
        // Vendored third-party code (Leaflet) is exempt from house rules.
        if rel.starts_with("vendor/") {
            continue;
        }
        let src = std::fs::read_to_string(&path).unwrap();
        for (n, line) in src.lines().enumerate() {
            let code = line.trim_start();
            if code.starts_with("//") || code.starts_with('*') || code.starts_with("/*") {
                continue;
            }
            for f in forbidden {
                assert!(!line.contains(f), "{rel}:{}: uses {f}", n + 1);
            }
            // The SVG namespace URI is an identifier, not a fetched URL.
            let rest = line.replace("http://www.w3.org/2000/svg", "");
            assert!(
                !rest.contains("http://") && !rest.contains("https://"),
                "{rel}:{}: absolute URL (assets must be same-origin)",
                n + 1
            );
        }
        checked += 1;
    }
    assert!(checked > 20, "only {checked} files checked");
}

/// Every key of the English dictionary exists in Russian and vice versa.
#[test]
fn dictionaries_have_the_same_keys() {
    let keys = |file: &str| -> std::collections::BTreeSet<String> {
        std::fs::read_to_string(web_dir().join("js/i18n").join(file))
            .unwrap()
            .lines()
            .filter_map(|l| {
                let l = l.trim_start();
                let rest = l.strip_prefix('\'')?;
                let end = rest.find("':")?;
                Some(rest[..end].to_owned())
            })
            .collect()
    };
    let en = keys("en.js");
    let ru = keys("ru.js");
    assert!(en.len() > 100);
    let missing_ru: Vec<_> = en.difference(&ru).collect();
    let missing_en: Vec<_> = ru.difference(&en).collect();
    assert!(missing_ru.is_empty(), "missing in ru.js: {missing_ru:?}");
    assert!(missing_en.is_empty(), "missing in en.js: {missing_en:?}");
}
