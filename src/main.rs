mod crawler;
mod search;

use std::{env, net::SocketAddr, path::PathBuf, sync::Arc};

use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::search::{SearchEngine, SearchError, SearchResponse};

#[derive(Clone)]
struct AppState {
    search: Arc<SearchEngine>,
    crawl_lock: Arc<Mutex<()>>,
    seed_file: PathBuf,
}

#[derive(Debug, Deserialize)]
struct SearchParams {
    q: String,
    page: Option<usize>,
    per_page: Option<usize>,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

#[derive(Serialize)]
struct CrawlResponse {
    pages_indexed: usize,
    pages_skipped: usize,
    warnings: Vec<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let index_path = env::var_os("SEARCH_INDEX_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("data/crawled"));
    let seed_file = env::var_os("CRAWL_SEEDS_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("crawler/seeds.txt"));
    let bind_address: SocketAddr = env::var("SEARCH_BIND")
        .unwrap_or_else(|_| "127.0.0.1:3000".to_owned())
        .parse()?;

    let search = Arc::new(SearchEngine::open(index_path)?);
    let app = Router::new()
        .route("/", get(index_page))
        .route("/favicon.svg", get(favicon))
        .route("/api/health", get(health))
        .route("/api/search", get(search_documents))
        .route("/api/crawl", post(crawl_documents))
        .with_state(AppState {
            search,
            crawl_lock: Arc::new(Mutex::new(())),
            seed_file,
        });

    let listener = tokio::net::TcpListener::bind(bind_address).await?;
    println!("Search server listening on http://{bind_address}");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn index_page() -> Response {
    let mut response = Html(include_str!("../web/index.html")).into_response();
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
    );
    response
}

async fn favicon() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "image/svg+xml")],
        include_str!("../web/favicon.svg"),
    )
}

async fn health(State(state): State<AppState>) -> Result<Json<serde_json::Value>, SearchApiError> {
    let document_count = state
        .search
        .document_count()
        .map_err(|error| SearchApiError(SearchError::Internal(error)))?;
    Ok(Json(serde_json::json!({
        "status": "ok",
        "documents": document_count,
    })))
}

async fn search_documents(
    State(state): State<AppState>,
    Query(params): Query<SearchParams>,
) -> Result<Json<SearchResponse>, SearchApiError> {
    let page = params.page.unwrap_or(1);
    let per_page = params.per_page.unwrap_or(10);
    let response = state
        .search
        .search(&params.q, page, per_page)
        .map_err(SearchApiError::from)?;
    Ok(Json(response))
}

async fn crawl_documents(
    State(state): State<AppState>,
) -> Result<Json<CrawlResponse>, CrawlApiError> {
    let _guard = state
        .crawl_lock
        .clone()
        .try_lock_owned()
        .map_err(|_| CrawlApiError::Busy)?;
    let outcome = crawler::crawl(&state.seed_file)
        .await
        .map_err(CrawlApiError::Internal)?;
    let pages_indexed = outcome.documents.len();
    state
        .search
        .index_documents(outcome.documents)
        .map_err(CrawlApiError::Internal)?;
    Ok(Json(CrawlResponse {
        pages_indexed,
        pages_skipped: outcome.pages_skipped,
        warnings: outcome.warnings,
    }))
}

struct SearchApiError(SearchError);

enum CrawlApiError {
    Busy,
    Internal(anyhow::Error),
}

impl From<SearchError> for SearchApiError {
    fn from(error: SearchError) -> Self {
        Self(error)
    }
}

impl IntoResponse for SearchApiError {
    fn into_response(self) -> Response {
        match self.0 {
            SearchError::InvalidQuery(message) => (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse { error: message }),
            )
                .into_response(),
            SearchError::Internal(error) => {
                eprintln!("search request failed: {error:#}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        error: "The search request could not be completed.".to_owned(),
                    }),
                )
                    .into_response()
            }
        }
    }
}

impl IntoResponse for CrawlApiError {
    fn into_response(self) -> Response {
        match self {
            Self::Busy => (
                StatusCode::CONFLICT,
                Json(ErrorResponse {
                    error: "A crawl is already running.".to_owned(),
                }),
            )
                .into_response(),
            Self::Internal(error) => {
                eprintln!("crawl request failed: {error:#}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        error: "The crawl could not be completed.".to_owned(),
                    }),
                )
                    .into_response()
            }
        }
    }
}
