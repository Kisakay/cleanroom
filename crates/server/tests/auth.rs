//! Authentication: owner setup, password and TOTP sign-in, lockout, device enrollment and hybrid Ed25519 + SLH-DSA
//! device sign-in, scopes, revocation and the audit log.

mod support;

use std::sync::Arc;

use axum::http::StatusCode;
use cleanroom_api::{Challenge, DeviceInfo, Me, Scope, SessionToken, TotpSetup};
use cleanroom_auth::DeviceKey;
use cleanroom_testkit::*;
use serde_json::json;
use support::*;

async fn server() -> (Env, axum::Router, Arc<cleanroom_server::AppState>) {
    let env = Env::new();
    let (state, router) = app(&env.library).await;
    (env, router, state)
}

async fn login(router: &axum::Router, password: &str, totp: Option<String>) -> (StatusCode, Vec<u8>) {
    let (status, _, body) = send(router, "POST", "/api/v1/auth/login", None,
                                 Some(json!({"username": OWNER, "password": password, "totp": totp}))).await;
    (status, body)
}

#[tokio::test]
async fn every_route_but_health_needs_a_session() {
    let (_env, router, _state) = server().await;
    let (status, _, _) = send(&router, "GET", "/api/v1/health", None, None).await;
    assert_eq!(status, StatusCode::OK);
    for (method, uri) in [("GET", "/api/v1/stats"), ("GET", "/api/v1/media"), ("GET", "/api/v1/thumbnail?path=dedup/a.jpg"),
                          ("GET", "/api/v1/jobs"), ("GET", "/api/v1/events"), ("GET", "/api/v1/auth/me"),
                          ("GET", "/api/v1/auth/devices"), ("GET", "/api/v1/auth/audit")] {
        let (status, _, _) = send(&router, method, uri, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri} without a token");
        let (status, _, _) = send(&router, method, uri, Some("forged-token"), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri} with a forged token");
    }
    let (status, _, _) = send(&router, "POST", "/api/v1/jobs", None, Some(json!({"kind": "verify"}))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn owner_setup_happens_once_with_a_strong_password() {
    let (_env, router, state) = server().await;
    let code = state.setup_code().unwrap();
    let weak = json!({"setup_code": code, "username": "owner", "password": "short"});
    assert_eq!(send(&router, "POST", "/api/v1/auth/setup", None, Some(weak)).await.0, StatusCode::BAD_REQUEST);
    let odd = json!({"setup_code": code, "username": "own er/..", "password": PASSWORD});
    assert_eq!(send(&router, "POST", "/api/v1/auth/setup", None, Some(odd)).await.0, StatusCode::BAD_REQUEST);
    let guessed = json!({"setup_code": "guessed", "username": "intruder", "password": PASSWORD});
    assert_eq!(send(&router, "POST", "/api/v1/auth/setup", None, Some(guessed)).await.0, StatusCode::FORBIDDEN,
               "without the console code, nobody becomes owner");
    assert_eq!(state.setup_code().as_deref(), Some(code.as_str()), "refused requests do not use the code up");
    let token = owner_token(&router, &state).await;
    assert!(state.setup_code().is_none(), "the code is gone once used");
    let again = json!({"setup_code": code, "username": "intruder", "password": PASSWORD});
    assert_eq!(send(&router, "POST", "/api/v1/auth/setup", None, Some(again)).await.0, StatusCode::CONFLICT);

    let (status, _, body) = send(&router, "GET", "/api/v1/auth/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    let me: Me = serde_json::from_slice(&body).unwrap();
    assert_eq!((me.user.username.as_str(), me.user.role.as_str()), (OWNER, "owner"));
    assert_eq!(me.scopes, Scope::ALL.to_vec());
}

#[tokio::test]
async fn password_sign_in_logout_and_lockout() {
    let (_env, router, state) = server().await;
    owner_token(&router, &state).await;

    let (status, body) = login(&router, PASSWORD, None).await;
    assert_eq!(status, StatusCode::OK);
    let session: SessionToken = serde_json::from_slice(&body).unwrap();
    assert_eq!(send(&router, "GET", "/api/v1/stats", Some(&session.token), None).await.0, StatusCode::OK);
    assert_eq!(send(&router, "POST", "/api/v1/auth/logout", Some(&session.token), None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(send(&router, "GET", "/api/v1/stats", Some(&session.token), None).await.0, StatusCode::UNAUTHORIZED,
               "a logged-out token is dead");

    let (status, _, _) = send(&router, "POST", "/api/v1/auth/login", None,
                              Some(json!({"username": "nobody", "password": PASSWORD}))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "unknown account, same answer");
    for _ in 0..5 {
        assert_eq!(login(&router, "wrong password!", None).await.0, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(login(&router, PASSWORD, None).await.0, StatusCode::TOO_MANY_REQUESTS,
               "locked even with the right password");
}

#[tokio::test]
async fn two_factor_codes_are_required_and_single_use() {
    let (_env, router, state) = server().await;
    let token = owner_token(&router, &state).await;
    let (status, _, body) = send(&router, "POST", "/api/v1/auth/totp/setup", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    let setup: TotpSetup = serde_json::from_slice(&body).unwrap();
    assert!(setup.uri.starts_with("otpauth://totp/Cleanroom:owner?secret="), "{}", setup.uri);
    let now = chrono::Utc::now().timestamp() as u64;
    let code = |time: u64| cleanroom_auth::totp_code(&setup.secret, time).unwrap();

    let wrong = json!({"code": "000000"});
    assert_eq!(send(&router, "POST", "/api/v1/auth/totp/enable", Some(&token), Some(wrong)).await.0, StatusCode::BAD_REQUEST);
    let (status, _, body) = send(&router, "POST", "/api/v1/auth/totp/enable", Some(&token), Some(json!({"code": code(now)}))).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

    let (status, body) = login(&router, PASSWORD, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(String::from_utf8_lossy(&body).contains("Two-factor code required"));
    assert_eq!(login(&router, PASSWORD, Some(code(now))).await.0, StatusCode::UNAUTHORIZED,
               "the code used to turn it on cannot sign in");
    assert_eq!(login(&router, PASSWORD, Some(code(now + 30))).await.0, StatusCode::OK, "the next code works");
    assert_eq!(login(&router, PASSWORD, Some(code(now + 30))).await.0, StatusCode::UNAUTHORIZED, "but only once");
}

#[tokio::test]
async fn device_enrollment_and_hybrid_sign_in() {
    let (_env, router, state) = server().await;
    let token = owner_token(&router, &state).await;
    let key = DeviceKey::generate();
    let enroll = json!({"name": "Phone", "public_key": key.public_key().encode(), "scopes": ["read"]});
    let (status, _, body) = send(&router, "POST", "/api/v1/auth/devices", Some(&token), Some(enroll)).await;
    assert_eq!(status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&body));
    let device: DeviceInfo = serde_json::from_slice(&body).unwrap();
    assert_eq!(device.fingerprint, key.public_key().fingerprint());

    let challenge = |router: axum::Router| async move {
        let (status, _, body) = send(&router, "POST", "/api/v1/auth/challenge", None, Some(json!({"device_id": device.id}))).await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_slice::<Challenge>(&body).unwrap()
    };
    let device_login = |router: axum::Router, nonce: String, signature: String| async move {
        let request = json!({"device_id": device.id, "nonce": nonce, "signature": signature});
        let (status, _, body) = send(&router, "POST", "/api/v1/auth/device-login", None, Some(request)).await;
        (status, body)
    };

    let first = challenge(router.clone()).await;
    let nonce = cleanroom_auth::decode_nonce(&first.nonce).unwrap();
    let signature = key.sign_login(&first.server_id, &nonce).unwrap();
    let (status, body) = device_login(router.clone(), first.nonce.clone(), signature.clone()).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let session: SessionToken = serde_json::from_slice(&body).unwrap();
    assert_eq!(session.scopes, [Scope::Read]);

    // The device session reads, and nothing more.
    assert_eq!(send(&router, "GET", "/api/v1/stats", Some(&session.token), None).await.0, StatusCode::OK);
    let import = json!({"kind": "verify"});
    assert_eq!(send(&router, "POST", "/api/v1/jobs", Some(&session.token), Some(import)).await.0, StatusCode::FORBIDDEN);
    let other = json!({"name": "Other", "public_key": DeviceKey::generate().public_key().encode(), "scopes": ["read"]});
    assert_eq!(send(&router, "POST", "/api/v1/auth/devices", Some(&session.token), Some(other)).await.0, StatusCode::FORBIDDEN,
               "a device cannot enroll devices");

    assert_eq!(device_login(router.clone(), first.nonce, signature).await.0, StatusCode::UNAUTHORIZED, "no replay");
    let second = challenge(router.clone()).await;
    let forged = DeviceKey::generate().sign_login(&second.server_id, &cleanroom_auth::decode_nonce(&second.nonce).unwrap()).unwrap();
    assert_eq!(device_login(router.clone(), second.nonce, forged).await.0, StatusCode::UNAUTHORIZED, "wrong key");
    let third = challenge(router.clone()).await;
    let elsewhere = key.sign_login("another-server", &cleanroom_auth::decode_nonce(&third.nonce).unwrap()).unwrap();
    assert_eq!(device_login(router.clone(), third.nonce, elsewhere).await.0, StatusCode::UNAUTHORIZED,
               "a signature made for another server is refused");

    let (status, _, _) = send(&router, "DELETE", &format!("/api/v1/auth/devices/{}", device.id), Some(&token), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(send(&router, "GET", "/api/v1/stats", Some(&session.token), None).await.0, StatusCode::UNAUTHORIZED,
               "revoking a device ends its sessions");
    let (status, _, _) = send(&router, "POST", "/api/v1/auth/challenge", None, Some(json!({"device_id": device.id}))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (_, _, body) = send(&router, "GET", "/api/v1/auth/audit", Some(&token), None).await;
    let audit: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
    let actions: Vec<&str> = audit.iter().map(|e| e["action"].as_str().unwrap()).collect();
    for expected in ["setup", "device_enrolled", "login", "login_failed", "device_revoked"] {
        assert!(actions.contains(&expected), "{expected} missing from {actions:?}");
    }
}

#[tokio::test]
async fn invalid_device_keys_and_scopes_are_refused() {
    let (_env, router, state) = server().await;
    let token = owner_token(&router, &state).await;
    let key = DeviceKey::generate().public_key().encode();
    for request in [
        json!({"name": "Phone", "public_key": "not a key", "scopes": ["read"]}),
        json!({"name": "Phone", "public_key": key, "scopes": []}),
        json!({"name": "", "public_key": key, "scopes": ["read"]}),
    ] {
        let (status, _, body) = send(&router, "POST", "/api/v1/auth/devices", Some(&token), Some(request.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{request} {}", String::from_utf8_lossy(&body));
    }
}

async fn login_as(router: &axum::Router, username: &str, password: &str) -> (StatusCode, Option<SessionToken>) {
    let (status, _, body) = send(router, "POST", "/api/v1/auth/login", None,
                                 Some(json!({"username": username, "password": password}))).await;
    (status, serde_json::from_slice(&body).ok())
}

#[tokio::test]
async fn roles_accounts_and_password_changes() {
    let (_env, router, state) = server().await;
    let owner = owner_token(&router, &state).await;
    for (name, role) in [("alice", "member"), ("guest", "guest")] {
        let request = json!({"username": name, "password": "member password!", "role": role});
        let (status, _, body) = send(&router, "POST", "/api/v1/auth/users", Some(&owner), Some(request)).await;
        assert_eq!(status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&body));
    }
    let taken = json!({"username": "alice", "password": "member password!", "role": "member"});
    assert_eq!(send(&router, "POST", "/api/v1/auth/users", Some(&owner), Some(taken)).await.0, StatusCode::CONFLICT);
    let bad_role = json!({"username": "bob", "password": "member password!", "role": "owner"});
    assert_eq!(send(&router, "POST", "/api/v1/auth/users", Some(&owner), Some(bad_role)).await.0, StatusCode::BAD_REQUEST);

    let (_, alice) = login_as(&router, "alice", "member password!").await;
    let alice = alice.unwrap();
    assert_eq!(alice.scopes, [Scope::Read, Scope::Upload, Scope::Organise]);
    let (_, guest) = login_as(&router, "guest", "member password!").await;
    assert_eq!(guest.unwrap().scopes, [Scope::Read]);
    assert_eq!(send(&router, "GET", "/api/v1/auth/users", Some(&alice.token), None).await.0, StatusCode::FORBIDDEN);
    let sneaky = json!({"username": "mallory", "password": "member password!", "role": "admin"});
    assert_eq!(send(&router, "POST", "/api/v1/auth/users", Some(&alice.token), Some(sneaky)).await.0, StatusCode::FORBIDDEN);

    // An administrator manages members but cannot create administrators.
    let admin = json!({"username": "ada", "password": "admin password!!", "role": "admin"});
    assert_eq!(send(&router, "POST", "/api/v1/auth/users", Some(&owner), Some(admin)).await.0, StatusCode::CREATED);
    let (_, ada) = login_as(&router, "ada", "admin password!!").await;
    let ada = ada.unwrap();
    let another = json!({"username": "eve", "password": "admin password!!", "role": "admin"});
    assert_eq!(send(&router, "POST", "/api/v1/auth/users", Some(&ada.token), Some(another)).await.0, StatusCode::FORBIDDEN);

    // Disabling ends the account's sessions; enabling restores access.
    let (_, _, body) = send(&router, "GET", "/api/v1/auth/users", Some(&owner), None).await;
    let users: Vec<cleanroom_api::UserInfo> = serde_json::from_slice(&body).unwrap();
    let alice_id = users.iter().find(|u| u.user.username == "alice").unwrap().user.id;
    let owner_id = users.iter().find(|u| u.user.username == OWNER).unwrap().user.id;
    assert_eq!(send(&router, "POST", &format!("/api/v1/auth/users/{alice_id}/disable"), Some(&ada.token), None).await.0,
               StatusCode::OK);
    assert_eq!(send(&router, "GET", "/api/v1/stats", Some(&alice.token), None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(login_as(&router, "alice", "member password!").await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(send(&router, "POST", &format!("/api/v1/auth/users/{owner_id}/disable"), Some(&ada.token), None).await.0,
               StatusCode::FORBIDDEN, "the owner cannot be disabled");
    send(&router, "POST", &format!("/api/v1/auth/users/{alice_id}/enable"), Some(&ada.token), None).await;
    assert_eq!(login_as(&router, "alice", "member password!").await.0, StatusCode::OK);

    // A password change ends the other sessions and retires the old password.
    let (_, second) = login_as(&router, OWNER, PASSWORD).await;
    let change = json!({"current": PASSWORD, "new": "a brand new password"});
    assert_eq!(send(&router, "POST", "/api/v1/auth/password", Some(&owner), Some(change)).await.0, StatusCode::NO_CONTENT);
    assert_eq!(send(&router, "GET", "/api/v1/stats", Some(&second.unwrap().token), None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(send(&router, "GET", "/api/v1/stats", Some(&owner), None).await.0, StatusCode::OK, "this session stays");
    assert_eq!(login_as(&router, OWNER, PASSWORD).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(login_as(&router, OWNER, "a brand new password").await.0, StatusCode::OK);
}

#[tokio::test]
async fn browser_sessions_use_an_http_only_cookie_and_refuse_cross_site_changes() {
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let (_env, router, state) = server().await;
    owner_token(&router, &state).await;
    let request = Request::post("/api/v1/auth/login").header("content-type", "application/json")
        .header("x-cleanroom-web", "1")
        .body(Body::from(json!({"username": OWNER, "password": PASSWORD}).to_string())).unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"].to_str().unwrap().to_string();
    for attribute in ["HttpOnly", "Secure", "SameSite=Strict", "Path=/"] {
        assert!(cookie.contains(attribute), "{cookie}");
    }
    let body: SessionToken = serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(body.token.is_empty(), "the browser never sees the token");
    let session = cookie.split(';').next().unwrap().to_string();

    let call = |method: &str, uri: &str, web: bool| {
        let mut request = Request::builder().method(method).uri(uri).header("cookie", &session)
            .header("content-type", "application/json");
        if web {
            request = request.header("x-cleanroom-web", "1");
        }
        let body = if method == "POST" { Body::from(json!({"kind": "verify"}).to_string()) } else { Body::empty() };
        router.clone().oneshot(request.body(body).unwrap())
    };
    assert_eq!(call("GET", "/api/v1/stats", false).await.unwrap().status(), StatusCode::OK, "reads work with the cookie");
    assert_eq!(call("POST", "/api/v1/jobs", false).await.unwrap().status(), StatusCode::FORBIDDEN,
               "a change without the dashboard header looks cross-site");
    assert_eq!(call("POST", "/api/v1/jobs", true).await.unwrap().status(), StatusCode::ACCEPTED);
    let logout = call("POST", "/api/v1/auth/logout", true).await.unwrap();
    assert!(logout.headers()["set-cookie"].to_str().unwrap().contains("Max-Age=0"));
    assert_eq!(call("GET", "/api/v1/stats", false).await.unwrap().status(), StatusCode::UNAUTHORIZED);
}
