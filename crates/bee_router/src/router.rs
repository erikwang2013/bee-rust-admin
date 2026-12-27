// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
use std::sync::Arc;
use std::time::Duration;

use axum::Router as AxumRouter;
use axum::http::StatusCode;
use axum::middleware::from_fn_with_state;
use axum::response::{IntoResponse, Response};
use axum::routing::MethodRouter;
use bee_cache::Cache;
use bee_session::Session;
use bee_template::TemplateEngine;

use crate::context::CookieOptions;
use crate::latency::{LatencyConfig, middleware as latency_middleware};
use crate::{Context, Controller, Filter};

/// 统一错误信封 `{code,msg,data}`，保证 /api/v1 的错误响应也是 JSON。
fn error_response(status: StatusCode, msg: &'static str) -> Response {
    (
        status,
        axum::Json(serde_json::json!({
            "code": status.as_u16(),
            "msg": msg,
            "data": serde_json::Value::Null,
        })),
    )
        .into_response()
}

/// Shared request-pipeline resources for [`RouteGroup::controller`]: the
/// session cache and TTL, template engine, optional filter chain and session
/// cookie attributes. Register it with [`Router::context`].
#[derive(Clone)]
pub struct ContextConfig {
    cache: Arc<dyn Cache>,
    ttl: Duration,
    templates: Arc<TemplateEngine>,
    filters: Vec<Arc<dyn Filter>>,
    cookie_options: CookieOptions,
}

impl ContextConfig {
    /// Session TTL defaults to one hour; cookie attributes default to
    /// [`CookieOptions::default`].
    pub fn new(cache: Arc<dyn Cache>, templates: Arc<TemplateEngine>) -> Self {
        Self {
            cache,
            ttl: Duration::from_secs(3600),
            templates,
            filters: Vec::new(),
            cookie_options: CookieOptions::default(),
        }
    }

    /// Session TTL written to the cache and refreshed on every access.
    pub fn ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Append a [`Filter`] to the controller pipeline (run in registration order).
    pub fn filter(mut self, filter: impl Filter + 'static) -> Self {
        self.filters.push(Arc::new(filter));
        self
    }

    /// Append a shared [`Filter`] to the controller pipeline.
    pub fn filter_arc(mut self, filter: Arc<dyn Filter>) -> Self {
        self.filters.push(filter);
        self
    }

    /// Attributes written on the session `Set-Cookie` header.
    pub fn cookie_options(mut self, options: CookieOptions) -> Self {
        self.cookie_options = options;
        self
    }
}

/// A declarative router that collects named routes and builds an
/// [`axum::Router`]. Routes are organised into [`RouteGroup`]s via
/// the [`ns`](Router::ns) method.
///
/// The state type `S` is the router's shared state, passed to handlers
/// through axum extractors such as [`axum::extract::State`]. Stateless
/// usage keeps the default `S = ()`.
pub struct Router<S = ()> {
    routes: Vec<(String, MethodRouter<S>)>,
    body_limit: usize,
    /// 默认请求超时；没有被 [`Router::timeout_for`] 前缀命中的路由用它。
    timeout: Duration,
    /// 按路径前缀覆盖的超时，匹配时取最长前缀。
    timeout_overrides: Vec<(String, Duration)>,
    latency: Option<LatencyConfig>,
    context: Option<Arc<ContextConfig>>,
}

/// 选最长匹配前缀的超时；没有前缀命中时用 `default`。
fn pick_timeout(default: Duration, overrides: &[(String, Duration)], path: &str) -> Duration {
    overrides
        .iter()
        .filter(|(prefix, _)| path.starts_with(prefix.as_str()))
        .max_by_key(|(prefix, _)| prefix.len())
        .map_or(default, |(_, timeout)| *timeout)
}

impl<S> Router<S> {
    pub fn new() -> Self {
        Self {
            routes: Vec::new(),
            body_limit: 2 * 1024 * 1024,
            timeout: Duration::from_secs(30),
            timeout_overrides: Vec::new(),
            latency: None,
            context: None,
        }
    }

    /// Enable [`RouteGroup::controller`] routes: supplies the session cache,
    /// template engine, filters and cookie options the [`Context`] pipeline
    /// uses. Required before registering any controller.
    pub fn context(mut self, config: ContextConfig) -> Self {
        self.context = Some(Arc::new(config));
        self
    }

