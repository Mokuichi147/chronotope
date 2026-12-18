//! HTTP Agent API。
//!
//! - `POST /v1/query`  … JSON Query DSL（`budget_ms` 必須）
//! - `POST /v1/write`  … 意味的書き込み API（`op` で操作を指定）
//! - `GET  /v1/resources/{id}` … Tier 0 参照
//! - `GET  /v1/freshness?branch=` … Projection の鮮度
//! - `GET  /v1/export/rdf?branch=` … N-Triples（再配布可能な承認済み主張のみ）
//! - `POST /v1/materialize` … Materializer を即時実行
//! - `POST /v1/ingest/text` … テキストから主張を抽出して取り込む（規則ベース、または渡された抽出結果）
//!
//! 認証は前段のゲートウェイで行う前提で、主体はヘッダ
//! `x-chronotope-principal` / `x-chronotope-kind` / `x-chronotope-groups` / `x-chronotope-curator` /
//! `x-chronotope-on-behalf-of` から作る。ヘッダが無い場合は匿名エージェント
//! （公開情報のみ・proposed でしか書けない・会話履歴は記録できない）として扱う。
//! `x-chronotope-on-behalf-of` は、所有者から委任されたエージェントが所有者の非公開データ
//! （会話履歴など）を扱うためのもので、ゲートウェイが委任を確認したときだけ付ける。
//!
//! 別のプログラムの中で動かすときは、[`router`] と [`spawn_materializer`] を使う。
//! 待ち受けと止め方は呼び出し側が決める。

use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chronotope_core::model::{ActorKind, ActorRef, Principal};
use chronotope_core::{BranchId, Error};
use chronotope_engine::{KnowledgeBase, QueryRequest, WriteRequest};
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// ハンドラと Materializer が共有する KnowledgeBase。
pub type Shared = Arc<RwLock<KnowledgeBase>>;

struct ApiError(Error);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match &self.0 {
            Error::NotFound(_) => StatusCode::NOT_FOUND,
            Error::Invalid(_) | Error::Parse(_) => StatusCode::BAD_REQUEST,
            Error::Forbidden(_) => StatusCode::FORBIDDEN,
            Error::Conflict(_) | Error::Cycle(_) => StatusCode::CONFLICT,
            Error::Incomparable(_) | Error::DepthExceeded(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Error::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, Json(json!({ "error": { "code": self.0.code(), "message": self.0.to_string() } }))).into_response()
    }
}

impl From<Error> for ApiError {
    fn from(e: Error) -> Self {
        ApiError(e)
    }
}

fn principal(h: &HeaderMap) -> Principal {
    let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty());
    let kind = match get("x-chronotope-kind") {
        Some("human") => ActorKind::Human,
        Some("crawler") => ActorKind::Crawler,
        Some("sensor") => ActorKind::Sensor,
        _ => ActorKind::Agent,
    };
    let id = get("x-chronotope-principal").unwrap_or("anonymous").to_string();
    let groups = get("x-chronotope-groups").map(|g| g.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()).unwrap_or_default();
    // AI エージェントはキュレーターになれない。
    let curator = kind == ActorKind::Human && get("x-chronotope-curator") == Some("true");
    let on_behalf_of = get("x-chronotope-on-behalf-of").map(str::to_string);
    Principal { actor: ActorRef { id, kind }, groups, curator, on_behalf_of }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, Error> + Send + 'static) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f).await.map_err(|e| ApiError(Error::Storage(format!("worker panicked: {e}"))))?.map_err(ApiError)
}

/// 読み込み用のロック。同じディレクトリへほかのプロセスが書いていれば、先に取り込む。
fn read_fresh(kb: &Shared) -> Result<parking_lot::RwLockReadGuard<'_, KnowledgeBase>, Error> {
    if kb.read().has_updates() {
        kb.write().refresh()?;
    }
    Ok(kb.read())
}

async fn query(State(kb): State<Shared>, headers: HeaderMap, body: String) -> Result<impl IntoResponse, ApiError> {
    let p = principal(&headers);
    let req: QueryRequest = serde_json::from_str(&body).map_err(|e| ApiError(Error::invalid(format!("query: {e}"))))?;
    let r = blocking(move || read_fresh(&kb)?.query(&p, &req)).await?;
    Ok(Json(r))
}

async fn write(State(kb): State<Shared>, headers: HeaderMap, body: String) -> Result<impl IntoResponse, ApiError> {
    let p = principal(&headers);
    let req: WriteRequest = serde_json::from_str(&body).map_err(|e| ApiError(Error::invalid(format!("write: {e}"))))?;
    let r = blocking(move || kb.write().write(&p, req)).await?;
    Ok(Json(r))
}

async fn resource(State(kb): State<Shared>, headers: HeaderMap, Path(id): Path<String>) -> Result<impl IntoResponse, ApiError> {
    let p = principal(&headers);
    let body = json!({ "op": "lookup", "id": id, "budget_ms": 50 }).to_string();
    let r = blocking(move || read_fresh(&kb)?.query_json(&p, &body)).await?;
    Ok(Json(r))
}

