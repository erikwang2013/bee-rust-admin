// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
use async_trait::async_trait;

use crate::rest::RestEngine;
use crate::{
    AggResult, Aggregations, BulkResult, Document, DocumentId, Mapping, ScrollHandle, SearchEngine,
    SearchError, SearchQuery, SearchResult,
};

/// Elasticsearch driver backed by its REST API.
pub struct Elasticsearch(RestEngine);

impl Elasticsearch {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self(RestEngine::new(base_url, "elasticsearch"))
    }
}

#[async_trait]
impl SearchEngine for Elasticsearch {
    async fn create_index(&self, name: &str, mapping: Option<Mapping>) -> Result<(), SearchError> {
        self.0.create_index(name, mapping).await
    }

    async fn delete_index(&self, name: &str) -> Result<(), SearchError> {
        self.0.delete_index(name).await
    }

    async fn index(&self, index: &str, id: DocumentId, doc: Document) -> Result<(), SearchError> {
        self.0.index(index, id, doc).await
    }

    async fn bulk_index(
        &self,
        index: &str,
        docs: &[(DocumentId, Document)],
    ) -> Result<BulkResult, SearchError> {
        self.0.bulk_index(index, docs).await
    }

    async fn get(&self, index: &str, id: &DocumentId) -> Result<Option<Document>, SearchError> {
        self.0.get(index, id).await
    }

    async fn delete(&self, index: &str, id: &DocumentId) -> Result<(), SearchError> {
        self.0.delete(index, id).await
    }

    async fn search(&self, index: &str, query: SearchQuery) -> Result<SearchResult, SearchError> {
        self.0.search(index, query).await
    }

    async fn search_scroll(
        &self,
        index: &str,
        query: SearchQuery,
        keep_alive: &str,
    ) -> Result<SearchResult, SearchError> {
        self.0.search_scroll(index, query, keep_alive).await
    }

    async fn scroll(&self, handle: ScrollHandle) -> Result<SearchResult, SearchError> {
        self.0.scroll(handle).await
    }