    pub fn ns<F>(mut self, prefix: &str, f: F) -> Self
    where
        F: FnOnce(RouteGroup<S>) -> RouteGroup<S>,
    {
        let group = RouteGroup {
            prefix: prefix.to_string(),
            routes: Vec::new(),
            context: self.context.clone(),
        };
        let group = f(group);
        self.routes.extend(group.routes);
        self
    }

    /// 设置请求体上限（字节），默认 2 MiB。
    pub fn body_limit(mut self, bytes: usize) -> Self {
        self.body_limit = bytes;
        self
    }

    /// 按路径前缀覆盖请求超时（取最长匹配前缀），未命中的路由仍用默认 30 秒。
    ///
    /// 同步接口（如 CSV 导入）可能合法地跑过 30 秒，用这里放宽。
    pub fn timeout_for(mut self, prefix: &str, timeout: Duration) -> Self {
        self.timeout_overrides.push((prefix.to_string(), timeout));
        self
    }

    /// Enable an opt-in latency budget for `GET`/`HEAD` requests.
    ///
    /// The handler gets [`LatencyConfig::deadline`] minus the configured
    /// fallback reserve; on expiry a public cached response is replayed, or
    /// the request returns `504`. Other methods (including all writes) keep
    /// the router's existing 30-second timeout.
    ///
    /// The deadline bounds the response, not background work: SQLite blocking
    /// queries cannot be cancelled, and Postgres/MySQL/Redis commands continue
    /// server-side. Timed-out GET handlers can continue in a bounded
    /// background task to warm the cache.
    pub fn latency(mut self, config: LatencyConfig) -> Self {
        self.latency = Some(config);
        self
    }

    /// Build the router without supplying state. Handlers using
    /// [`axum::extract::State`] require [`Router::with_state`] instead.
    ///
    /// Every route gets the configured body limit (see [`Router::body_limit`])
    /// and a 30 s request timeout unless overridden per prefix (see
    /// [`Router::timeout_for`]). With [`Router::latency`], `GET`/`HEAD`
    /// additionally get the configured deadline and stale-cache fallback.
    pub fn build(self) -> AxumRouter<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        let Router { routes, body_limit, timeout, timeout_overrides, latency, context: _ } = self;
        let mut router = AxumRouter::new();
        for (path, method_router) in routes {
            let route_timeout = pick_timeout(timeout, &timeout_overrides, &path);
            router = router.route(
                &path,
                method_router.route_layer(
                    // Per-route stack: the error handling must be outside the
                    // timeout so the composed service's error is `Infallible`.
                    tower::ServiceBuilder::new()
                        .layer(axum::error_handling::HandleErrorLayer::new(
                            |err: axum::BoxError| async move {
                                if err.is::<tower::timeout::error::Elapsed>() {
                                    error_response(StatusCode::REQUEST_TIMEOUT, "请求超时")
                                } else {
                                    error_response(
                                        StatusCode::INTERNAL_SERVER_ERROR,
                                        "服务器内部错误",
                                    )
                                }
                            },
                        ))
                        .layer(tower::timeout::TimeoutLayer::new(route_timeout)),
                ),
            );
        }
        // 请求体上限对整棵路由树生效，别下放到单条路由。
        let router = router.layer(axum::extract::DefaultBodyLimit::max(body_limit));
        // Added last, so it is the outermost layer: the latency deadline wins
        // over the 30s timeout for GET/HEAD. A timed-out handler moved to the
        // background still runs inside the inner 30s timeout.
        match latency {
            Some(config) => router.layer(from_fn_with_state(config, latency_middleware)),
            None => router,
        }
    }

    /// Build the router and attach `state`, yielding a fully constructed
    /// [`AxumRouter<()>`](axum::Router) ready to serve.
    pub fn with_state(self, state: S) -> AxumRouter<()>
    where
        S: Clone + Send + Sync + 'static,
    {
        self.build().with_state(state)
    }
}

impl<S> Default for Router<S> {
    fn default() -> Self {
        Self::new()
    }
}

