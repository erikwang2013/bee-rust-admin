// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
//! 通知公告（v1.6.0 C2b）：管理侧增删改查 + 每个登录用户的未读/标记已读。
//! `unread` / `{id}/read` 只认登录（和字典下拉同理：每个登录用户都要有的能力，不挂权限码）。
//!
//! 版本化：摘要列表/未读挂在 `/api/v2/notices`；`compat` 保留 `/api/v1` 的完整行契约。
//! 其余公告接口（CRUD / 详情 / 状态 / 已读）在 v1、v2 两个前缀下都可用。
pub mod compat;
mod query;
mod summary;

pub use query::NoticeQuery;
pub(crate) use query::fetch_notice_page;

use crate::api::check_len;
use crate::auth::Auth;
use crate::error::{ApiError, AppJson, AppPath, AppQuery, ok};
use crate::hid;
use crate::models::Notice;
use crate::notify;
use crate::state::AppState;
use crate::util::now;
use axum::Json;
use axum::extract::State;
use bee_orm::{Model, OrmError, Value as DbValue};
use chrono::NaiveDateTime;
use serde::Deserialize;
use serde_json::{Value, json};
use summary::NoticeSummary;

/// 未读列表一次最多回多少条（角标用 `total`，不是这个长度）。
const UNREAD_LIMIT: i64 = 50;

/// 公告正文上限：TEXT 列是 64KB 字节，按中文 3 字节算 20000 字仍在列内，
/// 超了直接 400，别让 MySQL 报 1406 变成 500。
const CONTENT_MAX: usize = 20_000;
/// TEXT 的实际上限（UTF-8 字节）：单靠 20000 字符兜不住 4 字节 emoji（20000 × 4 > 65535）。
const CONTENT_MAX_BYTES: usize = 65_535;

/// 发布语义：置 1 时**只在还是 NULL 时**写 `published_at`；从 1 改回 0 不清空（留痕：曾发布过）。
fn publish_at(status: i8, current: Option<NaiveDateTime>) -> Option<NaiveDateTime> {
    if status == 1 && current.is_none() { Some(now()) } else { current }
}

/// 状态唯一取值：0 草稿 / 1 已发布。create / update / set_status 共用一条口径，
/// 别让某个入口漏校验把 2 之类的值写进列里。
fn check_status(status: i8) -> Result<(), ApiError> {
    if !matches!(status, 0 | 1) {
        return Err(ApiError::BadRequest("公告状态只能是 0 或 1".into()));
    }
    Ok(())
}

fn check_title(title: &str) -> Result<(), ApiError> {
    if title.trim().is_empty() {
        return Err(ApiError::BadRequest("公告标题不能为空".into()));
    }
    check_len("title", title.trim(), 128)
}

fn check_content(content: &str) -> Result<(), ApiError> {
    if content.trim().is_empty() {
        return Err(ApiError::BadRequest("公告内容不能为空".into()));
    }
    check_len("content", content, CONTENT_MAX)?;
    if content.len() > CONTENT_MAX_BYTES {
        return Err(ApiError::BadRequest(format!(
            "公告内容超出数据库上限：最多 {CONTENT_MAX_BYTES} 字节（UTF-8），当前 {} 字节",
            content.len()
        )));
    }
    Ok(())
}

// ── 管理侧 ──────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct NoticeCreate {
    pub title: String,
    pub content: String,
    /// 0 草稿 / 1 已发布
    pub status: i8,
}

#[derive(Deserialize)]
pub struct NoticeUpdate {
    pub title: String,
    pub content: String,
    pub status: i8,
}

#[derive(Deserialize)]
pub struct NoticeStatus {
    /// 0 草稿 / 1 已发布
    pub status: i8,
}

