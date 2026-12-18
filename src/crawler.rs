use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use reqwest::{Client, StatusCode, header};
use robotstxt::{DefaultMatcher, RobotsParseHandler, parse_robotstxt};
use scraper::{Html, Selector};
use tokio::{net::lookup_host, time::Instant};
use url::{Host, Url};

use crate::search::IndexedDocument;

const USER_AGENT: &str =
    "RustSearchEngineBot/0.1 (+https://github.com/everythingisopensource/rust-search-engine)";
pub const DEFAULT_MAX_RESOURCES_PER_RUN: usize = 20;
pub const MAX_RESOURCES_PER_RUN: usize = 1000;
const MAX_SEEDS: usize = 20;
const MAX_LINKS_PER_PAGE: usize = 100;
const MAX_SITEMAPS_PER_HOST: usize = 10;
const MAX_SITEMAP_URLS: usize = 1000;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const MIN_REQUEST_INTERVAL: Duration = Duration::from_secs(1);

pub struct CrawlOutcome {
    pub documents: Vec<IndexedDocument>,
    pub pages_skipped: usize,
    pub resources_processed: usize,
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResourceKind {
    Page,
    Sitemap,
}

struct ExtractedPage {
    document: Option<IndexedDocument>,
    links: Vec<Url>,
}

#[derive(Default)]
struct RobotsMetadata {
    sitemaps: Vec<String>,
}

impl RobotsParseHandler for RobotsMetadata {
    fn handle_robots_start(&mut self) {}
    fn handle_robots_end(&mut self) {}
    fn handle_user_agent(&mut self, _line_num: u32, _user_agent: &str) {}
    fn handle_allow(&mut self, _line_num: u32, _value: &str) {}
    fn handle_disallow(&mut self, _line_num: u32, _value: &str) {}

    fn handle_sitemap(&mut self, _line_num: u32, value: &str) {
        if self.sitemaps.len() < MAX_SITEMAPS_PER_HOST {
            self.sitemaps.push(value.to_owned());
        }
    }