/// A grouping of routes sharing a common URL prefix, created via
/// [`Router::ns`]. Supports get, post, put, and delete, plus [`controller`]
/// for the [`Context`] pipeline.
///
/// [`controller`]: RouteGroup::controller
pub struct RouteGroup<S = ()> {
    prefix: String,
    routes: Vec<(String, MethodRouter<S>)>,
    context: Option<Arc<ContextConfig>>,
}

impl<S> RouteGroup<S> {
    pub fn new(prefix: String) -> Self {
        Self { prefix, routes: Vec::new(), context: None }
    }

    /// Register a [`Controller`] for every HTTP method at `path`. Each request
    /// runs the full [`Context::dispatch`] pipeline: session restore, filters,
    /// `prepare` / `handle` / `finish`, then session persist and `Set-Cookie`.
    ///
    /// # Panics
    ///
    /// Panics when the router was built without [`Router::context`].
    pub fn controller(mut self, path: &str, controller: impl Controller) -> Self
    where
        S: Clone + Send + Sync + 'static,
    {
        let config = self
            .context
            .clone()
            .expect("Router::context(ContextConfig) must be set before registering a controller");
        let controller: Arc<dyn Controller> = Arc::new(controller);
        let handler = move |request: axum::extract::Request| {
            let config = Arc::clone(&config);
            let controller = Arc::clone(&controller);
            async move {
                let mut ctx = Context::new(
                    request,
                    Session::new(Arc::clone(&config.cache), config.ttl),
                    Arc::clone(&config.templates),
                )
                .with_cookie_options(config.cookie_options.clone());
                let filters: Vec<&dyn Filter> = config.filters.iter().map(|f| f.as_ref()).collect();
                match ctx
                    .dispatch(Arc::clone(&config.cache), config.ttl, &filters, controller.as_ref())
                    .await
                {
                    Ok(()) => ctx.into_response(),
                    Err(_) => {
                        (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
                            .into_response()
                    }
                }
            }
        };
        let full = format!("{}{}", self.prefix, path);
        self.routes.push((full, axum::routing::any(handler)));
        self
    }

    pub fn get<H, T>(mut self, path: &str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, S>,
        T: 'static,
        S: Clone + Send + Sync + 'static,
    {
        let full = format!("{}{}", self.prefix, path);
        self.routes.push((full, axum::routing::get(handler)));
        self
    }

    pub fn post<H, T>(mut self, path: &str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, S>,
        T: 'static,
        S: Clone + Send + Sync + 'static,
    {
        let full = format!("{}{}", self.prefix, path);
        self.routes.push((full, axum::routing::post(handler)));
        self
    }

    pub fn put<H, T>(mut self, path: &str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, S>,
        T: 'static,
        S: Clone + Send + Sync + 'static,
    {
        let full = format!("{}{}", self.prefix, path);
        self.routes.push((full, axum::routing::put(handler)));
        self
    }

    pub fn delete<H, T>(mut self, path: &str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, S>,
        T: 'static,
        S: Clone + Send + Sync + 'static,
    {
        let full = format!("{}{}", self.prefix, path);
        self.routes.push((full, axum::routing::delete(handler)));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::{Query, State};
    use axum::http::{Request, StatusCode};
    use serde::Deserialize;
    use tower::ServiceExt;

    #[derive(Deserialize)]
    struct HelloParams {
        name: Option<String>,
    }

    async fn hello(Query(params): Query<HelloParams>) -> String {
        format!("hello {}", params.name.unwrap_or_else(|| "world".into()))
    }

    #[tokio::test]
    async fn stateless_handler_with_query_extractor() {
        let app = Router::new().ns("/api", |ns| ns.get("/hello", hello));
        let res = app
            .build()
            .oneshot(Request::builder().uri("/api/hello?name=rust").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"hello rust");
    }

    #[derive(Clone)]
    struct AppState {
        counter: usize,
    }

    async fn count(State(state): State<AppState>) -> String {
        format!("count={}", state.counter)
    }

    #[tokio::test]
    async fn handler_with_state_extractor() {
        let app = Router::new()
            .ns("/api", |ns| ns.get("/count", count))
            .with_state(AppState { counter: 42 });
        let res = app
            .oneshot(Request::builder().uri("/api/count").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"count=42");
    }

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
}
