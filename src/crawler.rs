use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use reqwest::{Client, StatusCode, header};
use robotstxt::DefaultMatcher;
use scraper::{Html, Selector};
use tokio::{net::lookup_host, time::Instant};
use url::{Host, Url};

use crate::search::IndexedDocument;

const USER_AGENT: &str =
    "RustSearchEngineBot/0.1 (+https://github.com/everythingisopensource/rust-search-engine)";
const MAX_PAGES_PER_RUN: usize = 20;
const MAX_SEEDS: usize = 20;
const MAX_LINKS_PER_PAGE: usize = 100;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const MIN_REQUEST_INTERVAL: Duration = Duration::from_secs(1);

pub struct CrawlOutcome {
    pub documents: Vec<IndexedDocument>,
    pub pages_skipped: usize,
    pub warnings: Vec<String>,
}

pub async fn crawl(seed_file: &Path) -> Result<CrawlOutcome> {
    let seeds = read_seeds(seed_file)?;
    if seeds.is_empty() {
        bail!("No crawl seeds found in {}", seed_file.display());
    }

    let mut warnings = Vec::new();
    let mut clients = HashMap::new();
    let mut seed_by_origin = HashMap::new();
    for seed in &seeds {
        let origin = origin_key(seed)?;
        seed_by_origin
            .entry(origin.clone())
            .or_insert_with(|| seed.clone());
    }
    for (origin, seed) in seed_by_origin {
        match build_client(&seed).await {
            Ok(client) => {
                clients.insert(origin, client);
            }
            Err(error) => warnings.push(format!(
                "Skipped seed host {}: {error:#}",
                seed.host_str().unwrap_or("unknown")
            )),
        }
    }

    let mut queue: VecDeque<(Url, String)> = seeds
        .into_iter()
        .filter_map(|seed| {
            let origin = origin_key(&seed).ok()?;
            clients.contains_key(&origin).then_some((seed, origin))
        })
        .collect();
    let mut queued: HashSet<String> = queue
        .iter()
        .map(|(url, _)| url.as_str().to_owned())
        .collect();
    let mut visited = HashSet::new();
    let mut robots_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut last_request: HashMap<String, Instant> = HashMap::new();
    let mut documents = Vec::new();
    let mut pages_skipped = 0;
    let mut page_requests = 0;

    while let Some((url, origin)) = queue.pop_front() {
        queued.remove(url.as_str());
        if page_requests >= MAX_PAGES_PER_RUN {
            break;
        }
        if !visited.insert(url.as_str().to_owned()) {
            continue;
        }

        let Some(client) = clients.get(&origin) else {
            pages_skipped += 1;
            continue;
        };
        if !robots_cache.contains_key(&origin) {
            let robots_url = url
                .join("/robots.txt")
                .context("could not construct robots.txt URL")?;
            let robots = match fetch_response(client, &robots_url, &origin, None, &mut last_request)
                .await
            {
                Ok(response) if response.status() == StatusCode::NOT_FOUND => Some(String::new()),
                Ok(response) if response.status().is_success() => {
                    match read_limited(response).await {
                        Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
                        Err(error) => {
                            warnings.push(format!(
                                "Could not read robots.txt for {}: {error:#}",
                                url.host_str().unwrap_or("unknown")
                            ));
                            None
                        }
                    }
                }
                Ok(response) => {
                    warnings.push(format!(
                        "robots.txt for {} returned {}; disallowing this host for this run",
                        url.host_str().unwrap_or("unknown"),
                        response.status()
                    ));
                    None
                }
                Err(error) => {
                    warnings.push(format!(
                        "Could not fetch robots.txt for {}; disallowing this host for this run: {error:#}",
                        url.host_str().unwrap_or("unknown")
                    ));
                    None
                }
            };
            robots_cache.insert(origin.clone(), robots);
        }

        let Some(robots) = robots_cache.get(&origin).and_then(Option::as_deref) else {
            pages_skipped += 1;
            continue;
        };
        let mut matcher = DefaultMatcher::default();
        if !matcher.one_agent_allowed_by_robots(robots, USER_AGENT, url.as_str()) {
            pages_skipped += 1;
            continue;
        }

        page_requests += 1;
        match fetch_response(client, &url, &origin, Some(robots), &mut last_request).await {
            Ok(response) if response.status().is_success() => {
                if !response
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| value.to_ascii_lowercase().starts_with("text/html"))
                {
                    pages_skipped += 1;
                    continue;
                }
                match read_limited(response).await {
                    Ok(bytes) => match extract_page(&url, &bytes) {
                        Some((document, links)) => {
                            documents.push(document);
                            for link in links {
                                let link_text = link.as_str().to_owned();
                                if origin_key(&link).is_ok_and(|link_origin| link_origin == origin)
                                    && queued.len() < MAX_PAGES_PER_RUN * MAX_LINKS_PER_PAGE
                                    && !visited.contains(&link_text)
                                    && queued.insert(link_text)
                                {
                                    queue.push_back((link, origin.clone()));
                                }
                            }
                        }
                        None => pages_skipped += 1,
                    },
                    Err(error) => {
                        pages_skipped += 1;
                        warnings.push(format!("Skipped {}: {error:#}", url));
                    }
                }
            }
            Ok(response) => {
                pages_skipped += 1;
                warnings.push(format!("Skipped {}: HTTP {}", url, response.status()));
            }
            Err(error) => {
                pages_skipped += 1;
                warnings.push(format!("Skipped {}: {error:#}", url));
            }
        }
    }

    Ok(CrawlOutcome {
        documents,
        pages_skipped,
        warnings,
    })
}

