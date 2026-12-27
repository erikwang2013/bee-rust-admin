// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
//! 公告的登录用户侧接口：详情 / 未读 / 标记已读。
use super::{UNREAD_LIMIT, summary::NoticeSummary};
use crate::auth::Auth;
use crate::error::{ApiError, AppPath, ok};
use crate::hid;
use crate::models::Notice;
use crate::state::AppState;
use crate::util::now;
use axum::Json;
use axum::extract::State;
use bee_orm::{Model, Value as DbValue};
use serde_json::{Value, json};

// ── 登录用户 ────────────────────────────────────────────────

/// 已发布公告登录即可看；草稿只有带 `system:notice:list` 的人（含超管）能看。
/// 没权限时回 404 而不是 403 —— 403 等于承认「这里有一篇草稿」。
#[apidoc::title("公告详情")]
#[apidoc::desc("登录即可读已发布公告（正文）；草稿只对有列表权限的人可见，其余按 404 处理")]
#[apidoc::url("/api/v1/notices/{id}")]
#[apidoc::method("GET")]
#[apidoc::tag("公告")]
#[apidoc::header(name = "Authorization", desc = "Bearer <token>")]
#[apidoc::route_param(name = "id", ty = "string", required, desc = "公告对外 id（hashids 短串）")]
#[apidoc::response_status("200")]
#[apidoc::response_status("404")]
#[apidoc::returned(name = "data", ty = "object", desc = "公告完整对象（含正文）", children = [
            {name = "id", ty = "string", required, desc = "对外 id（hashids 短串）"},
            {name = "title", ty = "string", required, desc = "标题"},
            {name = "content", ty = "string", required, desc = "正文（纯文本）"},
            {name = "status", ty = "int", desc = "状态：1 已发布 / 0 草稿"},
            {name = "created_by", ty = "string", desc = "创建人对外 id"},
            {name = "published_at", ty = "string", desc = "首次发布时间（草稿可能为空）"},
            {name = "created_at", ty = "string", desc = "创建时间"},
            {name = "updated_at", ty = "string", desc = "更新时间"},
        ])]
pub async fn detail(
    State(state): State<AppState>,
    auth: Auth,
    AppPath(id): AppPath<String>,
) -> Result<Json<Value>, ApiError> {
    let id = hid::dec(&id)?;
    let n = Notice::query()
        .filter_eq("id", id)
        .map_err(ApiError::from)?
        .one(&state.db)
        .await
        .map_err(ApiError::from)?
        .ok_or(ApiError::NotFound)?;
    if n.status != 1 && auth.require("system:notice:list").is_err() {
        return Err(ApiError::NotFound);
    }
    Ok(ok(n))
}

/// 当前用户的未读列表：已发布 + 自己没读过，按 id DESC 取最近 50 条。
/// `total` 是**未读总数**（铃铛角标用它，不能拿 `list.length`——超过 50 条就少报了）。
/// 行是摘要（不含正文）：正文只在点开「查看全文」时按 id 取。
#[apidoc::title("我的未读公告（v2）")]
#[apidoc::desc(
    "登录即可。已发布 + 自己没读过，按 id DESC 取最近 50 条；total 是**未读总数**（铃铛角标用它）；行是摘要，不含正文"
)]
#[apidoc::url("/api/v2/notices/unread")]
#[apidoc::method("GET")]
#[apidoc::tag("公告")]
#[apidoc::header(name = "Authorization", desc = "Bearer <token>")]
#[apidoc::response_status("200")]
#[apidoc::returned(name = "data", ty = "object", desc = "未读结果", children = [
            {name = "list", ty = "array", desc = "最近 50 条未读摘要：id / title / status / published_at / created_at / updated_at"},
            {name = "total", ty = "int", desc = "未读总数（不受 50 条上限影响）"},
        ])]
pub async fn unread(State(state): State<AppState>, auth: Auth) -> Result<Json<Value>, ApiError> {
    // 「已发布 + 我没读过」是 LEFT JOIN 的语义（复合主键的 notice_read 表，
    // 关联不到 ORM 的单列外键上），保留带参裸 SQL，值仍走绑定。
    let total: i64 = state
        .db
        .query(
            "SELECT COUNT(*) AS n FROM notice n \
             LEFT JOIN notice_read r ON r.notice_id = n.id AND r.admin_id = ? \
             WHERE n.status = 1 AND r.notice_id IS NULL",
            &[DbValue::from(auth.admin.id)],
        )
        .await
        .map_err(ApiError::from)?
        .first()
        .and_then(|r| r.get("n"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let rows = state
        .db
        .query(
            "SELECT n.id, n.title, n.status, n.published_at, n.created_at, n.updated_at FROM notice n \
             LEFT JOIN notice_read r ON r.notice_id = n.id AND r.admin_id = ? \
             WHERE n.status = 1 AND r.notice_id IS NULL \
             ORDER BY n.id DESC LIMIT ?",
            &[DbValue::from(auth.admin.id), DbValue::from(UNREAD_LIMIT)],
        )
        .await
        .map_err(ApiError::from)?;
    let list = rows
        .iter()
        .map(NoticeSummary::from_row)
        .collect::<Result<Vec<_>, _>>()
        .map_err(ApiError::from)?;
    Ok(ok(json!({ "total": total, "list": list })))
}

/// 标记已读：**幂等**（`INSERT IGNORE` 语义），重复标记仍 200。
/// 目标是草稿或不存在时 404——草稿不属于任何人可见的未读集合（也不该借它探到草稿存在）。
#[apidoc::title("标记公告已读")]
#[apidoc::desc(
    "登录即可。**幂等**（INSERT IGNORE 语义），重复标记仍 200；目标不存在或是草稿回 404"
)]
#[apidoc::url("/api/v1/notices/{id}/read")]
#[apidoc::method("POST")]
#[apidoc::tag("公告")]
#[apidoc::header(name = "Authorization", desc = "Bearer <token>")]
#[apidoc::route_param(name = "id", ty = "string", required, desc = "公告对外 id（hashids 短串）")]
#[apidoc::response_status("200")]
#[apidoc::response_status("404")]
#[apidoc::returned(name = "data", ty = "null", desc = "无数据（成功时固定为 null）")]
pub async fn read(
    State(state): State<AppState>,
    auth: Auth,
    AppPath(id): AppPath<String>,
) -> Result<Json<Value>, ApiError> {
    let id = hid::dec(&id)?;
    let _config = crate::config_lock::lock().await;
    let n = Notice::query()
        .filter_eq("id", id)
        .map_err(ApiError::from)?
        .one(&state.db)
        .await
        .map_err(ApiError::from)?
        .ok_or(ApiError::NotFound)?;
    if n.status != 1 {
        return Err(ApiError::NotFound);
    }

    // INSERT IGNORE 保留裸 SQL：幂等靠主键冲突被忽略，先查后插在并发下会撞唯一键变 500
    state
        .db
        .execute(
            "INSERT IGNORE INTO notice_read (notice_id, admin_id, read_at) VALUES (?, ?, ?)",
            &[DbValue::from(id), DbValue::from(auth.admin.id), DbValue::from(now())],
        )
        .await
        .map_err(ApiError::from)?;
    Ok(ok(Value::Null))
}