    async fn aggregate(&self, index: &str, aggs: Aggregations) -> Result<AggResult, SearchError> {
        self.0.aggregate(index, aggs).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::{get, post};

    async fn mock(routes: Vec<(&str, axum::routing::MethodRouter)>) -> String {
        let mut app = axum::Router::new();
        for (path, router) in routes {
            app = app.route(path, router);
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    fn hit_payload() -> serde_json::Value {
        serde_json::json!({
            "hits": {
                "total": { "value": 1 },
                "hits": [{ "_id": "1", "_score": 0.5, "_source": { "title": "hello" } }]
            }
        })
    }

    #[tokio::test]
    async fn get_returns_document() {
        let base = mock(vec![(
            "/posts/_doc/1",
            get(|| async {
                (StatusCode::OK, axum::Json(serde_json::json!({"_source": {"title": "hello"}})))
            }),
        )])
        .await;
        let engine = Elasticsearch::new(base);
        let doc = engine.get("posts", &"1".into()).await.unwrap().unwrap();
        assert_eq!(doc["title"], "hello");
    }

    #[tokio::test]
    async fn get_missing_document_returns_none() {
        let base = mock(vec![("/posts/_doc/404", get(|| async { StatusCode::NOT_FOUND }))]).await;
        let engine = Elasticsearch::new(base);
        assert!(engine.get("posts", &"404".into()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn search_parses_hits_and_total() {
        let base = mock(vec![(
            "/posts/_search",
            post(|| async { (StatusCode::OK, axum::Json(hit_payload())) }),
        )])
        .await;
        let engine = Elasticsearch::new(base);
        let res = engine.search("posts", serde_json::json!({"match_all": {}})).await.unwrap();
        assert_eq!(res.total, 1);
        assert_eq!(res.hits[0].id, "1");
        assert_eq!(res.hits[0].source["title"], "hello");
    }

    #[tokio::test]
    async fn bulk_index_parses_item_count() {
        let base = mock(vec![(
            "/_bulk",
            post(|req: Request<Body>| async move {
                let body = axum::body::to_bytes(req.into_body(), 4096).await.unwrap();
                let text = String::from_utf8(body.to_vec()).unwrap();
                assert_eq!(text.lines().count(), 4, "2 docs = 2 action + 2 doc lines");
                (
                    StatusCode::OK,
                    axum::Json(serde_json::json!({"errors": false, "items": [{}, {}]})),
                )
            }),
        )])
        .await;
        let engine = Elasticsearch::new(base);
        let res = engine
            .bulk_index(
                "posts",
                &[
                    ("1".into(), serde_json::json!({"a": 1})),
                    ("2".into(), serde_json::json!({"a": 2})),
                ],
            )
            .await
            .unwrap();
        assert_eq!(res.indexed, 2);
    }

    #[tokio::test]
    async fn bulk_index_reports_partial_failures() {
        let base = mock(vec![(
            "/_bulk",
            post(|| async {
                (
                    StatusCode::OK,
                    axum::Json(serde_json::json!({
                        "errors": true,
                        "items": [
                            {"index": {"status": 201}},
                            {"index": {"status": 400, "error": {"type": "mapper_parsing_exception", "reason": "boom"}}}
                        ]
                    })),
                )
            }),
        )])
        .await;
        let engine = Elasticsearch::new(base);
        let res = engine
            .bulk_index(
                "posts",
                &[
                    ("1".into(), serde_json::json!({"a": 1})),
                    ("2".into(), serde_json::json!({"a": 2})),
                ],
            )
            .await
            .unwrap();
        assert_eq!(res.indexed, 1);
        assert_eq!(res.errors.len(), 1);
        assert!(res.errors[0].contains("mapper_parsing_exception"));
    }

    #[tokio::test]
    async fn aggregate_extracts_aggs_payload() {
        let base = mock(vec![(
            "/posts/_search",
            post(|| async {
                (
                    StatusCode::OK,
                    axum::Json(serde_json::json!({"aggregations": {"avg_score": {"value": 42.0}}})),
                )
            }),
        )])
        .await;
        let engine = Elasticsearch::new(base);
        let res = engine
            .aggregate("posts", serde_json::json!({"avg_score": {"avg": {"field": "score"}}}))
            .await
            .unwrap();
        assert_eq!(res["avg_score"]["value"], 42.0);
    }

    #[tokio::test]
    async fn search_scroll_returns_a_cursor_and_scroll_advances_it() {
        let base = mock(vec![
            (
                "/posts/_search",
                post(|req: Request<Body>| async move {
                    assert_eq!(req.uri().query(), Some("scroll=5m"));
                    let mut payload = hit_payload();
                    payload["_scroll_id"] = serde_json::json!("cursor-1");
                    (StatusCode::OK, axum::Json(payload))
                }),
            ),
            (
                "/_search/scroll",
                post(|req: Request<Body>| async move {
                    let body = axum::body::to_bytes(req.into_body(), 4096).await.unwrap();
                    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(v["scroll_id"], "cursor-1");
                    assert_eq!(v["scroll"], "1m");
                    let mut payload = hit_payload();
                    payload["_scroll_id"] = serde_json::json!("cursor-2");
                    (StatusCode::OK, axum::Json(payload))
                }),
            ),
        ])
        .await;
        let engine = Elasticsearch::new(base);
        let first = engine
            .search_scroll("posts", serde_json::json!({"match_all": {}}), "5m")
            .await
            .unwrap();
        assert_eq!(first.scroll_id.as_deref(), Some("cursor-1"));

        let next = engine.scroll(first.scroll_id.unwrap()).await.unwrap();
        assert_eq!(next.scroll_id.as_deref(), Some("cursor-2"));
        assert_eq!(next.total, 1);
    }
}