fn read_seeds(path: &Path) -> Result<Vec<Url>> {
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("could not read crawl seed file {}", path.display()))?;
    let mut seeds = Vec::new();
    for (line_number, line) in contents.lines().enumerate() {
        let seed = line.split('#').next().unwrap_or_default().trim();
        if seed.is_empty() {
            continue;
        }
        if seeds.len() == MAX_SEEDS {
            bail!("Seed file contains more than the maximum of {MAX_SEEDS} URLs");
        }
        let url =
            Url::parse(seed).with_context(|| format!("invalid URL on line {}", line_number + 1))?;
        validate_http_url(&url)?;
        seeds.push(url);
    }
    Ok(seeds)
}

fn validate_http_url(url: &Url) -> Result<()> {
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("only public HTTP(S) URLs without embedded credentials are allowed");
    }
    if matches!(url.host(), Some(Host::Ipv4(_) | Host::Ipv6(_))) {
        bail!("IP-literal crawl targets are not allowed");
    }
    Ok(())
}

async fn build_client(seed: &Url) -> Result<Client> {
    let host = seed.host_str().context("seed URL has no host")?;
    let port = seed
        .port_or_known_default()
        .context("seed URL has no known port")?;
    let addresses: Vec<SocketAddr> = lookup_host((host, port))
        .await
        .with_context(|| format!("could not resolve {host}"))?
        .collect();
    if addresses.is_empty() {
        bail!("host resolved to no addresses");
    }
    if addresses
        .iter()
        .any(|address| !is_public_address(address.ip()))
    {
        bail!("host resolves to a non-public IP address");
    }

    Client::builder()
        .user_agent(USER_AGENT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve_to_addrs(host, &addresses)
        .build()
        .context("could not construct HTTP client")
}

fn is_public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_ipv4(address),
        IpAddr::V6(address) => {
            let segments = address.segments();
            !address.is_loopback()
                && !address.is_unspecified()
                && !address.is_multicast()
                && !address.is_unique_local()
                && !address.is_unicast_link_local()
                && segments[0] & 0xe000 == 0x2000
                && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
                && address.to_ipv4_mapped().is_none_or(is_public_ipv4)
        }
    }
}

fn is_public_ipv4(address: Ipv4Addr) -> bool {
    let [first, second, third, _] = address.octets();
    !address.is_private()
        && !address.is_loopback()
        && !address.is_link_local()
        && !address.is_broadcast()
        && !address.is_unspecified()
        && !address.is_multicast()
        && first != 0
        && !(first == 100 && (64..=127).contains(&second))
        && !(first == 192 && second == 0)
        && !(first == 192 && second == 88 && third == 99)
        && !(first == 198 && (second == 18 || second == 19))
        && !(first == 198 && second == 51 && third == 100)
        && !(first == 203 && second == 0 && third == 113)
        && first < 240
}

async fn fetch_response(
    client: &Client,
    url: &Url,
    expected_origin: &str,
    robots: Option<&str>,
    last_request: &mut HashMap<String, Instant>,
) -> Result<reqwest::Response> {
    let mut current_url = url.clone();
    for redirect_number in 0..=MAX_REDIRECTS {
        if origin_key(&current_url)?.as_str() != expected_origin {
            bail!("redirect leaves the seed host");
        }
        if let Some(robots) = robots {
            let mut matcher = DefaultMatcher::default();
            if !matcher.one_agent_allowed_by_robots(robots, USER_AGENT, current_url.as_str()) {
                bail!("redirect target is disallowed by robots.txt");
            }
        }
        wait_for_politeness(expected_origin, last_request).await;
        let response = client
            .get(current_url.clone())
            .header(header::ACCEPT, "text/html, text/plain;q=0.9, */*;q=0.1")
            .send()
            .await
            .with_context(|| format!("request failed for {current_url}"))?;

        if !response.status().is_redirection() {
            return Ok(response);
        }
        if redirect_number == MAX_REDIRECTS {
            bail!("too many redirects");
        }
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .context("redirect response did not contain a valid Location header")?;
        current_url = current_url
            .join(location)
            .context("redirect contained an invalid URL")?;
        validate_http_url(&current_url)?;
    }
    bail!("too many redirects")
}

