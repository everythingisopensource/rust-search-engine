mod cluster;
mod crawler;
mod search;

use std::{env, net::SocketAddr, path::PathBuf, sync::Arc};

use anyhow::Context;
use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::search::{SearchEngine, SearchError, SearchResponse};

#[derive(Clone)]
struct AppState {
    search: Arc<SearchEngine>,
    crawl_lock: Arc<Mutex<()>>,
    crawl_authorization: Option<HeaderValue>,
    crawl_max_resources: usize,
    cluster_peers: Vec<url::Url>,
    cluster_authorization: Option<HeaderValue>,
    cluster_client: Client,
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
    resources_processed: usize,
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
    let crawl_max_resources = match env::var("CRAWL_MAX_RESOURCES") {
        Ok(value) => value
            .parse::<usize>()
            .with_context(|| format!("CRAWL_MAX_RESOURCES must be an integer: {value}"))?,
        Err(env::VarError::NotPresent) => crawler::DEFAULT_MAX_RESOURCES_PER_RUN,
        Err(error) => return Err(error).context("CRAWL_MAX_RESOURCES is not valid Unicode"),
    };
    if !(1..=crawler::MAX_RESOURCES_PER_RUN).contains(&crawl_max_resources) {
        anyhow::bail!(
            "CRAWL_MAX_RESOURCES must be between 1 and {}",
            crawler::MAX_RESOURCES_PER_RUN
        );
    }
    let bind_address: SocketAddr = env::var("SEARCH_BIND")
        .unwrap_or_else(|_| "127.0.0.1:3000".to_owned())
        .parse()?;
    let shard_list = match env::var("SEARCH_CLUSTER_SHARDS") {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(error) => return Err(error).context("SEARCH_CLUSTER_SHARDS is not valid Unicode"),
    };
    let cluster_peers = cluster::parse_shard_urls(
        shard_list.as_deref(),
        bind_address.port(),
        bind_address.ip(),
    )?;
    let cluster_token = match env::var("SEARCH_CLUSTER_TOKEN") {
        Ok(token) => Some(token),
        Err(env::VarError::NotPresent) => None,
        Err(error) => return Err(error).context("SEARCH_CLUSTER_TOKEN is not valid Unicode"),
    };
    let cluster_authorization = cluster::cluster_authorization(cluster_token.as_deref())?;
    if !cluster_peers.is_empty() && cluster_authorization.is_none() {
        anyhow::bail!("SEARCH_CLUSTER_TOKEN is required when SEARCH_CLUSTER_SHARDS is configured");
    }
    let cluster_client = Client::builder()
        .connect_timeout(std::time::Duration::from_secs(2))
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .context("could not create the cluster HTTP client")?;
    let crawl_token = match env::var("CRAWL_API_TOKEN") {
        Ok(token) => Some(token),
        Err(env::VarError::NotPresent) => None,
        Err(error) => return Err(error).context("CRAWL_API_TOKEN is not valid Unicode"),
    };
    let crawl_authorization = crawl_authorization(crawl_token.as_deref())?;
    if !bind_address.ip().is_loopback() && crawl_authorization.is_none() {
        anyhow::bail!("CRAWL_API_TOKEN is required when SEARCH_BIND is not a loopback address");
    }

    let search = Arc::new(SearchEngine::open(index_path)?);
    let app = Router::new()
        .route("/", get(index_page))
        .route("/favicon.svg", get(favicon))
        .route("/app.css", get(stylesheet))
        .route("/app.js", get(script))
        .route("/api/health", get(health))
        .route("/api/cluster/health", get(cluster_health))
        .route("/api/cluster/shard-search", get(shard_search))
        .route("/api/search", get(search_documents))
        .route("/api/crawl", post(crawl_documents))
        .with_state(AppState {
            search,
            crawl_lock: Arc::new(Mutex::new(())),
            crawl_authorization,
            crawl_max_resources,
            cluster_peers,
            cluster_authorization,
            cluster_client,
            seed_file,
        });

    let listener = tokio::net::TcpListener::bind(bind_address).await?;
    println!("Search server listening on http://{bind_address}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
        let result = match terminate {
            Ok(mut terminate) => {
                tokio::select! {
                    result = wait_for_ctrl_c() => result,
                    _ = terminate.recv() => Ok(()),
                }
            }
            Err(error) => {
                eprintln!("could not install SIGTERM handler: {error}; waiting for Ctrl-C");
                wait_for_ctrl_c().await
            }
        };
        if let Err(error) = result {
            eprintln!("could not wait for shutdown signal: {error}");
        }
    }

    #[cfg(not(unix))]
    wait_for_ctrl_c()
        .await
        .unwrap_or_else(|error| eprintln!("could not wait for shutdown signal: {error}"));
}

async fn wait_for_ctrl_c() -> std::io::Result<()> {
    loop {
        match tokio::signal::ctrl_c().await {
            Ok(()) => return Ok(()),
            Err(error) => eprintln!("could not wait for Ctrl-C: {error}; retrying"),
        }
    }
}

async fn index_page() -> Response {
    let mut response = Html(include_str!("../web/index.html")).into_response();
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; style-src 'self'; script-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    response
}

async fn stylesheet() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../web/app.css"),
    )
}

async fn script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../web/app.js"),
    )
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
        .map_err(|error| SearchApiError::from(SearchError::Internal(error)))?;
    Ok(Json(serde_json::json!({
        "status": "ok",
        "documents": document_count,
    })))
}

async fn cluster_health(State(state): State<AppState>) -> Json<cluster::ClusterHealth> {
    Json(cluster::health(state.cluster_peers.len() + 1))
}