#[apidoc::title("公告列表（v2）")]
#[apidoc::desc("标题模糊 + 状态筛选 + 分页（管理页）；行是摘要，不含正文（编辑时取详情）")]
#[apidoc::url("/api/v2/notices")]
#[apidoc::method("GET")]
#[apidoc::tag("公告")]
#[apidoc::header(name = "Authorization", desc = "Bearer <token>")]
#[apidoc::query(name = "page", ty = "int", desc = "页码，从 1 开始，默认 1")]
#[apidoc::query(name = "size", ty = "int", desc = "每页条数，默认 10，上限 100")]
#[apidoc::query(name = "title", ty = "string", desc = "标题模糊匹配")]
#[apidoc::query(name = "status", ty = "int", desc = "状态：1 已发布 / 0 草稿")]
#[apidoc::response_status("200")]
#[apidoc::returned(name = "data", ty = "object", desc = "分页结果（行不含正文）", children = [
            {name = "list", ty = "array", desc = "公告摘要：id / title / status / published_at / created_at / updated_at"},
            {name = "total", ty = "int", desc = "总数"},
        ])]
pub async fn list(
    State(state): State<AppState>,
    auth: Auth,
    AppQuery(q): AppQuery<NoticeQuery>,
) -> Result<Json<Value>, ApiError> {
    auth.require("system:notice:list")?;
    // 只查摘要列：正文最大 64KB，列表取完就丢，没必要从 MySQL 读出来。
    let (rows, total) = fetch_notice_page(
        &state,
        &q,
        "id, title, status, published_at, created_at, updated_at",
    )
    .await?;
    let list = rows
        .iter()
        .map(NoticeSummary::from_row)
        .collect::<Result<Vec<_>, _>>()
        .map_err(ApiError::from)?;
    Ok(ok(json!({ "list": list, "total": total })))
}

#[apidoc::title("新建公告")]
#[apidoc::desc("标题 / 正文长度校验不通过回 400")]
#[apidoc::url("/api/v1/notices")]
#[apidoc::method("POST")]
#[apidoc::tag("公告")]
#[apidoc::header(name = "Authorization", desc = "Bearer <token>")]
#[apidoc::param(name = "title", ty = "string", required, desc = "标题")]
#[apidoc::param(name = "content", ty = "string", required, desc = "正文")]
#[apidoc::param(name = "status", ty = "int", desc = "状态：1 发布 / 0 草稿，默认 0")]
#[apidoc::response_status("200")]
#[apidoc::response_status("400")]
pub async fn create(
    State(state): State<AppState>,
    auth: Auth,
    AppJson(body): AppJson<NoticeCreate>,
) -> Result<Json<Value>, ApiError> {
    auth.require("system:notice:add")?;
    check_title(&body.title)?;
    check_content(&body.content)?;
    check_status(body.status)?;
    let _config = crate::config_lock::lock().await;

    let n = Notice {
        id: state.next_id()?,
        title: body.title.trim().to_string(),
        content: body.content,
        status: body.status,
        created_by: auth.admin.id,
        published_at: publish_at(body.status, None),
        created_at: now(),
        updated_at: now(),
    };
    // id 已在上面发号，insert 就够（create 的读回是给自增主键用的）
    n.insert(&state.db).await.map_err(ApiError::from)?;
    // 通知事件（项 6）：只有「发布」才是事件，草稿不发（异步、失败不影响本次响应）
    if n.status == 1 {
        notify::emit(
            &state,
            notify::EVENT_NOTICE_PUBLISHED,
            json!({ "id": hid::enc(n.id), "title": n.title }),
            Some(auth.admin.id), // 邮件推送要排除发布者本人
        );
    }
    Ok(ok(json!({ "id": hid::enc(n.id) })))
}

