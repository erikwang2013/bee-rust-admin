// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
//! Admin-specific router patch tests (JSON error envelope, body limit, per-prefix timeout).
use super::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

#[tokio::test]
async fn error_response_uses_json_envelope() {
    for (status, msg) in [
        (StatusCode::REQUEST_TIMEOUT, "请求超时"),
        (StatusCode::INTERNAL_SERVER_ERROR, "服务器内部错误"),
    ] {
        let res = error_response(status, msg);
        assert_eq!(res.status(), status);
        assert_eq!(
            res.headers()[axum::http::header::CONTENT_TYPE].to_str().unwrap(),
            "application/json"
        );
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "code": status.as_u16(), "msg": msg, "data": null })
        );
    }
}

async fn body_len(body: axum::body::Bytes) -> String {
    body.len().to_string()
}

#[tokio::test]
async fn body_limit_defaults_to_2_mib_and_is_configurable() {
    assert_eq!(Router::<()>::new().body_limit, 2 * 1024 * 1024);

    let app = Router::new().body_limit(4).ns("/api", |ns| ns.post("/len", body_len));
    let res = app
        .build()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/len")
                .body(Body::from("hello"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let app = Router::new().body_limit(8).ns("/api", |ns| ns.post("/len", body_len));
    let res = app
        .build()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/len")
                .body(Body::from("hello"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
    assert_eq!(&body[..], b"5");
}

#[test]
fn timeout_defaults_to_30s_and_overrides_use_longest_prefix() {
    let router = Router::<()>::new();
    assert_eq!(router.timeout, Duration::from_secs(30));
    assert_eq!(
        pick_timeout(router.timeout, &router.timeout_overrides, "/api/v1/imports"),
        Duration::from_secs(30)
    );

    let router = Router::<()>::new()
        .timeout_for("/api/v1/imports", Duration::from_secs(180))
        .timeout_for("/api/v1/imports/slow", Duration::from_secs(300))
        .timeout_for("/metrics", Duration::from_secs(5));
    let pick = |path: &str| pick_timeout(router.timeout, &router.timeout_overrides, path);

    assert_eq!(pick("/api/v1/imports"), Duration::from_secs(180));
    assert_eq!(pick("/api/v1/imports/template"), Duration::from_secs(180));
    assert_eq!(pick("/api/v1/imports/slow/path"), Duration::from_secs(300));
    assert_eq!(pick("/metrics"), Duration::from_secs(5));
    // 没有前缀命中的路由回落到默认 30 秒
    assert_eq!(pick("/api/v1/admins"), Duration::from_secs(30));
}