async fn wait_for_politeness(origin: &str, last_request: &mut HashMap<String, Instant>) {
    if let Some(previous) = last_request.get(origin) {
        let elapsed = previous.elapsed();
        if elapsed < MIN_REQUEST_INTERVAL {
            tokio::time::sleep(MIN_REQUEST_INTERVAL - elapsed).await;
        }
    }
    last_request.insert(origin.to_owned(), Instant::now());
}

async fn read_limited(mut response: reqwest::Response) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        bail!("response exceeded the {MAX_RESPONSE_BYTES}-byte size limit");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("could not read response body")?
    {
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            bail!("response exceeded the {MAX_RESPONSE_BYTES}-byte size limit");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn origin_key(url: &Url) -> Result<String> {
    let host = url.host_str().context("URL has no host")?;
    let port = url.port_or_known_default().context("URL has no port")?;
    Ok(format!("{}://{host}:{port}", url.scheme()))
}

fn extract_page(base_url: &Url, body: &[u8]) -> Option<(IndexedDocument, Vec<Url>)> {
    let html = String::from_utf8_lossy(body);
    let document = Html::parse_document(&html);
    let title_selector = Selector::parse("title").ok()?;
    let body_selector = Selector::parse("body").ok()?;
    let content_selector = Selector::parse("main, article").ok()?;
    let link_selector = Selector::parse("a[href]").ok()?;

    let title = document
        .select(&title_selector)
        .next()
        .map(|node| node.text().collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let content_node = document
        .select(&content_selector)
        .next()
        .or_else(|| document.select(&body_selector).next());
    let body_text = content_node
        .map(|node| node.text().collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if body_text.chars().count() < 40 {
        return None;
    }

    let title = if title.is_empty() {
        base_url.host_str().unwrap_or("Untitled page").to_owned()
    } else {
        title
    };
    let links = document
        .select(&link_selector)
        .filter_map(|anchor| anchor.value().attr("href"))
        .filter_map(|href| base_url.join(href).ok())
        .filter_map(|mut link| {
            validate_http_url(&link).ok()?;
            link.set_fragment(None);
            (origin_key(&link).ok()? == origin_key(base_url).ok()?).then_some(link)
        })
        .take(MAX_LINKS_PER_PAGE)
        .collect();

    Some((
        IndexedDocument {
            title,
            url: base_url.as_str().to_owned(),
            body: body_text,
            category: base_url.host_str().unwrap_or_default().to_owned(),
        },
        links,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn robots_rules_and_same_host_validation_are_respected() {
        let mut matcher = DefaultMatcher::default();
        let rules = "User-agent: *\nDisallow: /private\nAllow: /private/public\n";
        assert!(!matcher.one_agent_allowed_by_robots(
            rules,
            USER_AGENT,
            "https://example.test/private/secret"
        ));
        let mut matcher = DefaultMatcher::default();
        assert!(matcher.one_agent_allowed_by_robots(
            rules,
            USER_AGENT,
            "https://example.test/private/public/page"
        ));

        let origin = Url::parse("https://example.test/start").expect("valid URL");
        let same_host = Url::parse("https://example.test/next").expect("valid URL");
        let other_host = Url::parse("https://other.example/next").expect("valid URL");
        assert_eq!(
            origin_key(&origin).unwrap(),
            origin_key(&same_host).unwrap()
        );
        assert_ne!(
            origin_key(&origin).unwrap(),
            origin_key(&other_host).unwrap()
        );
    }

    #[test]
    fn html_extraction_creates_documents_and_same_host_links() {
        let base = Url::parse("https://example.test/page").expect("valid URL");
        let html = br#"
            <html><head><title>Example Search</title></head>
            <body><main><p>This page contains enough searchable text for indexing.
            It explains search engines, crawlers, and documents.</p>
            <a href="/next">Next page</a><a href="https://other.example/out">External</a>
            </main></body></html>
        "#;
        let (document, links) = extract_page(&base, html).expect("page should be extracted");
        assert_eq!(document.title, "Example Search");
        assert!(document.body.contains("search engines"));
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].as_str(), "https://example.test/next");
    }

    #[test]
    fn private_and_non_http_targets_are_rejected() {
        for target in [
            "http://127.0.0.1/",
            "http://10.1.2.3/",
            "http://[::1]/",
            "file:///etc/passwd",
            "https://user:pass@example.test/",
        ] {
            let url = Url::parse(target).expect("test URL should parse");
            assert!(validate_http_url(&url).is_err(), "{target}");
        }

        assert!(!is_public_address(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(!is_public_address(IpAddr::V4(Ipv4Addr::new(
            192, 168, 0, 1
        ))));
        assert!(!is_public_address(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_public_address(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
    }
}