#[apidoc::title("编辑公告")]
#[apidoc::desc("发布时补 publish_at（草稿不补）")]
#[apidoc::url("/api/v1/notices/{id}")]
#[apidoc::method("PUT")]
#[apidoc::tag("公告")]
#[apidoc::header(name = "Authorization", desc = "Bearer <token>")]
#[apidoc::route_param(name = "id", ty = "string", required, desc = "公告对外 id（hashids 短串）")]
#[apidoc::param(name = "title", ty = "string", required, desc = "标题")]
#[apidoc::param(name = "content", ty = "string", required, desc = "正文")]
#[apidoc::param(name = "status", ty = "int", desc = "状态：1 发布 / 0 草稿")]
#[apidoc::response_status("200")]
#[apidoc::response_status("400")]
pub async fn update(
    State(state): State<AppState>,
    auth: Auth,
    AppPath(id): AppPath<String>,
    AppJson(body): AppJson<NoticeUpdate>,
) -> Result<Json<Value>, ApiError> {
    auth.require("system:notice:edit")?;
    let id = hid::dec(&id)?;
    check_title(&body.title)?;
    check_content(&body.content)?;
    check_status(body.status)?;
    let _config = crate::config_lock::lock().await;

    let n = Notice::query()
        .filter_eq("id", id)
        .map_err(ApiError::from)?
        .one(&state.db)
        .await
        .map_err(ApiError::from)?
        .ok_or(ApiError::NotFound)?;
    let old_status = n.status;
    let title = body.title.trim().to_string();
    let published_at = publish_at(body.status, n.published_at);
    let updated_at = now();
    // 只写本接口负责的列，并以读快照里的状态做 CAS：整行 update 会把并发改的状态写回去，
    // 也会让通知事件重复/漏发。
    let affected = state
        .db
        .execute(
            "UPDATE notice SET title = ?, content = ?, status = ?, published_at = ?, updated_at = ? \
             WHERE id = ? AND status = ?",
            &[
                DbValue::from(title.clone()),
                DbValue::from(body.content),
                DbValue::from(body.status),
                DbValue::from(published_at),
                DbValue::from(updated_at),
                DbValue::from(id),
                DbValue::from(old_status),
            ],
        )
        .await
        .map_err(ApiError::from)?;
    if affected == 0 {
        // affected_rows 只数真正变化的行：重读区分「无变化」与「状态被并发改了」
        let current = Notice::query()
            .filter_eq("id", id)
            .map_err(ApiError::from)?
            .one(&state.db)
            .await
            .map_err(ApiError::from)?
            .ok_or(ApiError::NotFound)?;
        if current.status != old_status {
            return Err(ApiError::BadRequest("公告状态已被修改，请刷新后重试".into()));
        }
    } else if old_status != 1 && body.status == 1 {
        // 通知事件（项 6）只在**状态跃迁**时发：草稿→发布发一次，已发布的公告改标题
        // 再保存不发（否则每改一个字全体 webhook 订阅者都被打一下）。
        notify::emit(
            &state,
            notify::EVENT_NOTICE_PUBLISHED,
            json!({ "id": hid::enc(id), "title": title }),
            Some(auth.admin.id), // 邮件推送要排除发布者本人
        );
    }
    Ok(ok(Value::Null))
}

/// 只切状态（发布 / 取消发布）。列表行已不带正文，前端不能再拿 list 行的
/// title + content 走整篇 update —— 这里补一条窄接口，发布语义与 update 一致。
#[apidoc::title("发布 / 取消发布公告")]
#[apidoc::desc("只改状态：发布时补 publish_at（已发布过的保留旧值），状态跃迁才发通知事件")]
#[apidoc::url("/api/v1/notices/{id}/status")]
#[apidoc::method("PUT")]
#[apidoc::tag("公告")]
#[apidoc::header(name = "Authorization", desc = "Bearer <token>")]
#[apidoc::route_param(name = "id", ty = "string", required, desc = "公告对外 id（hashids 短串）")]
#[apidoc::param(name = "status", ty = "int", required, desc = "状态：1 发布 / 0 草稿")]
#[apidoc::response_status("200")]
#[apidoc::response_status("404")]
#[apidoc::returned(name = "data", ty = "null", desc = "无数据（成功时固定为 null）")]
pub async fn set_status(
    State(state): State<AppState>,
    auth: Auth,
    AppPath(id): AppPath<String>,
    AppJson(body): AppJson<NoticeStatus>,
) -> Result<Json<Value>, ApiError> {
    auth.require("system:notice:edit")?;
    let id = hid::dec(&id)?;
    check_status(body.status)?;
    let _config = crate::config_lock::lock().await;
    let n = Notice::query()
        .filter_eq("id", id)
        .map_err(ApiError::from)?
        .one(&state.db)
        .await
        .map_err(ApiError::from)?
        .ok_or(ApiError::NotFound)?;
    let old_status = n.status;
    let published_at = publish_at(body.status, n.published_at);
    // 只写状态相关的三列，并以读快照里的状态做 CAS：整行 update 会把读快照里的
    // title/content/created_by 写回去，抹掉并发编辑。published_at 仍遵守「首次发布才写」。
    let affected = state
        .db
        .execute(
            "UPDATE notice SET status = ?, published_at = ?, updated_at = ? \
             WHERE id = ? AND status = ?",
            &[
                DbValue::from(body.status),
                DbValue::from(published_at),
                DbValue::from(now()),
                DbValue::from(id),
                DbValue::from(old_status),
            ],
        )
        .await
        .map_err(ApiError::from)?;
    if affected == 0 {
        let current = Notice::query()
            .filter_eq("id", id)
            .map_err(ApiError::from)?
            .one(&state.db)
            .await
            .map_err(ApiError::from)?
            .ok_or(ApiError::NotFound)?;
        if current.status != body.status {
            return Err(ApiError::BadRequest("公告状态已被修改，请刷新后重试".into()));
        }
        return Ok(ok(Value::Null));
    }
    if old_status != 1 && body.status == 1 {
        // CAS 成功后重读标题：多实例下可能刚被并发改过标题（事件别带旧标题）
        let title = Notice::query()
            .filter_eq("id", id)
            .map_err(ApiError::from)?
            .one(&state.db)
            .await
            .map_err(ApiError::from)?
            .map(|cur| cur.title)
            .unwrap_or_else(|| n.title.clone());
        notify::emit(
            &state,
            notify::EVENT_NOTICE_PUBLISHED,
            json!({ "id": hid::enc(n.id), "title": title }),
            Some(auth.admin.id), // 邮件推送要排除发布者本人
        );
    }
    Ok(ok(Value::Null))
}

