//! Browser authentication flows over the in-process server with real (non-stub)
//! authentication: setup, passkeys, password + TOTP, recovery codes, sessions, CSRF,
//! rate limiting, admin user management and the audit log.

mod common;

use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use serde_json::{Value, json};

use common::{
    Browser, SoftAuthenticator, login_password, set_cookie_value, setup_password_admin, totp_now,
};
use gallery_server::testing::{TEST_ORIGIN, TestApp};
use gallery_types::api::ErrorCode;

const PASSWORD: &str = "correct horse battery staple";

fn real_app() -> TestApp {
    TestApp::with_config(|c| c.dev.insecure_stub_auth = false)
}

fn body(r: &gallery_server::testing::TestResponse) -> String {
    String::from_utf8_lossy(&r.body).into_owned()
}

#[tokio::test]
async fn first_run_setup_with_passkey_then_passwordless_login() {
    let app = real_app();
    let service = app.state().auth().service().clone();
    let token = service
        .ensure_setup_token()
        .await
        .unwrap()
        .expect("setup required");
    let mut b = Browser::new(&app);
    let s: Value = b.get("/api/v1/auth/state").await.json();
    assert_eq!(s["setup_required"], true);
    assert!(s["user"].is_null());

    // A wrong token is rejected uniformly.
    let r = b
        .post(
            "/api/v1/auth/setup/begin",
            &json!({"setup_token": "AAAA-BBBB", "username": "anna", "display_name": "Анна", "method": "passkey"}),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::InvalidSetupToken);

    let r = b
        .post(
            "/api/v1/auth/setup/begin",
            &json!({"setup_token": token.to_lowercase(), "username": "anna", "display_name": "Анна", "method": "passkey"}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let begin: Value = r.json();
    let options = &begin["passkey"];
    assert_eq!(options["authenticatorSelection"]["residentKey"], "required");
    assert_eq!(
        options["authenticatorSelection"]["userVerification"],
        "required"
    );
    assert_eq!(options["rp"]["id"], "gallery.test");

    let mut soft = SoftAuthenticator::new();
    let credential = soft.register(options);
    let finish = json!({"setup_token": token, "ceremony_id": begin["ceremony_id"],
                        "proof": {"method": "passkey", "credential": credential}});
    let r = b.post("/api/v1/auth/setup", &finish).await;
    assert_eq!(r.status, 200, "{}", body(&r));
    assert_eq!(r.json::<Value>()["status"], "logged_in");
    let set_cookie = r.header("set-cookie").unwrap().to_owned();
    for attr in [
        "__Host-gallery=gs_",
        "Secure",
        "HttpOnly",
        "SameSite=Lax",
        "Path=/",
    ] {
        assert!(set_cookie.contains(attr), "{set_cookie}");
    }
    assert!(!set_cookie.contains("Domain"), "{set_cookie}");

    let s: Value = b.get("/api/v1/auth/state").await.json();
    assert_eq!(s["setup_required"], false);
    assert_eq!(s["user"]["username"], "anna");
    assert_eq!(s["user"]["role"], "admin");

    // The ceremony and the setup token are single use.
    let r = Browser::new(&app).post("/api/v1/auth/setup", &finish).await;
    assert_eq!(r.error_code(), ErrorCode::CeremonyExpired);
    let r = Browser::new(&app)
        .post(
            "/api/v1/auth/setup/begin",
            &json!({"setup_token": token, "username": "eve", "display_name": "Eve", "method": "passkey"}),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::InvalidSetupToken);
    assert_eq!(service.ensure_setup_token().await.unwrap(), None);

    // Passwordless (discoverable) login in a fresh browser.
    let mut b2 = Browser::new(&app);
    let begin: Value = b2
        .post("/api/v1/auth/passkey/login/begin", &json!({}))
        .await
        .json();
    assert!(
        begin["options"]["allowCredentials"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    assert_eq!(begin["options"]["userVerification"], "required");
    let assertion = soft.assert(&begin["options"], Some(0));
    let r = b2
        .post(
            "/api/v1/auth/passkey/login/finish",
            &json!({"ceremony_id": begin["ceremony_id"], "credential": assertion}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    assert!(b2.cookie.is_some());
    let acct: Value = b2.get("/api/v1/account").await.json();
    assert_eq!(acct["passkey_count"], 1);
    let keys: Value = b2.get("/api/v1/account/passkeys").await.json();
    assert!(keys["items"][0]["last_used_at"].is_string());

    // A regressed signature counter (cloned authenticator) is rejected and audited.
    soft.creds[0].counter = 0;
    let begin: Value = Browser::new(&app)
        .post("/api/v1/auth/passkey/login/begin", &json!({}))
        .await
        .json();
    let assertion = soft.assert(&begin["options"], Some(0));
    let r = Browser::new(&app)
        .post(
            "/api/v1/auth/passkey/login/finish",
            &json!({"ceremony_id": begin["ceremony_id"], "credential": assertion}),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::InvalidCredentials);
    let audit: Value = b2
        .get("/api/v1/admin/audit?action=passkey_counter_regression")
        .await
        .json();
    assert_eq!(audit["items"].as_array().unwrap().len(), 1);

    // A second passkey; the only passkey of a passkey-only account cannot be removed.
    let begin: Value = b2
        .post(
            "/api/v1/account/passkeys/begin",
            &json!({"name": "YubiKey"}),
        )
        .await
        .json();
    let excluded = begin["options"]["excludeCredentials"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(excluded, 1);
    let cred = soft.register(&begin["options"]);
    let r = b2
        .post(
            "/api/v1/account/passkeys",
            &json!({"ceremony_id": begin["ceremony_id"], "credential": cred}),
        )
        .await;
    assert_eq!(r.status, 201, "{}", body(&r));
    let second = r.json::<Value>()["id"].as_i64().unwrap();
    let r = b2
        .send(
            "DELETE",
            &format!("/api/v1/account/passkeys/{second}"),
            None,
        )
        .await;
    assert_eq!(r.status, 204);
    let first = keys["items"][0]["id"].as_i64().unwrap();
    let r = b2
        .send("DELETE", &format!("/api/v1/account/passkeys/{first}"), None)
        .await;
    assert_eq!(r.error_code(), ErrorCode::Conflict, "never the last factor");

    // Logout clears the cookie and site data; the session is gone.
    let old_cookie = b2.cookie.clone();
    let r = b2.post("/api/v1/auth/logout", &json!({})).await;
    assert_eq!(r.status, 204);
    assert_eq!(r.header("clear-site-data"), Some("\"cache\", \"storage\""));
    assert_eq!(set_cookie_value(&r, "__Host-gallery").as_deref(), Some(""));
    let mut stale = Browser::new(&app);
    stale.cookie = old_cookie;
    assert_eq!(
        stale.get("/api/v1/account").await.error_code(),
        ErrorCode::Unauthenticated
    );
}

#[tokio::test]
async fn password_totp_login_reuse_and_recovery_codes() {
    let app = real_app();
    let (mut admin, secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let acct: Value = admin.get("/api/v1/account").await.json();
    assert_eq!(acct["has_password"], true);
    assert_eq!(acct["totp_enabled"], true);

    // The setup code's time step cannot be used again.
    let mut b = Browser::new(&app);
    let r = login_password(&mut b, "anna", PASSWORD, &secret).await;
    assert_eq!(r.error_code(), ErrorCode::TotpReused);
    app.advance(Duration::from_secs(30));
    let r = login_password(&mut b, "ANNA", PASSWORD, &secret).await;
    assert_eq!(r.status, 200, "{}", body(&r));
    assert_eq!(r.json::<Value>()["user"]["username"], "anna");

    // Wrong password and unknown user answer identically.
    let wrong = b
        .post(
            "/api/v1/auth/password/login",
            &json!({"username": "anna", "password": "nope nope nope"}),
        )
        .await;
    let unknown = b
        .post(
            "/api/v1/auth/password/login",
            &json!({"username": "nobody", "password": "nope nope nope"}),
        )
        .await;
    assert_eq!(wrong.status, 401);
    assert_eq!(wrong.body, unknown.body);
    assert_eq!(wrong.error_code(), ErrorCode::InvalidCredentials);

    // A wrong code keeps the ticket; five burn it.
    let v: Value = b
        .post(
            "/api/v1/auth/password/login",
            &json!({"username": "anna", "password": PASSWORD}),
        )
        .await
        .json();
    assert_eq!(v["second_factor"], json!(["totp"]));
    let ticket = v["login_ticket"].clone();
    let r = b
        .post(
            "/api/v1/auth/totp/verify",
            &json!({"login_ticket": ticket, "code": "000000"}),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::TotpInvalid);

    // Recovery codes (recent re-authentication: the admin just set up).
    let r = admin
        .post("/api/v1/account/recovery-codes", &json!({}))
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let codes: Vec<String> = serde_json::from_value(r.json::<Value>()["codes"].clone()).unwrap();
    assert_eq!(codes.len(), 10);
    assert!(codes.iter().all(|c| c.len() == 19), "{codes:?}");
    let v: Value = b
        .post(
            "/api/v1/auth/password/login",
            &json!({"username": "anna", "password": PASSWORD}),
        )
        .await
        .json();
    assert_eq!(v["second_factor"], json!(["totp", "recovery_code"]));
    let r = b
        .post(
            "/api/v1/auth/totp/verify",
            &json!({"login_ticket": v["login_ticket"], "code": codes[0].to_lowercase(), "method": "recovery_code"}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let v: Value = b
        .post(
            "/api/v1/auth/password/login",
            &json!({"username": "anna", "password": PASSWORD}),
        )
        .await
        .json();
    let r = b
        .post(
            "/api/v1/auth/totp/verify",
            &json!({"login_ticket": v["login_ticket"], "code": codes[0], "method": "recovery_code"}),
        )
        .await;
    assert_eq!(
        r.error_code(),
        ErrorCode::InvalidCredentials,
        "used recovery code"
    );
    let acct: Value = admin.get("/api/v1/account").await.json();
    assert_eq!(acct["recovery_codes_remaining"], 9);

    // TOTP is the password's only second factor: it cannot be removed.
    let r = admin.send("DELETE", "/api/v1/account/totp", None).await;
    assert_eq!(r.error_code(), ErrorCode::Conflict);
}

#[tokio::test]
async fn sessions_expire_rotate_and_revoke() {
    let app = TestApp::with_config(|c| {
        c.dev.insecure_stub_auth = false;
        c.auth.session_idle_minutes = 60;
        c.auth.session_absolute_days = 1;
        c.auth.reauth_minutes = 10;
    });
    let (mut a, secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let first_cookie = a.cookie.clone().unwrap();

    // Re-authentication window.
    app.advance(Duration::from_secs(11 * 60));
    let r = a.post("/api/v1/account/totp/begin", &json!({})).await;
    assert_eq!(r.error_code(), ErrorCode::ReauthRequired);
    let r = a.post("/api/v1/account/devices/pairing", &json!({})).await;
    assert_eq!(r.error_code(), ErrorCode::ReauthRequired);
    let r = a
        .send(
            "PATCH",
            "/api/v1/account",
            Some(&json!({"new_password": "another long password"})),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::ReauthRequired);
    let sessions: Value = a.get("/api/v1/account/sessions").await.json();
    let session_id = sessions["items"][0]["id"].clone();

    // Logging in again with the cookie rotates the same session row.
    let r = login_password(&mut a, "anna", PASSWORD, &secret).await;
    assert_eq!(r.status, 200, "{}", body(&r));
    assert_ne!(a.cookie.as_deref(), Some(first_cookie.as_str()));
    // The rotated session keeps its absolute expiry, and so does the cookie.
    let cookie = r.header("set-cookie").unwrap();
    assert!(
        cookie.contains(&format!("Max-Age={};", 24 * 3600 - 11 * 60)),
        "{cookie}"
    );
    let sessions: Value = a.get("/api/v1/account/sessions").await.json();
    assert_eq!(sessions["items"].as_array().unwrap().len(), 1);
    assert_eq!(sessions["items"][0]["id"], session_id);
    assert_eq!(sessions["items"][0]["current"], true);
    let mut old = Browser::new(&app);
    old.cookie = Some(first_cookie);
    assert_eq!(
        old.get("/api/v1/account").await.status,
        401,
        "old token rotated out"
    );
    assert_eq!(
        a.post("/api/v1/account/totp/begin", &json!({}))
            .await
            .status,
        200
    );

    // A second session can be listed and revoked.
    app.advance(Duration::from_secs(30));
    let mut other = Browser::new(&app);
    assert_eq!(
        login_password(&mut other, "anna", PASSWORD, &secret)
            .await
            .status,
        200
    );
    let sessions: Value = a.get("/api/v1/account/sessions").await.json();
    let items = sessions["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let other_id = items.iter().find(|s| s["current"] == false).unwrap()["id"]
        .as_i64()
        .unwrap();
    assert_eq!(
        a.send(
            "DELETE",
            &format!("/api/v1/account/sessions/{other_id}"),
            None
        )
        .await
        .status,
        204
    );
    assert_eq!(other.get("/api/v1/account").await.status, 401);
    assert_eq!(
        a.send(
            "DELETE",
            &format!("/api/v1/account/sessions/{other_id}"),
            None
        )
        .await
        .status,
        404
    );

    // Idle expiry: activity extends the session, inactivity ends it.
    app.advance(Duration::from_secs(50 * 60));
    assert_eq!(a.get("/api/v1/account").await.status, 200);
    app.advance(Duration::from_secs(50 * 60));
    assert_eq!(a.get("/api/v1/account").await.status, 200);
    app.advance(Duration::from_secs(61 * 60));
    assert_eq!(a.get("/api/v1/account").await.status, 401, "idle expiry");

    // Absolute expiry, even with activity.
    app.advance(Duration::from_secs(30));
    let mut c = Browser::new(&app);
    assert_eq!(
        login_password(&mut c, "anna", PASSWORD, &secret)
            .await
            .status,
        200
    );
    for _ in 0..30 {
        app.advance(Duration::from_secs(50 * 60));
        if c.get("/api/v1/account").await.status != 200 {
            break;
        }
    }
    assert_eq!(
        c.get("/api/v1/account").await.status,
        401,
        "absolute expiry"
    );
}

#[tokio::test]
async fn csrf_checks_on_state_changes() {
    let app = real_app();
    let (mut a, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let cookie = format!("__Host-gallery={}", a.cookie.clone().unwrap());
    let login = serde_json::to_vec(&json!({"username": "anna", "password": "x"})).unwrap();
    let post = |headers: &[(&str, &str)], path: &str| {
        let mut b = Request::post(path).header("content-type", "application/json");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(Body::from(login.clone())).unwrap()
    };

    let cases: [(&[(&str, &str)], &str); 4] = [
        (&[], "no headers"),
        (&[("origin", TEST_ORIGIN)], "no X-Requested-With"),
        (&[("x-requested-with", "gallery")], "no Origin"),
        (
            &[
                ("x-requested-with", "gallery"),
                ("origin", "https://evil.example"),
            ],
            "foreign Origin",
        ),
    ];
    for (headers, what) in cases {
        let r = app.send(post(headers, "/api/v1/auth/password/login")).await;
        assert_eq!(r.error_code(), ErrorCode::CsrfRejected, "{what}");
    }
    let ok = [("x-requested-with", "gallery"), ("origin", TEST_ORIGIN)];
    let r = app.send(post(&ok, "/api/v1/auth/password/login")).await;
    assert_eq!(
        r.error_code(),
        ErrorCode::InvalidCredentials,
        "passes the CSRF check"
    );

    // A cookie does not help a cross-site request.
    let r = app
        .send(post(
            &[
                ("cookie", &cookie),
                ("origin", "https://evil.example"),
                ("x-requested-with", "gallery"),
            ],
            "/api/v1/auth/logout",
        ))
        .await;
    assert_eq!(r.error_code(), ErrorCode::CsrfRejected);
    // GET is not checked and never mutates.
    let r = app
        .send(
            Request::get("/api/v1/account")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, 200);
    // Device credentials are never cookie-authenticated, so they are exempt.
    let r = app
        .send(post(
            &[("cookie", &cookie), ("authorization", "DPoP gat_x")],
            "/api/v1/auth/logout",
        ))
        .await;
    assert_eq!(r.status, 401, "{}", body(&r));
    let r = app
        .send(post(
            &[("cookie", &cookie), ("upload-token", "gut_x")],
            "/api/v1/auth/logout",
        ))
        .await;
    assert_eq!(
        r.error_code(),
        ErrorCode::Unauthenticated,
        "the cookie is ignored next to an Upload-Token"
    );
    assert_eq!(
        a.get("/api/v1/account").await.status,
        200,
        "session survived"
    );
}

#[tokio::test]
async fn login_attempts_are_rate_limited() {
    let app = real_app();
    let (_a, secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let mut b = Browser::new(&app);
    let attempt = |user: &'static str, pw: &'static str| json!({"username": user, "password": pw});
    for _ in 0..5 {
        let r = b
            .post(
                "/api/v1/auth/password/login",
                &attempt("anna", "wrong password"),
            )
            .await;
        assert_eq!(r.error_code(), ErrorCode::InvalidCredentials);
    }
    let r = b
        .post(
            "/api/v1/auth/password/login",
            &attempt("anna", "wrong password"),
        )
        .await;
    assert_eq!(
        r.error_code(),
        ErrorCode::InvalidCredentials,
        "sixth failure starts the backoff"
    );
    let r = b
        .post("/api/v1/auth/password/login", &attempt("anna", PASSWORD))
        .await;
    assert_eq!(
        r.error_code(),
        ErrorCode::RateLimited,
        "even the right password waits"
    );
    let retry: u64 = r.header("retry-after").unwrap().parse().unwrap();
    assert!(retry >= 1);
    // Unknown accounts are limited the same way.
    for _ in 0..6 {
        b.post(
            "/api/v1/auth/password/login",
            &attempt("ghost", "wrong password"),
        )
        .await;
    }
    let r = b
        .post(
            "/api/v1/auth/password/login",
            &attempt("ghost", "wrong password"),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::RateLimited);

    app.advance(Duration::from_secs(retry + 30));
    let r = login_password(&mut b, "anna", PASSWORD, &secret).await;
    assert_eq!(r.status, 200, "{}", body(&r));

    // Per-IP: many accounts from one client.
    let app = real_app();
    let mut b = Browser::new(&app);
    let mut limited = false;
    for i in 0..40 {
        let r = b
            .post(
                "/api/v1/auth/password/login",
                &json!({"username": format!("user{i}"), "password": "x"}),
            )
            .await;
        if r.error_code() == ErrorCode::RateLimited {
            limited = true;
            break;
        }
    }
    assert!(limited, "per-IP limit");
}

#[tokio::test]
async fn admin_manages_users_and_audit_log() {
    let app = real_app();
    let (mut admin, admin_secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let r = admin
        .post(
            "/api/v1/admin/users",
            &json!({"username": "ivan", "display_name": "Иван", "role": "viewer"}),
        )
        .await;
    assert_eq!(r.status, 201, "{}", body(&r));
    let created: Value = r.json();
    let ivan_id = created["user"]["user"]["id"].as_i64().unwrap();
    assert_eq!(created["user"]["enrolled"], false);
    let invitation = created["invitation_token"].as_str().unwrap().to_owned();
    let r = admin
        .post(
            "/api/v1/admin/users",
            &json!({"username": "IVAN", "display_name": "x", "role": "viewer"}),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::AlreadyExists);

    // Ivan redeems the invitation with a passkey (username fixed by the invitation).
    let mut ivan = Browser::new(&app);
    let begin: Value = ivan
        .post(
            "/api/v1/auth/setup/begin",
            &json!({"setup_token": invitation, "username": "ignored", "display_name": "Ваня", "method": "passkey"}),
        )
        .await
        .json();
    let mut soft = SoftAuthenticator::new();
    let cred = soft.register(&begin["passkey"]);
    let r = ivan
        .post(
            "/api/v1/auth/setup",
            &json!({"setup_token": invitation, "ceremony_id": begin["ceremony_id"], "proof": {"method": "passkey", "credential": cred}}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let me: Value = ivan.get("/api/v1/account").await.json();
    assert_eq!(me["user"]["username"], "ivan");
    assert_eq!(me["user"]["display_name"], "Ваня");
    assert_eq!(me["user"]["role"], "viewer");
    // A viewer cannot administer.
    assert_eq!(
        ivan.get("/api/v1/admin/users").await.error_code(),
        ErrorCode::Forbidden
    );

    // Role change revokes the user's sessions.
    let r = admin
        .send(
            "PATCH",
            &format!("/api/v1/admin/users/{ivan_id}"),
            Some(&json!({"role": "editor"})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    assert_eq!(r.json::<Value>()["user"]["role"], "editor");
    assert_eq!(ivan.get("/api/v1/account").await.status, 401);

    // The last admin cannot demote or disable themself.
    let anna_id = admin.get("/api/v1/account").await.json::<Value>()["user"]["id"]
        .as_i64()
        .unwrap();
    let r = admin
        .send(
            "PATCH",
            &format!("/api/v1/admin/users/{anna_id}"),
            Some(&json!({"role": "viewer"})),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::Conflict);
    let r = admin
        .send(
            "PATCH",
            &format!("/api/v1/admin/users/{anna_id}"),
            Some(&json!({"disabled": true})),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::Conflict);

    // Disabling blocks login.
    let r = admin
        .send(
            "PATCH",
            &format!("/api/v1/admin/users/{ivan_id}"),
            Some(&json!({"disabled": true})),
        )
        .await;
    assert_eq!(r.json::<Value>()["disabled"], true);
    let begin: Value = Browser::new(&app)
        .post("/api/v1/auth/passkey/login/begin", &json!({}))
        .await
        .json();
    let assertion = soft.assert(&begin["options"], Some(0));
    let r = Browser::new(&app)
        .post(
            "/api/v1/auth/passkey/login/finish",
            &json!({"ceremony_id": begin["ceremony_id"], "credential": assertion}),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::InvalidCredentials);

    let list: Value = admin.get("/api/v1/admin/users?limit=1").await.json();
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert!(list["next"].is_string());

    // Admin changes need a recent re-authentication.
    app.advance(Duration::from_secs(11 * 60));
    let r = admin
        .send("DELETE", &format!("/api/v1/admin/users/{ivan_id}"), None)
        .await;
    assert_eq!(r.error_code(), ErrorCode::ReauthRequired);
    assert_eq!(
        login_password(&mut admin, "anna", PASSWORD, &admin_secret)
            .await
            .status,
        200
    );
    let r = admin
        .send("DELETE", &format!("/api/v1/admin/users/{ivan_id}"), None)
        .await;
    assert_eq!(r.status, 204);

    let audit: Value = admin.get("/api/v1/admin/audit?limit=100").await.json();
    let actions: Vec<&str> = audit["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["action"].as_str().unwrap())
        .collect();
    for a in [
        "setup_completed",
        "user_created",
        "invitation_redeemed",
        "role_changed",
        "user_disabled",
        "login",
        "user_deleted",
        "login_failed",
    ] {
        assert!(actions.contains(&a), "{a} missing from {actions:?}");
    }
    let failed: Value = admin
        .get("/api/v1/admin/audit?action=login_failed")
        .await
        .json();
    assert!(
        failed["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["success"] == false)
    );
}

#[tokio::test]
async fn password_change_needs_a_second_factor_and_revokes_other_sessions() {
    let app = real_app();
    let (mut a, secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    app.advance(Duration::from_secs(30));
    let mut other = Browser::new(&app);
    assert_eq!(
        login_password(&mut other, "anna", PASSWORD, &secret)
            .await
            .status,
        200
    );
    let r = a
        .send(
            "PATCH",
            "/api/v1/account",
            Some(&json!({"new_password": "short"})),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::ValidationFailed);
    let r = a
        .send(
            "PATCH",
            "/api/v1/account",
            Some(&json!({"remove_password": true})),
        )
        .await;
    assert_eq!(
        r.error_code(),
        ErrorCode::Conflict,
        "no passkey to fall back to"
    );
    let before = a.cookie.clone();
    let r = a
        .send(
            "PATCH",
            "/api/v1/account",
            Some(&json!({"new_password": "a brand new password", "display_name": "Anna"})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    assert_eq!(r.json::<Value>()["user"]["display_name"], "Anna");
    let cookie = r.header("set-cookie").unwrap();
    assert!(
        cookie.contains(&format!("Max-Age={};", 30 * 24 * 3600 - 30)),
        "what is left of the session's 30 days: {cookie}"
    );
    // The current session's id is rotated (DESIGN.md §10): the old cookie is dead.
    assert!(a.cookie.is_some());
    assert_ne!(a.cookie, before, "session id rotated");
    let mut old = Browser::new(&app);
    old.cookie = before;
    assert_eq!(old.get("/api/v1/account").await.status, 401);
    assert_eq!(
        other.get("/api/v1/account").await.status,
        401,
        "other sessions revoked"
    );
    assert_eq!(
        a.get("/api/v1/account").await.status,
        200,
        "current session kept"
    );
    app.advance(Duration::from_secs(30));
    let mut b = Browser::new(&app);
    assert_eq!(
        login_password(&mut b, "anna", "a brand new password", &secret)
            .await
            .status,
        200
    );
    let _ = totp_now(&app, &secret);
}

#[tokio::test]
async fn password_with_passkey_as_second_factor() {
    let app = real_app();
    let (mut a, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let begin: Value = a
        .post("/api/v1/account/passkeys/begin", &json!({"name": "Laptop"}))
        .await
        .json();
    let mut soft = SoftAuthenticator::new();
    let cred = soft.register(&begin["options"]);
    let r = a
        .post(
            "/api/v1/account/passkeys",
            &json!({"ceremony_id": begin["ceremony_id"], "credential": cred}),
        )
        .await;
    assert_eq!(r.status, 201, "{}", body(&r));

    let mut b = Browser::new(&app);
    let v: Value = b
        .post(
            "/api/v1/auth/password/login",
            &json!({"username": "anna", "password": PASSWORD}),
        )
        .await
        .json();
    assert_eq!(v["second_factor"], json!(["totp", "passkey"]));
    let begin: Value = b
        .post(
            "/api/v1/auth/passkey/login/begin",
            &json!({"login_ticket": v["login_ticket"]}),
        )
        .await
        .json();
    assert_eq!(
        begin["options"]["allowCredentials"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let assertion = soft.assert(&begin["options"], None);
    let r = b
        .post(
            "/api/v1/auth/passkey/login/finish",
            &json!({"ceremony_id": begin["ceremony_id"], "credential": assertion}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    assert_eq!(r.json::<Value>()["user"]["username"], "anna");
    // The ticket was used up by the passkey step.
    let r = b
        .post(
            "/api/v1/auth/totp/verify",
            &json!({"login_ticket": v["login_ticket"], "code": "000000"}),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::CeremonyExpired);
    let audit: Value = a.get("/api/v1/admin/audit?action=login").await.json();
    assert!(
        audit["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["details"]["method"] == "password+passkey"),
        "{audit}"
    );
}

#[tokio::test]
async fn login_tickets_are_capped_and_superseded() {
    let app = real_app();
    let (_a, secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    app.advance(Duration::from_secs(30));
    let mut b = Browser::new(&app);
    let login = json!({"username": "anna", "password": PASSWORD});

    // A newer ticket supersedes the older one.
    let first: Value = b.post("/api/v1/auth/password/login", &login).await.json();
    let second: Value = b.post("/api/v1/auth/password/login", &login).await.json();
    let code = totp_now(&app, &secret);
    let r = b
        .post(
            "/api/v1/auth/totp/verify",
            &json!({"login_ticket": first["login_ticket"], "code": code}),
        )
        .await;
    assert_eq!(
        r.error_code(),
        ErrorCode::CeremonyExpired,
        "superseded ticket"
    );

    // Attempts with one ticket run one at a time: a parallel burst gets one answer,
    // the rest wait; five attempts in total burn the ticket.
    let ticket = second["login_ticket"].clone();
    let burst = (0..8).map(|_| {
        let mut c = Browser::new(&app);
        let ticket = ticket.clone();
        async move {
            c.post(
                "/api/v1/auth/totp/verify",
                &json!({"login_ticket": ticket, "code": "000000"}),
            )
            .await
            .error_code()
        }
    });
    let codes = futures_util::future::join_all(burst).await;
    assert_eq!(
        codes
            .iter()
            .filter(|c| **c == ErrorCode::TotpInvalid)
            .count(),
        1,
        "{codes:?}"
    );
    assert!(
        codes
            .iter()
            .all(|c| matches!(c, ErrorCode::TotpInvalid | ErrorCode::RateLimited)),
        "{codes:?}"
    );
    for _ in 0..4 {
        let r = b
            .post(
                "/api/v1/auth/totp/verify",
                &json!({"login_ticket": ticket, "code": "000000"}),
            )
            .await;
        assert_eq!(r.error_code(), ErrorCode::TotpInvalid);
    }
    let r = b
        .post(
            "/api/v1/auth/totp/verify",
            &json!({"login_ticket": ticket, "code": code}),
        )
        .await;
    assert_eq!(
        r.error_code(),
        ErrorCode::CeremonyExpired,
        "the right code no longer helps"
    );
}

#[tokio::test]
async fn parallel_recovery_codes_consume_at_most_one() {
    let app = real_app();
    let (mut a, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let r = a.post("/api/v1/account/recovery-codes", &json!({})).await;
    let codes: Vec<String> = serde_json::from_value(r.json::<Value>()["codes"].clone()).unwrap();
    let mut b = Browser::new(&app);
    let v: Value = b
        .post(
            "/api/v1/auth/password/login",
            &json!({"username": "anna", "password": PASSWORD}),
        )
        .await
        .json();
    let ticket = v["login_ticket"].clone();
    let burst = codes.iter().take(4).map(|code| {
        let mut c = Browser::new(&app);
        let ticket = ticket.clone();
        let code = code.clone();
        async move {
            c.post(
                "/api/v1/auth/totp/verify",
                &json!({"login_ticket": ticket, "code": code, "method": "recovery_code"}),
            )
            .await
            .status
        }
    });
    let statuses = futures_util::future::join_all(burst).await;
    assert_eq!(
        statuses.iter().filter(|s| **s == 200).count(),
        1,
        "{statuses:?}"
    );
    let acct: Value = a.get("/api/v1/account").await.json();
    assert_eq!(
        acct["recovery_codes_remaining"], 9,
        "only the winning code was used"
    );
}

#[tokio::test]
async fn reauthentication_renews_the_idle_expiry() {
    let app = TestApp::with_config(|c| {
        c.dev.insecure_stub_auth = false;
        c.auth.session_idle_minutes = 60;
    });
    let (mut a, secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    app.advance(Duration::from_secs(59 * 60));
    assert_eq!(
        login_password(&mut a, "anna", PASSWORD, &secret)
            .await
            .status,
        200
    );
    app.advance(Duration::from_secs(30 * 60));
    assert_eq!(
        a.get("/api/v1/account").await.status,
        200,
        "the rotated session got a fresh idle window"
    );
}

#[tokio::test]
async fn parallel_password_guesses_run_one_at_a_time() {
    let app = real_app();
    let (_a, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let guesses = (0..10).map(|i| {
        let mut c = Browser::new(&app);
        async move {
            c.post(
                "/api/v1/auth/password/login",
                &json!({"username": "anna", "password": format!("guess number {i}")}),
            )
            .await
            .error_code()
        }
    });
    let codes = futures_util::future::join_all(guesses).await;
    let verified = codes
        .iter()
        .filter(|c| **c == ErrorCode::InvalidCredentials)
        .count();
    let refused = codes
        .iter()
        .filter(|c| **c == ErrorCode::RateLimited)
        .count();
    assert_eq!(verified + refused, codes.len(), "{codes:?}");
    assert!(
        (1..=2).contains(&verified),
        "one verification per account at a time: {codes:?}"
    );
}

#[tokio::test]
async fn a_password_change_invalidates_pending_login_tickets() {
    let app = real_app();
    let (mut a, secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    app.advance(Duration::from_secs(30));
    // An attacker who knew the old password got a ticket ...
    let mut eve = Browser::new(&app);
    let v: Value = eve
        .post(
            "/api/v1/auth/password/login",
            &json!({"username": "anna", "password": PASSWORD}),
        )
        .await
        .json();
    // ... then the owner changes the password.
    let r = a
        .send(
            "PATCH",
            "/api/v1/account",
            Some(&json!({"new_password": "a completely new password"})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let r = eve
        .post(
            "/api/v1/auth/totp/verify",
            &json!({"login_ticket": v["login_ticket"], "code": totp_now(&app, &secret)}),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::CeremonyExpired);
}

/// Runs first-run setup with a password and an empty TOTP code.
async fn setup_without_totp<'a>(app: &'a TestApp, username: &str) -> (Browser<'a>, u16, String) {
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
    assert_eq!(r.status, 200, "{}", body(&r));
    let v: Value = r.json();
    let r = b
        .post(
            "/api/v1/auth/setup",
            &json!({"setup_token": token, "ceremony_id": v["ceremony_id"],
                    "proof": {"method": "password", "password": PASSWORD, "totp_code": ""}}),
        )
        .await;
    let text = body(&r);
    (b, r.status.as_u16(), text)
}

#[tokio::test]
async fn password_only_needs_the_explicit_switch() {
    // Default: a password without a TOTP code cannot finish setup.
    let app = real_app();
    let (b, status, text) = setup_without_totp(&app, "anna").await;
    assert_eq!(status, 401, "{text}");
    assert!(text.contains("totp_invalid"), "{text}");
    assert!(b.cookie.is_none());
    assert_eq!(
        app.get("/api/v1/auth/state").await.json::<Value>()["setup_required"],
        true
    );
}

#[tokio::test]
async fn password_only_setup_and_login_when_allowed() {
    let app = TestApp::with_config(|c| {
        c.dev.insecure_stub_auth = false;
        c.auth.allow_password_only = true;
    });
    let (mut admin, status, text) = setup_without_totp(&app, "anna").await;
    assert_eq!(status, 200, "{text}");
    assert!(admin.cookie.is_some());
    let acct: Value = admin.get("/api/v1/account").await.json();
    assert_eq!(acct["has_password"], true);
    assert_eq!(acct["totp_enabled"], false);

    // The password alone signs in and sets the session cookie.
    let mut b = Browser::new(&app);
    let r = b
        .post(
            "/api/v1/auth/password/login",
            &json!({"username": "anna", "password": PASSWORD}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let v: Value = r.json();
    assert_eq!(v["status"], "logged_in");
    assert_eq!(v["user"]["username"], "anna");
    assert!(b.cookie.is_some());
    assert_eq!(b.get("/api/v1/account").await.status, 200);

    // Such an account can change its password (it could not before the switch
    // existed, because a password normally needs a second factor).
    let new_password = "another correct horse battery";
    let r = admin
        .send(
            "PATCH",
            "/api/v1/account",
            Some(&json!({"new_password": new_password})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));

    // A wrong password is still refused.
    let mut c = Browser::new(&app);
    let r = c
        .post(
            "/api/v1/auth/password/login",
            &json!({"username": "anna", "password": "nope nope nope"}),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::InvalidCredentials);
    assert!(c.cookie.is_none());
}

#[tokio::test]
async fn the_switch_does_not_weaken_accounts_that_have_a_second_factor() {
    let app = TestApp::with_config(|c| {
        c.dev.insecure_stub_auth = false;
        c.auth.allow_password_only = true;
    });
    let (_admin, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let mut b = Browser::new(&app);
    let r = b
        .post(
            "/api/v1/auth/password/login",
            &json!({"username": "anna", "password": PASSWORD}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    assert_eq!(r.json::<Value>()["status"], "second_factor_required");
    assert!(b.cookie.is_none());
}