    fn handle_unknown_action(&mut self, _line_num: u32, _action: &str, _value: &str) {}
}

pub async fn crawl(seed_file: &Path, max_resources: usize) -> Result<CrawlOutcome> {
    if !(1..=MAX_RESOURCES_PER_RUN).contains(&max_resources) {
        bail!("crawl resource limit must be between 1 and {MAX_RESOURCES_PER_RUN}");
    }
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

    let mut queue: VecDeque<(Url, String, ResourceKind)> = seeds
        .into_iter()
        .filter_map(|seed| {
            let origin = origin_key(&seed).ok()?;
            clients
                .contains_key(&origin)
                .then_some((seed, origin, ResourceKind::Page))
        })
        .collect();
    let mut queued: HashSet<String> = queue
        .iter()
        .map(|(url, _, _)| url.as_str().to_owned())
        .collect();
    let mut visited = HashSet::new();
    let mut robots_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut last_request: HashMap<String, Instant> = HashMap::new();
    let mut documents = Vec::new();
    let mut pages_skipped = 0;
    let mut resources_processed = 0;

    while let Some((url, origin, kind)) = queue.pop_front() {
        queued.remove(url.as_str());
        if resources_processed >= max_resources {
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
            if let Some(robots_text) = robots.as_deref() {
                let mut metadata = RobotsMetadata::default();
                parse_robotstxt(robots_text, &mut metadata);
                for sitemap in metadata.sitemaps.into_iter().rev() {
                    if let Ok(sitemap_url) = url.join(&sitemap)
                        && validate_http_url(&sitemap_url).is_ok()
                        && origin_key(&sitemap_url)
                            .is_ok_and(|sitemap_origin| sitemap_origin == origin)
                    {
                        queue_resource(
                            &mut queue,
                            &mut queued,
                            &visited,
                            sitemap_url,
                            &origin,
                            ResourceKind::Sitemap,
                        );
                    }
                }
            }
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

        resources_processed += 1;
        match fetch_response(client, &url, &origin, Some(robots), &mut last_request).await {
            Ok(response) if response.status().is_success() => {
                let final_url = response.url().clone();
                let noindex_header = response
                    .headers()
                    .get("x-robots-tag")
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(contains_noindex);
                let is_html = response
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| value.to_ascii_lowercase().starts_with("text/html"));
                let is_xml = response
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(is_xml_content_type)
                    || url.path().to_ascii_lowercase().ends_with(".xml");
                if (kind == ResourceKind::Page && !is_html)
                    || (kind == ResourceKind::Sitemap && !is_xml)
                {
                    pages_skipped += 1;
                    continue;
                }
                match read_limited(response).await {
                    Ok(bytes) => match kind {
                        ResourceKind::Sitemap => {
                            let sitemap_urls = parse_sitemap(&final_url, &bytes);
                            if sitemap_urls.is_empty() {
                                pages_skipped += 1;
                            }
                            for (sitemap_url, sitemap_kind) in sitemap_urls {
                                queue_resource(
                                    &mut queue,
                                    &mut queued,
                                    &visited,
                                    sitemap_url,
                                    &origin,
                                    sitemap_kind,
                                );
                            }
                        }
                        ResourceKind::Page => {
                            let Some(extracted) = extract_page(&final_url, &bytes, noindex_header)
                            else {
                                pages_skipped += 1;
                                continue;
                            };
                            if let Some(document) = extracted.document {
                                documents.push(document);
                            } else {
                                pages_skipped += 1;
                            }
                            for link in extracted.links {
                                let link_text = link.as_str().to_owned();
                                if origin_key(&link).is_ok_and(|link_origin| link_origin == origin)
                                    && queued.len() < MAX_RESOURCES_PER_RUN * MAX_LINKS_PER_PAGE
                                    && !visited.contains(&link_text)
                                    && queued.insert(link_text)
                                {
                                    queue.push_back((link, origin.clone(), ResourceKind::Page));
                                }
                            }
                        }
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
        resources_processed,
        warnings,
    })
}

fn queue_resource(
    queue: &mut VecDeque<(Url, String, ResourceKind)>,
    queued: &mut HashSet<String>,
    visited: &HashSet<String>,
    url: Url,
    origin: &str,
    kind: ResourceKind,
) {
    let url_text = url.as_str().to_owned();
    if queued.len() < MAX_RESOURCES_PER_RUN * MAX_LINKS_PER_PAGE
        && !visited.contains(&url_text)
        && queued.insert(url_text)
    {
        queue.push_back((url, origin.to_owned(), kind));
    }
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

fn extract_page(base_url: &Url, body: &[u8], noindex_header: bool) -> Option<ExtractedPage> {
    let html = String::from_utf8_lossy(body);
    let document = Html::parse_document(&html);
    let title_selector = Selector::parse("title").ok()?;
    let body_selector = Selector::parse("body").ok()?;
    let content_selector = Selector::parse("main, article").ok()?;
    let link_selector = Selector::parse("a[href]").ok()?;
    let meta_robots_selector =
        Selector::parse("meta[name=\"robots\"], meta[name=\"googlebot\"]").ok()?;
    let description_selector = Selector::parse("meta[name=\"description\"]").ok()?;
    let canonical_selector = Selector::parse("link[rel~=\"canonical\"][href]").ok()?;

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
    let mut body_text = content_node
        .map(|node| node.text().collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let description = document
        .select(&description_selector)
        .next()
        .and_then(|element| element.value().attr("content"))
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if !description.is_empty() && !body_text.contains(&description) {
        body_text = format!("{description} {body_text}").trim().to_owned();
    }

    let title = if title.is_empty() {
        base_url.host_str().unwrap_or("Untitled page").to_owned()
    } else {
        title
    };
    let mut canonical_url = base_url.clone();
    if let Some(canonical) = document
        .select(&canonical_selector)
        .filter_map(|element| element.value().attr("href"))
        .find_map(|href| base_url.join(href).ok())
        .filter(|canonical| {
            validate_http_url(canonical).is_ok()
                && origin_key(canonical).ok() == origin_key(base_url).ok()
        })
    {
        canonical_url = canonical;
    }
    canonical_url.set_fragment(None);
    let noindex = noindex_header
        || document.select(&meta_robots_selector).any(|element| {
            element
                .value()
                .attr("content")
                .is_some_and(contains_noindex)
        });
    let nofollow = document.select(&meta_robots_selector).any(|element| {
        element.value().attr("content").is_some_and(|content| {
            content.split(',').any(|directive| {
                directive.trim().eq_ignore_ascii_case("nofollow")
                    || directive.trim().eq_ignore_ascii_case("none")
            })
        })
    });
    let links: Vec<Url> = document
        .select(&link_selector)
        .filter(|anchor| {
            !nofollow
                && !anchor.value().attr("rel").is_some_and(|rel| {
                    rel.split_ascii_whitespace()
                        .any(|v| v.eq_ignore_ascii_case("nofollow"))
                })
        })
        .filter_map(|anchor| anchor.value().attr("href"))
        .filter_map(|href| base_url.join(href).ok())
        .filter_map(|mut link| {
            validate_http_url(&link).ok()?;
            link.set_fragment(None);
            (origin_key(&link).ok()? == origin_key(base_url).ok()?).then_some(link)
        })
        .take(MAX_LINKS_PER_PAGE)
        .collect();

    let indexed_document = (body_text.chars().count() >= 40 && !noindex).then(|| IndexedDocument {
        title,
        url: canonical_url.as_str().to_owned(),
        body: body_text,
        category: base_url.host_str().unwrap_or_default().to_owned(),
    });
    if indexed_document.is_none() && links.is_empty() {
        return None;
    }
    Some(ExtractedPage {
        document: indexed_document,
        links,
    })
}

fn contains_noindex(directives: &str) -> bool {
    directives.split(',').any(|directive| {
        let directive = directive
            .rsplit_once(':')
            .map_or(directive, |(_, value)| value)
            .trim();
        directive.eq_ignore_ascii_case("noindex") || directive.eq_ignore_ascii_case("none")
    })
}

fn parse_sitemap(base_url: &Url, body: &[u8]) -> Vec<(Url, ResourceKind)> {
    let markup = String::from_utf8_lossy(body);
    let sitemap = Html::parse_document(&markup);
    let Ok(sitemap_index_selector) = Selector::parse("sitemapindex") else {
        return Vec::new();
    };
    let Ok(location_selector) = Selector::parse("loc") else {
        return Vec::new();
    };
    let kind = if sitemap.select(&sitemap_index_selector).next().is_some() {
        ResourceKind::Sitemap
    } else {
        ResourceKind::Page
    };
    sitemap
        .select(&location_selector)
        .filter_map(|location| {
            let value = location.text().collect::<String>();
            let mut url = base_url.join(value.trim()).ok()?;
            validate_http_url(&url).ok()?;
            url.set_fragment(None);
            (origin_key(&url).ok()? == origin_key(base_url).ok()?).then_some((url, kind))
        })
        .take(MAX_SITEMAP_URLS)
        .collect()
}

fn is_xml_content_type(content_type: &str) -> bool {
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    media_type == "application/xml" || media_type == "text/xml" || media_type.ends_with("+xml")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[tokio::test]
    async fn crawl_resource_limit_rejects_out_of_range_values() {
        assert!(
            crawl(Path::new("unused-seed-file"), 0)
                .await
                .err()
                .expect("zero crawl limit should be rejected")
                .to_string()
                .contains("between 1 and")
        );
        assert!(
            crawl(Path::new("unused-seed-file"), MAX_RESOURCES_PER_RUN + 1)
                .await
                .err()
                .expect("oversized crawl limit should be rejected")
                .to_string()
                .contains("between 1 and")
        );
    }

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
            <html><head><title>Example Search</title>
            <meta name="description" content="Search engine documentation introduction">
            <link rel="canonical" href="/canonical">
            </head>
            <body><main><p>This page contains enough searchable text for indexing.
            It explains search engines, crawlers, and documents.</p>
            <a href="/next">Next page</a><a href="https://other.example/out">External</a>
            </main></body></html>
        "#;
        let extracted = extract_page(&base, html, false).expect("page should be extracted");
        let document = extracted.document.expect("page should be indexable");
        assert_eq!(document.title, "Example Search");
        assert!(
            document
                .body
                .contains("Search engine documentation introduction")
        );
        assert_eq!(document.url, "https://example.test/canonical");
        assert_eq!(extracted.links.len(), 1);
        assert_eq!(extracted.links[0].as_str(), "https://example.test/next");
    }

    #[test]
    fn noindex_and_nofollow_metadata_are_honored() {
        let base = Url::parse("https://example.test/page").expect("valid URL");
        let html = br#"
            <html><head><title>No Index</title>
            <meta name="robots" content="noindex"></head>
            <body><main><p>This page contains enough content to be crawled and examined
            but must not be added to the searchable index.</p>
            <a href="/private">Private</a></main></body></html>
        "#;
        let extracted = extract_page(&base, html, false).expect("links can still be extracted");
        assert!(extracted.document.is_none());
        assert_eq!(extracted.links.len(), 1);

        assert!(contains_noindex("noindex"));
        assert!(contains_noindex("Googlebot: noindex, nofollow"));
        assert!(!contains_noindex("index, follow"));
        assert!(
            extract_page(&base, html, true)
                .expect("links can still be extracted")
                .document
                .is_none()
        );

        let nofollow_html = br#"
            <html><head><title>No Follow</title>
            <meta name="robots" content="nofollow"></head>
            <body><main><p>This page has useful indexable text but linked pages should
            not be followed from this page by the crawler.</p>
            <a href="/private">Private</a></main></body></html>
        "#;
        let nofollow_page =
            extract_page(&base, nofollow_html, false).expect("page should be extracted");
        assert!(nofollow_page.document.is_some());
        assert!(nofollow_page.links.is_empty());
    }

    #[test]
    fn sitemap_entries_and_sitemap_indexes_are_limited_to_seed_origin() {
        let base = Url::parse("https://example.test/sitemap.xml").expect("valid URL");
        let sitemap = br#"<?xml version="1.0"?>
            <urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
              <url><loc>https://example.test/one</loc></url>
              <url><loc>https://other.example/two</loc></url>
            </urlset>"#;
        let pages = parse_sitemap(&base, sitemap);
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].0.as_str(), "https://example.test/one");
        assert_eq!(pages[0].1, ResourceKind::Page);

        let sitemap_index = br#"<?xml version="1.0"?>
            <sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
              <sitemap><loc>https://example.test/child.xml</loc></sitemap>
            </sitemapindex>"#;
        let children = parse_sitemap(&base, sitemap_index);
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].1, ResourceKind::Sitemap);
    }

    #[test]
    fn sitemap_content_type_must_be_xml() {
        assert!(is_xml_content_type("application/xml; charset=utf-8"));
        assert!(is_xml_content_type("application/sitemap+xml"));
        assert!(!is_xml_content_type("application/xml-malformed"));
        assert!(!is_xml_content_type("text/html"));
    }

    #[test]
    fn robots_sitemap_discovery_is_bounded() {
        let robots = (0..=MAX_SITEMAPS_PER_HOST)
            .map(|index| format!("Sitemap: https://example.test/{index}.xml\n"))
            .collect::<String>();
        let mut metadata = RobotsMetadata::default();
        parse_robotstxt(&robots, &mut metadata);
        assert_eq!(metadata.sitemaps.len(), MAX_SITEMAPS_PER_HOST);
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