#[derive(Deserialize)]
struct BranchParam {
    #[serde(default)]
    branch: Option<String>,
}

fn branch_of(kb: &KnowledgeBase, b: &Option<String>) -> Result<BranchId, Error> {
    match b {
        None => Ok(BranchId::main()),
        Some(name) => kb.store().branch_id(name).ok_or_else(|| Error::not_found(format!("branch `{name}`"))),
    }
}

async fn freshness(State(kb): State<Shared>, Query(q): Query<BranchParam>) -> Result<impl IntoResponse, ApiError> {
    let r = blocking(move || {
        let kb = read_fresh(&kb)?;
        kb.freshness(branch_of(&kb, &q.branch)?)
    })
    .await?;
    Ok(Json(r))
}

async fn export_rdf(State(kb): State<Shared>, Query(q): Query<BranchParam>) -> Result<impl IntoResponse, ApiError> {
    let r = blocking(move || {
        let kb = read_fresh(&kb)?;
        kb.export_ntriples(branch_of(&kb, &q.branch)?)
    })
    .await?;
    Ok(([("content-type", "application/n-triples; charset=utf-8")], r))
}

#[derive(Deserialize)]
struct IngestText {
    document: chronotope_extract::Document,
    /// 外部抽出器の出力（省略時は組み込みの規則ベース抽出器）。
    #[serde(default)]
    extraction: Option<chronotope_extract::Extraction>,
    #[serde(default)]
    dry_run: bool,
}

async fn ingest_text(State(kb): State<Shared>, headers: HeaderMap, body: String) -> Result<impl IntoResponse, ApiError> {
    let p = principal(&headers);
    let req: IngestText = serde_json::from_str(&body).map_err(|e| ApiError(Error::invalid(format!("ingest: {e}"))))?;
    let r = blocking(move || {
        let x = match req.extraction {
            Some(x) => x,
            None => chronotope_extract::RuleExtractor::from_kb(&*read_fresh(&kb)?).extract(&req.document),
        };
        chronotope_extract::ingest(&mut kb.write(), &p, &req.document, &x, &chronotope_extract::IngestOptions { dry_run: req.dry_run })
    })
    .await?;
    Ok(Json(r))
}

async fn materialize(State(kb): State<Shared>) -> Result<impl IntoResponse, ApiError> {
    let n = blocking(move || kb.write().materialize_all()).await?;
    Ok(Json(json!({ "processed": n })))
}

/// `shared` に少しずつ Projection を反映するタスクを、今の tokio ランタイムで動かす。
///
/// 結果整合: 書き込みは無効化キューに積むだけで、ここで `interval_ms` ごとに
/// `materialize_batch` 件ずつ更新する。止めるときは返したハンドルを `abort` する。
pub fn spawn_materializer(shared: Shared, interval_ms: u64) -> tokio::task::JoinHandle<()> {
    let batch = shared.read().config().materialize_batch;
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(interval_ms.max(10)));
        loop {
            tick.tick().await;
            let kb = shared.clone();
            let res = tokio::task::spawn_blocking(move || {
                let mut kb = kb.write();
                // 同じディレクトリへほかのプロセスが書いた分も、ここで取り込んで反映する。
                kb.refresh()?;
                kb.materialize(batch)
            })
            .await;
            match res {
                Ok(Ok(stats)) => {
                    let processed: usize = stats.iter().map(|(_, s)| s.processed).sum();
                    if processed > 0 {
                        tracing::debug!(processed, "materialized");
                    }
                }
                Ok(Err(e)) => tracing::error!(error = %e, "materializer failed"),
                Err(e) => tracing::error!(error = %e, "materializer panicked"),
            }
        }
    })
}

/// Agent API の全ルート。リクエスト本文は `max_body_bytes` まで受け付ける。
pub fn router(shared: Shared, max_body_bytes: usize) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/query", post(query))
        .route("/v1/write", post(write))
        .route("/v1/resources/{id}", get(resource))
        .route("/v1/freshness", get(freshness))
        .route("/v1/export/rdf", get(export_rdf))
        .route("/v1/materialize", post(materialize))
        .route("/v1/ingest/text", post(ingest_text))
        // 大きなツール結果・添付も 1 イベントとして受け付ける（読み出しはページ単位）。
        .layer(DefaultBodyLimit::max(max_body_bytes))
        .with_state(shared)
}

/// `addr` で待ち受け、Ctrl-C で止まる。
pub async fn serve(kb: KnowledgeBase, addr: &str, interval_ms: u64, max_body_bytes: usize) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let shared: Shared = Arc::new(RwLock::new(kb));
    spawn_materializer(shared.clone(), interval_ms);
    let app = router(shared, max_body_bytes);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "chronotope agent API listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
