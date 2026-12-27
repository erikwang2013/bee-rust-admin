// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
//! TOTP 解绑与备用码重建并发回归：解绑完成后不能留下任何旧备用码。
mod common;

use hmac::{Hmac, Mac};
use reqwest::Method;
use serde_json::{Value, json};
use sha1::Sha1;

type HmacSha1 = Hmac<Sha1>;

fn client(ua: &str) -> reqwest::Client {
    let mut h = reqwest::header::HeaderMap::new();
    h.insert(reqwest::header::USER_AGENT, ua.parse().unwrap());
    reqwest::Client::builder().default_headers(h).build().unwrap()
}

fn b32_decode(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.chars() {
        let v = match c {
            'A'..='Z' => c as u32 - 'A' as u32,
            '2'..='7' => c as u32 - '2' as u32 + 26,
            _ => continue,
        };
        acc = (acc << 5) | v;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn code(secret_b32: &str) -> String {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let key = b32_decode(secret_b32);
    let mut mac = HmacSha1::new_from_slice(&key).expect("HMAC 任意长度密钥");
    mac.update(&(unix / 30).to_be_bytes());
    let d = mac.finalize().into_bytes();
    let off = (d[19] & 0x0f) as usize;
    let bin = u32::from_be_bytes([d[off] & 0x7f, d[off + 1], d[off + 2], d[off + 3]]);
    format!("{:06}", bin % 1_000_000)
}

async fn call(
    c: &reqwest::Client,
    method: Method,
    url: String,
    token: Option<&str>,
    body: Option<Value>,
) -> (u16, Value) {
    let mut rb = c.request(method, url);
    if let Some(t) = token {
        rb = rb.bearer_auth(t);
    }
    if let Some(b) = body {
        rb = rb.json(&b);
    }
    let r = rb.send().await.expect("请求发送失败");
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn totp_disable_and_backup_codes_race_leaves_no_codes() {
    let Some(dsn) = common::dsn() else { return };
    common::reset_db(&dsn).await;
    let (_server, base) = common::start_server().await;
    let pool = sqlx::MySqlPool::connect(&dsn).await.unwrap();
    let admin_token = common::login(&base, "admin", "admin123").await.expect("登录失败");
    let (st, v) = call(
        &client("race-admin"),
        Method::POST,
        format!("{base}/api/v1/admins"),
        Some(&admin_token),
        Some(json!({ "username": "racebind", "password": "racepass12345", "nickname": "并发解绑" })),
    )
    .await;
    assert_eq!(st, 200, "造并发账号: {v}");

    let c = client("backup-dev-race");
    let (st, v) = call(
        &c,
        Method::POST,
        format!("{base}/api/v1/auth/login"),
        None,
        Some(json!({ "username": "racebind", "password": "racepass12345" })),
    )
    .await;
    assert_eq!(st, 200, "{v}");
    let token = v["data"]["token"].as_str().unwrap().to_string();
    let (st, v) = call(
        &c,
        Method::POST,
        format!("{base}/api/v1/auth/totp/setup"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(st, 200, "{v}");
    let secret = v["data"]["secret"].as_str().unwrap().to_string();
    let (st, v) = call(
        &c,
        Method::POST,
        format!("{base}/api/v1/auth/totp/enable"),
        Some(&token),
        Some(json!({ "code": code(&secret) })),
    )
    .await;
    assert_eq!(st, 200, "绑定 TOTP: {v}");
    let (st, v) = call(
        &c,
        Method::POST,
        format!("{base}/api/v1/auth/totp/backup-codes"),
        Some(&token),
        Some(json!({ "code": code(&secret) })),
    )
    .await;
    assert_eq!(st, 200, "初始备用码: {v}");

    let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let totp = code(&secret);
    let disable_call = {
        let (c, token, base, gate, totp) =
            (c.clone(), token.clone(), base.clone(), gate.clone(), totp.clone());
        async move {
            gate.wait().await;
            call(
                &c,
                Method::POST,
                format!("{base}/api/v1/auth/totp/disable"),
                Some(&token),
                Some(json!({ "code": totp })),
            )
            .await
        }
    };
    let backup_call = {
        let (c, token, base, gate, totp) =
            (c.clone(), token.clone(), base.clone(), gate.clone(), totp.clone());
        async move {
            gate.wait().await;
            call(
                &c,
                Method::POST,
                format!("{base}/api/v1/auth/totp/backup-codes"),
                Some(&token),
                Some(json!({ "code": totp })),
            )
            .await
        }
    };
    let (dis, bak) = tokio::join!(disable_call, backup_call);
    assert_eq!(dis.0, 200, "解绑应成功: {dis:?}");
    assert!(
        bak.0 == 200 || bak.0 == 400,
        "并发重新生成要么被串行拒绝（400），要么先成功后随解绑一起清空: {bak:?}"
    );
    let (enabled, secret_db): (i8, String) =
        sqlx::query_as("SELECT totp_enabled, totp_secret FROM admin WHERE username = 'racebind'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(enabled, 0, "解绑后 totp_enabled = 0");
    assert_eq!(secret_db, "", "解绑后密钥清空");
    let left: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM admin_backup_code \
         WHERE admin_id = (SELECT id FROM admin WHERE username = 'racebind')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, 0, "解绑后不能留下任何备用码（含并发重新生成的那批）");
}
