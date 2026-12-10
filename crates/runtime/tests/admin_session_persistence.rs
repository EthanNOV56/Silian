#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
//! End-to-end integration tests for Admin WebUI v2 persisted login sessions (`AW-AC2`..`AW-AC5`):
//! - Login issues `HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000` cookie backed by SQLite v23 `admin_sessions`.
//! - Restarting `silian-admin` (and reopening `Runtime`/`Store`) against the same SQLite DB & token preserves the session.
//! - Rotating `SILIAN_ADMIN_TOKEN` on restart immediately invalidates previously persisted sessions.
//! - Same-origin logout revokes the session in SQLite and returns `401` both immediately and after restart.
use reqwest::blocking::Client;
use serde_json::{Value, json};
use silian_admin::{AdminServerConfig, start as start_admin};
use silian_runtime::Runtime;
use std::{
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("silian-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn direct_client() -> Client {
    Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap()
}

#[test]
fn aw_admin_session_persists_across_server_and_runtime_restarts_and_revokes_on_rotation_or_logout()
{
    let dir = temp_dir("aw-session-persist");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let client = direct_client();
    let token_v1 = "aw-admin-token-v1-0123456789abcdef";
    let token_v2 = "aw-admin-token-v2-fedcba9876543210";

    // 1. First server boot: login & verify persistent cookie attributes.
    let cookie_pair: String = {
        let runtime = Arc::new(Runtime::open_local_v19(&dir, None).unwrap());
        let handle = rt
            .block_on(start_admin(
                AdminServerConfig {
                    listen: "127.0.0.1:0".parse().unwrap(),
                    token: token_v1.to_owned(),
                },
                runtime.clone(),
            ))
            .unwrap();
        let base = format!("http://{}", handle.local_addr);

        let login = client
            .post(format!("{base}/api/admin/auth/login"))
            .json(&json!({ "token": token_v1 }))
            .send()
            .unwrap();
        assert_eq!(login.status().as_u16(), 200);
        let set_cookie = login
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(set_cookie.contains("silian_admin_sid="), "{set_cookie}");
        assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
        assert!(set_cookie.contains("SameSite=Strict"), "{set_cookie}");
        assert!(set_cookie.contains("Path=/"), "{set_cookie}");
        assert!(set_cookie.contains("Max-Age=2592000"), "{set_cookie}");
        let pair = set_cookie.split(';').next().unwrap().to_owned();

        let status: Value = client
            .get(format!("{base}/api/admin/auth/status"))
            .header("Cookie", &pair)
            .send()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(status["authenticated"], true);

        rt.block_on(handle.shutdown());
        drop(runtime);
        pair
    };

    // 2. Full process-like restart (reopen SQLite Store + Runtime + new AdminServerHandle, same token):
    //    Old cookie MUST remain authenticated without re-entering token!
    {
        let runtime = Arc::new(Runtime::open_local_v19(&dir, None).unwrap());
        let handle = rt
            .block_on(start_admin(
                AdminServerConfig {
                    listen: "127.0.0.1:0".parse().unwrap(),
                    token: token_v1.to_owned(),
                },
                runtime.clone(),
            ))
            .unwrap();
        let base = format!("http://{}", handle.local_addr);

        let status: Value = client
            .get(format!("{base}/api/admin/auth/status"))
            .header("Cookie", &cookie_pair)
            .send()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(
            status["authenticated"], true,
            "persisted session cookie must survive full server + store restart"
        );

        let ov = client
            .get(format!("{base}/api/admin/overview"))
            .header("Cookie", &cookie_pair)
            .send()
            .unwrap();
        assert_eq!(ov.status().as_u16(), 200);

        rt.block_on(handle.shutdown());
        drop(runtime);
    }

    // 3. Restart with ROTATED SILIAN_ADMIN_TOKEN: old cookie MUST be immediately invalidated (401).
    let cookie_v2: String = {
        let runtime = Arc::new(Runtime::open_local_v19(&dir, None).unwrap());
        let handle = rt
            .block_on(start_admin(
                AdminServerConfig {
                    listen: "127.0.0.1:0".parse().unwrap(),
                    token: token_v2.to_owned(),
                },
                runtime.clone(),
            ))
            .unwrap();
        let base = format!("http://{}", handle.local_addr);

        let status: Value = client
            .get(format!("{base}/api/admin/auth/status"))
            .header("Cookie", &cookie_pair)
            .send()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(
            status["authenticated"], false,
            "rotated admin token must invalidate old persisted sessions"
        );
        let denied = client
            .get(format!("{base}/api/admin/overview"))
            .header("Cookie", &cookie_pair)
            .send()
            .unwrap();
        assert_eq!(denied.status().as_u16(), 401);

        // Login with new token v2, then logout (same-origin) -> revoked in SQLite.
        let login2 = client
            .post(format!("{base}/api/admin/auth/login"))
            .json(&json!({ "token": token_v2 }))
            .send()
            .unwrap();
        assert_eq!(login2.status().as_u16(), 200);
        let pair2 = login2
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();

        let logout = client
            .post(format!("{base}/api/admin/auth/logout"))
            .header("Cookie", &pair2)
            .header("Origin", &base)
            .send()
            .unwrap();
        assert_eq!(logout.status().as_u16(), 200);
        let clear_cookie = logout
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(clear_cookie.contains("Max-Age=0"), "{clear_cookie}");

        let after_logout = client
            .get(format!("{base}/api/admin/overview"))
            .header("Cookie", &pair2)
            .send()
            .unwrap();
        assert_eq!(after_logout.status().as_u16(), 401);

        rt.block_on(handle.shutdown());
        drop(runtime);
        pair2
    };

    // 4. Restart again with token_v2: logged-out cookie MUST stay revoked (401).
    {
        let runtime = Arc::new(Runtime::open_local_v19(&dir, None).unwrap());
        let handle = rt
            .block_on(start_admin(
                AdminServerConfig {
                    listen: "127.0.0.1:0".parse().unwrap(),
                    token: token_v2.to_owned(),
                },
                runtime.clone(),
            ))
            .unwrap();
        let base = format!("http://{}", handle.local_addr);
        let still_revoked = client
            .get(format!("{base}/api/admin/overview"))
            .header("Cookie", &cookie_v2)
            .send()
            .unwrap();
        assert_eq!(still_revoked.status().as_u16(), 401);

        rt.block_on(handle.shutdown());
        drop(runtime);
    }

    let _ = std::fs::remove_dir_all(&dir);
}