/// 删公告连带删它的已读记录**和配图附件行**，**同一事务**（与字典的级联删一致）：
/// 残留的已读行/附件行都是指向已删对象的垃圾。文件本身不删 —— 交给
/// `attach_orphan_clean` 定时收（那里有保护期，能兜住落盘与落库之间的缝）。
#[apidoc::title("删除公告")]
#[apidoc::desc("连带删它的已读记录与配图附件行，同一事务；磁盘文件交给附件孤儿清理")]
#[apidoc::url("/api/v1/notices/{id}")]
#[apidoc::method("DELETE")]
#[apidoc::tag("公告")]
#[apidoc::header(name = "Authorization", desc = "Bearer <token>")]
#[apidoc::route_param(name = "id", ty = "string", required, desc = "公告对外 id（hashids 短串）")]
#[apidoc::response_status("200")]
#[apidoc::response_status("404")]
pub async fn remove(
    State(state): State<AppState>,
    auth: Auth,
    AppPath(id): AppPath<String>,
) -> Result<Json<Value>, ApiError> {
    auth.require("system:notice:remove")?;
    let id = hid::dec(&id)?;
    let _config = crate::config_lock::lock().await;
    Notice::query()
        .filter_eq("id", id)
        .map_err(ApiError::from)?
        .one(&state.db)
        .await
        .map_err(ApiError::from)?
        .ok_or(ApiError::NotFound)?;

    // notice_read 是复合主键（notice_id, admin_id），按主键删不适用，走带参裸 SQL；
    // Db 层没有事务，事务开在 Pool::get() 拿到的连接上（三条删除必须在同一个连接上）。
    let mut conn = state.db.get().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let result = async {
        conn.execute("DELETE FROM notice_read WHERE notice_id = ?", &[DbValue::from(id)]).await?;
        // 配图附件行跟着走；文件留在盘上，由 attach_orphan_clean 按「无行引用」回收
        conn.execute(
            "DELETE FROM attachment WHERE entity_type = 'notice' AND entity_id = ?",
            &[DbValue::from(id)],
        )
        .await?;
        conn.execute("DELETE FROM notice WHERE id = ?", &[DbValue::from(id)]).await?;
        Ok::<(), OrmError>(())
    }
    .await;
    match result {
        Ok(()) => conn.commit().await.map_err(ApiError::from)?,
        Err(e) => {
            let _ = conn.rollback().await;
            return Err(e.into());
        }
    }
    Ok(ok(Value::Null))
}

mod user;
pub use user::{detail, read, unread};

#[cfg(test)]
mod tests;