async fn shard_search(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<SearchParams>,
) -> Result<Json<SearchResponse>, SearchApiError> {
    let authorized = state
        .cluster_authorization
        .as_ref()
        .is_some_and(|expected| {
            headers
                .get(header::AUTHORIZATION)
                .is_some_and(|actual| constant_time_eq(actual.as_bytes(), expected.as_bytes()))
        });
    if !authorized {
        return Err(SearchApiError::ClusterUnauthorized);
    }
    let response = state
        .search
        .search(
            &params.q,
            params.page.unwrap_or(1),
            params.per_page.unwrap_or(10),
        )
        .map_err(SearchApiError::from)?;
    Ok(Json(response))
}

async fn search_documents(
    State(state): State<AppState>,
    Query(params): Query<SearchParams>,
) -> Result<Json<SearchResponse>, SearchApiError> {
    let page = params.page.unwrap_or(1);
    let per_page = params.per_page.unwrap_or(10);
    let response = if state.cluster_peers.is_empty() {
        state
            .search
            .search(&params.q, page, per_page)
            .map_err(SearchApiError::from)?
    } else {
        let requested_window = page
            .saturating_sub(1)
            .saturating_mul(per_page)
            .saturating_add(per_page);
        if requested_window > cluster::MAX_FEDERATED_WINDOW {
            return Err(SearchApiError::InvalidRequest(format!(
                "Distributed search supports the first {} results.",
                cluster::MAX_FEDERATED_WINDOW
            )));
        }
        let authorization = state
            .cluster_authorization
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("cluster authorization is not configured"))
            .map_err(SearchApiError::Cluster)?;
        state
            .search
            .search(&params.q, page, per_page)
            .map_err(SearchApiError::from)?;
        cluster::federated_search(
            &state.search,
            &state.cluster_client,
            &state.cluster_peers,
            authorization,
            &params.q,
            page,
            per_page,
        )
        .await
        .map_err(SearchApiError::Cluster)?
    };
    Ok(Json(response))
}

async fn crawl_documents(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<CrawlResponse>, CrawlApiError> {
    if let Some(expected) = &state.crawl_authorization
        && !headers
            .get(header::AUTHORIZATION)
            .is_some_and(|actual| constant_time_eq(actual.as_bytes(), expected.as_bytes()))
    {
        return Err(CrawlApiError::Unauthorized);
    }
    let _guard = state
        .crawl_lock
        .clone()
        .try_lock_owned()
        .map_err(|_| CrawlApiError::Busy)?;
    let outcome = crawler::crawl(&state.seed_file, state.crawl_max_resources)
        .await
        .map_err(CrawlApiError::Internal)?;
    let pages_indexed = outcome.documents.len();
    let pages_skipped = outcome.pages_skipped;
    let resources_processed = outcome.resources_processed;
    state
        .search
        .index_documents(outcome.documents)
        .map_err(CrawlApiError::Internal)?;
    Ok(Json(CrawlResponse {
        pages_indexed,
        pages_skipped,
        resources_processed,
        warnings: outcome.warnings,
    }))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        == 0
}

fn crawl_authorization(token: Option<&str>) -> anyhow::Result<Option<HeaderValue>> {
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        return Ok(None);
    };
    if token.len() < 32 || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        anyhow::bail!("CRAWL_API_TOKEN must contain at least 32 visible ASCII characters");
    }
    let authorization = format!("Bearer {token}")
        .parse::<HeaderValue>()
        .context("CRAWL_API_TOKEN contains characters that cannot be used in a header")?;
    Ok(Some(authorization))
}

enum SearchApiError {
    Search(SearchError),
    Cluster(anyhow::Error),
    ClusterUnauthorized,
    InvalidRequest(String),
}

enum CrawlApiError {
    Busy,
    Unauthorized,
    Internal(anyhow::Error),
}

impl From<SearchError> for SearchApiError {
    fn from(error: SearchError) -> Self {
        Self::Search(error)
    }
}

impl IntoResponse for SearchApiError {
    fn into_response(self) -> Response {
        match self {
            Self::InvalidRequest(message) => (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse { error: message }),
            )
                .into_response(),
            Self::ClusterUnauthorized => (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                Json(ErrorResponse {
                    error: "A valid cluster API token is required.".to_owned(),
                }),
            )
                .into_response(),
            Self::Cluster(error) => {
                eprintln!("federated search failed: {error:#}");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(ErrorResponse {
                        error: "One or more configured search shards are unavailable or returned invalid data.".to_owned(),
                    }),
                )
                    .into_response()
            }
            Self::Search(error) => match error {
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
            },
        }
    }
}

impl IntoResponse for CrawlApiError {
    fn into_response(self) -> Response {
        match self {
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                Json(ErrorResponse {
                    error: "A valid crawl API token is required.".to_owned(),
                }),
            )
                .into_response(),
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

#[cfg(test)]
mod tests {
    use super::{constant_time_eq, crawl_authorization};

    #[test]
    fn token_comparison_checks_length_and_all_bytes() {
        assert!(constant_time_eq(b"Bearer secret", b"Bearer secret"));
        assert!(!constant_time_eq(b"Bearer secret", b"Bearer other"));
        assert!(!constant_time_eq(b"Bearer secret", b"Bearer secret!"));
    }

    #[test]
    fn crawl_token_must_be_long_and_visible_ascii() {
        assert!(
            crawl_authorization(None)
                .expect("missing token should be allowed on loopback")
                .is_none()
        );
        assert!(crawl_authorization(Some("short")).is_err());
        assert!(
            crawl_authorization(Some("0123456789abcdef0123456789abcdef"))
                .expect("strong token should be accepted")
                .is_some()
        );
        assert!(crawl_authorization(Some("0123456789abcdef0123456789abcdef\n")).is_err());
    }
}
