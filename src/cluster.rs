use std::collections::HashSet;

use anyhow::{Context, Result, bail};
#[cfg(test)]
use axum::{Json, Router, extract::State, routing::get};
use reqwest::Client;
use serde::Serialize;
#[cfg(test)]
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
use url::Url;

#[cfg(test)]
use crate::search::IndexedDocument;
use crate::search::{SearchEngine, SearchResponse, SearchResult};

pub const MAX_REMOTE_SHARDS: usize = 15;
pub const MAX_FEDERATED_WINDOW: usize = 200;
const MAX_PAGE_SIZE: usize = 50;
const MAX_REMOTE_RESPONSE_BYTES: usize = 1024 * 1024;
#[cfg(test)]
static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize)]
pub struct ClusterHealth {
    pub mode: &'static str,
    pub configured_shards: usize,
    pub max_federated_window: usize,
}

pub fn parse_shard_urls(
    value: Option<&str>,
    bind_port: u16,
    bind_ip: std::net::IpAddr,
) -> Result<Vec<Url>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let mut peers = Vec::new();
    let mut seen = HashSet::new();
    for (index, address) in value.split(',').enumerate() {
        let address = address.trim();
        if address.is_empty() {
            bail!(
                "SEARCH_CLUSTER_SHARDS contains an empty address at position {}",
                index + 1
            );
        }
        let mut url = Url::parse(address)
            .with_context(|| format!("invalid shard URL at position {}", index + 1))?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            bail!(
                "shard URL '{address}' must be an HTTP(S) origin without credentials, path, query, or fragment"
            );
        }
        url.set_path("");
        let peer_port = url
            .port_or_known_default()
            .context("shard URL has no effective port")?;
        let peer_host = url.host_str().unwrap_or_default();
        let peer_is_loopback = peer_host.eq_ignore_ascii_case("localhost")
            || peer_host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        if url.scheme() != "https" && !peer_is_loopback {
            bail!("shard URL '{address}' must use HTTPS unless it targets loopback");
        }
        let same_port = peer_port == bind_port;
        if same_port && peer_is_loopback && (bind_ip.is_loopback() || bind_ip.is_unspecified()) {
            bail!("shard URL '{address}' points back to this server");
        }
        if !seen.insert(url.as_str().to_owned()) {
            bail!("SEARCH_CLUSTER_SHARDS contains duplicate URL '{address}'");
        }
        peers.push(url);
        if peers.len() > MAX_REMOTE_SHARDS {
            bail!("SEARCH_CLUSTER_SHARDS supports at most {MAX_REMOTE_SHARDS} remote shards");
        }
    }
    Ok(peers)
}

pub fn cluster_authorization(token: Option<&str>) -> Result<Option<reqwest::header::HeaderValue>> {
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        return Ok(None);
    };
    if token.len() < 32 || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        bail!("SEARCH_CLUSTER_TOKEN must contain at least 32 visible ASCII characters");
    }
    let value = format!("Bearer {token}")
        .parse()
        .context("SEARCH_CLUSTER_TOKEN contains characters that cannot be used in a header")?;
    Ok(Some(value))
}

pub fn health(shard_count: usize) -> ClusterHealth {
    ClusterHealth {
        mode: if shard_count == 1 {
            "single-node"
        } else {
            "federated-shards"
        },
        configured_shards: shard_count,
        max_federated_window: MAX_FEDERATED_WINDOW,
    }
}

pub async fn federated_search(
    local: &SearchEngine,
    client: &Client,
    peers: &[Url],
    authorization: &reqwest::header::HeaderValue,
    query: &str,
    page: usize,
    per_page: usize,
) -> Result<SearchResponse> {
    let offset = page
        .saturating_sub(1)
        .checked_mul(per_page)
        .context("requested result window is too large")?;
    let window = offset
        .checked_add(per_page)
        .context("requested result window is too large")?;
    if window > MAX_FEDERATED_WINDOW {
        bail!("distributed search supports the first {MAX_FEDERATED_WINDOW} results");
    }

    let mut shards = Vec::with_capacity(peers.len() + 1);
    shards.push(read_local_shard(local, query, window)?);

    let mut pending = tokio::task::JoinSet::new();
    for peer in peers {
        let client = client.clone();
        let peer = peer.clone();
        let authorization = authorization.clone();
        let query = query.to_owned();
        pending.spawn(async move {
            read_remote_shard(&client, &peer, &authorization, &query, window).await
        });
    }
    while let Some(result) = pending.join_next().await {
        shards.push(result.context("a shard search task failed")??);
    }

    let total_results = shards.iter().fold(0usize, |total, shard| {
        total.saturating_add(shard.total_results)
    });
    let mut results = Vec::new();
    for shard in shards {
        let max_score = shard
            .results
            .iter()
            .map(|result| result.score)
            .fold(0.0f32, f32::max);
        results.extend(shard.results.into_iter().map(|mut result| {
            result.score = if max_score > 0.0 {
                result.score / max_score
            } else {
                0.0
            };
            result
        }));
    }
    results.sort_unstable_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.url.cmp(&right.url))
    });

    let has_more = total_results > offset.saturating_add(per_page);
    let page_results = results.into_iter().skip(offset).take(per_page).collect();
    Ok(SearchResponse {
        query: query.to_owned(),
        page,
        per_page,
        total_results,
        has_more,
        results: page_results,
    })
}

struct ShardResults {
    total_results: usize,
    results: Vec<SearchResult>,
}

fn read_local_shard(local: &SearchEngine, query: &str, window: usize) -> Result<ShardResults> {
    let mut results = Vec::new();
    let mut total_results = 0;
    for shard_page in 1..=window.div_ceil(MAX_PAGE_SIZE) {
        let response = local
            .search(query, shard_page, MAX_PAGE_SIZE)
            .map_err(|error| anyhow::anyhow!("local shard rejected the query: {error:?}"))?;
        total_results = response.total_results;
        results.extend(response.results);
        if !response.has_more {
            break;
        }
    }
    Ok(ShardResults {
        total_results,
        results,
    })
}

async fn read_remote_shard(
    client: &Client,
    peer: &Url,
    authorization: &reqwest::header::HeaderValue,
    query: &str,
    window: usize,
) -> Result<ShardResults> {
    let mut results = Vec::new();
    let mut total_results = None;
    for shard_page in 1..=window.div_ceil(MAX_PAGE_SIZE) {
        let mut endpoint = peer.clone();
        endpoint.set_path("/api/cluster/shard-search");
        endpoint
            .query_pairs_mut()
            .append_pair("q", query)
            .append_pair("page", &shard_page.to_string())
            .append_pair("per_page", &MAX_PAGE_SIZE.to_string());
        let response = client
            .get(endpoint)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::AUTHORIZATION, authorization)
            .send()
            .await
            .with_context(|| {
                format!(
                    "could not reach configured shard {}",
                    peer.host_str().unwrap_or("unknown")
                )
            })?
            .error_for_status()
            .with_context(|| {
                format!(
                    "configured shard {} returned an error",
                    peer.host_str().unwrap_or("unknown")
                )
            })?;
        let mut body = Vec::new();
        let mut response = response;
        while let Some(chunk) = response.chunk().await.with_context(|| {
            format!(
                "could not read search data from configured shard {}",
                peer.host_str().unwrap_or("unknown")
            )
        })? {
            if body.len().saturating_add(chunk.len()) > MAX_REMOTE_RESPONSE_BYTES {
                bail!(
                    "configured shard {} returned an oversized response",
                    peer.host_str().unwrap_or("unknown")
                );
            }
            body.extend_from_slice(&chunk);
        }
        let response: SearchResponse = serde_json::from_slice(&body).with_context(|| {
            format!(
                "configured shard {} returned invalid search data",
                peer.host_str().unwrap_or("unknown")
            )
        })?;
        if response.query != query
            || response.page != shard_page
            || response.per_page != MAX_PAGE_SIZE
        {
            bail!(
                "configured shard {} returned an inconsistent response",
                peer.host_str().unwrap_or("unknown")
            );
        }
        let page_offset = (shard_page - 1) * MAX_PAGE_SIZE;
        let expected_result_count = response
            .total_results
            .saturating_sub(page_offset)
            .min(MAX_PAGE_SIZE);
        if response.results.len() != expected_result_count
            || response.has_more != (response.total_results > page_offset + MAX_PAGE_SIZE)
        {
            bail!(
                "configured shard {} returned inconsistent result counts",
                peer.host_str().unwrap_or("unknown")
            );
        }
        if let Some(expected_total) = total_results {
            if expected_total != response.total_results {
                bail!(
                    "configured shard {} changed result totals during a query",
                    peer.host_str().unwrap_or("unknown")
                );
            }
        } else {
            total_results = Some(response.total_results);
        }
        let has_more = response.has_more;
        results.extend(response.results);
        if !has_more {
            break;
        }
    }
    Ok(ShardResults {
        total_results: total_results.unwrap_or_default(),
        results,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Query;
    use serde::Deserialize;
    use std::net::SocketAddr;

    fn loopback() -> SocketAddr {
        "127.0.0.1:3000".parse().expect("valid test address")
    }

    #[test]
    fn shard_urls_are_validated_and_normalized() {
        let bind = loopback();
        let peers = parse_shard_urls(
            Some("http://127.0.0.1:3001,https://search.example.org"),
            bind.port(),
            bind.ip(),
        )
        .expect("valid peer list should parse");
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].as_str(), "http://127.0.0.1:3001/");
        assert_eq!(peers[1].as_str(), "https://search.example.org/");
    }

    #[test]
    fn shard_urls_reject_self_duplicate_and_unsafe_addresses() {
        let bind = loopback();
        for value in [
            "http://127.0.0.1:3000",
            "http://user:pass@search.example.org",
            "http://search.example.org/private",
            "http://search.example.org",
            "http://search.example.org, http://search.example.org/",
        ] {
            assert!(
                parse_shard_urls(Some(value), bind.port(), bind.ip()).is_err(),
                "{value}"
            );
        }
    }

    #[test]
    fn cluster_health_reports_single_and_federated_modes() {
        assert_eq!(health(1).mode, "single-node");
        assert_eq!(health(2).mode, "federated-shards");
    }

    #[test]
    fn cluster_tokens_must_be_long_and_header_safe() {
        assert!(
            cluster_authorization(None)
                .expect("missing token is allowed")
                .is_none()
        );
        assert!(cluster_authorization(Some("short")).is_err());
        assert!(cluster_authorization(Some(&"x".repeat(32))).is_ok());
    }

    #[derive(Deserialize)]
    struct StubQuery {
        q: String,
        page: usize,
        per_page: usize,
    }

    async fn stub_shard_search(
        Query(params): Query<StubQuery>,
        State(results): State<Vec<SearchResult>>,
    ) -> Json<SearchResponse> {
        Json(SearchResponse {
            query: params.q,
            page: params.page,
            per_page: params.per_page,
            total_results: results.len(),
            has_more: false,
            results,
        })
    }

    #[tokio::test]
    async fn federated_search_merges_shards_and_paginates_global_results() {
        let remote_results = vec![
            SearchResult {
                title: "Remote one".to_owned(),
                url: "https://a.remote/one".to_owned(),
                category: "test".to_owned(),
                excerpt: "rust".to_owned(),
                score: 2.0,
            },
            SearchResult {
                title: "Remote two".to_owned(),
                url: "https://c.remote/two".to_owned(),
                category: "test".to_owned(),
                excerpt: "rust".to_owned(),
                score: 1.0,
            },
        ];
        let app = Router::new()
            .route("/api/cluster/shard-search", get(stub_shard_search))
            .with_state(remote_results);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("stub should bind");
        let address = listener
            .local_addr()
            .expect("stub address should be available");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("stub should serve");
        });

        let index_path = temporary_index_path();
        let local = SearchEngine::open(index_path.clone()).expect("local index should open");
        local
            .index_documents(vec![IndexedDocument {
                title: "Local rust".to_owned(),
                url: "https://b.local/local".to_owned(),
                body: "rust search".to_owned(),
                category: "test".to_owned(),
            }])
            .expect("local document should be indexed");
        let peer = Url::parse(&format!("http://{address}")).expect("peer URL should parse");
        let authorization = cluster_authorization(Some(&"x".repeat(32)))
            .expect("token should be valid")
            .expect("token should produce authorization");
        let client = Client::new();
        let peers = std::slice::from_ref(&peer);

        let first = federated_search(&local, &client, peers, &authorization, "rust", 1, 2)
            .await
            .expect("first global page should succeed");
        let second = federated_search(&local, &client, peers, &authorization, "rust", 2, 2)
            .await
            .expect("second global page should succeed");

        assert_eq!(first.total_results, 3);
        assert!(first.has_more);
        assert_eq!(first.results.len(), 2);
        assert_eq!(first.results[0].url, "https://a.remote/one");
        assert_eq!(first.results[1].url, "https://b.local/local");
        assert!(!second.has_more);
        assert_eq!(second.results.len(), 1);
        assert_eq!(second.results[0].url, "https://c.remote/two");

        server.abort();
        drop(local);
        std::fs::remove_dir_all(index_path).expect("temporary index should be removed");
    }

    fn temporary_index_path() -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock should be after Unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "rust-search-cluster-test-{nonce}-{}-{}",
            std::process::id(),
            NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed)
        ))
    }
}
