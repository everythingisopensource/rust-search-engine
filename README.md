# Rust Search Engine

[![License: Apache-2.0](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](LICENSE)

A self-hosted search service with a project-owned Rust inverted index, a seed-based web crawler, and a simple search interface.

## Features

- Inverted indexing, phrase and boolean queries, field filters, and BM25 ranking implemented in this project
- Crawler for a small, editable list of seed URLs
- Discovers same-origin links and robots.txt-declared sitemaps; honors page-level `noindex`, `nofollow`, and same-origin canonical URLs
- Persistent crawled-page records in `data/crawled/documents.json`; the search index is built from these records at startup
- Google/DDG-inspired, responsive search UI with crawl controls and paginated results
- Atomic document-store updates and index rebuilds that leave queries available
- Graceful shutdown on Ctrl-C/SIGTERM, crawl status, host restrictions, response-size limits, and a page cap
- Optional read-only query fanout across configured, disjoint index shards

This is an experimental search project, not a web-scale crawler or production distributed search service. Its optional cluster mode is a small broadcast coordinator prototype, not a claim of billion-user or billion-document capacity.

**Production warning:** this version is experimental, has no search API authentication or rate limiting, and loads its complete corpus and index into memory. Public binds require a crawl API token, but read [`WARNING.md`](WARNING.md) before deploying or crawling.

## Crawler warning

Crawling sends HTTP requests to external websites. Only crawl sites you are permitted to access, and check their terms and policies. The crawler identifies itself as `RustSearchEngineBot`, checks each host's `robots.txt` before fetching pages, stays on the exact origin of each configured seed, waits at least one second between requests to the same origin, limits responses to 2 MiB, and fetches at most 20 pages per run. If a host's `robots.txt` cannot be fetched, that host is skipped for the run. These safeguards do not replace site-specific rules or permission.

The seed file is [`crawler/seeds.txt`](crawler/seeds.txt). It contains real public documentation-site URLs, not bundled search results. The crawler extracts page titles and text when run; fetched pages are stored locally and used as the search corpus.

The crawler is manually triggered from the UI or with `POST /api/crawl`. It does not crawl during startup. The robots policy follows the [Robots Exclusion Protocol (RFC 9309)](https://www.rfc-editor.org/rfc/rfc9309), using Google's open-source robots parser.

The server binds to localhost by default. A non-loopback `SEARCH_BIND` requires `CRAWL_API_TOKEN`, which protects the crawl endpoint; search and health endpoints remain public. Add TLS and request rate limits at a reverse proxy before exposing the service publicly.

## Run

```sh
cargo run --release
```

Open [http://127.0.0.1:3000](http://127.0.0.1:3000), then select **Crawl seed sites** to fetch and index pages. Crawling is user-triggered; startup does not contact the seed sites. The index is persisted under `data/crawled/` and reloaded on restart.

To crawl from a script:

```sh
curl -X POST http://127.0.0.1:3000/api/crawl
```

For a protected crawl endpoint, set a randomly generated `CRAWL_API_TOKEN` (at least 32 visible ASCII characters) and send it as a bearer token. The web UI prompts for the token when needed.

```sh
export CRAWL_API_TOKEN="$(openssl rand -hex 32)"
curl -X POST http://127.0.0.1:3000/api/crawl \
  -H "Authorization: Bearer $CRAWL_API_TOKEN"
```

The health endpoint reports the indexed page count:

```sh
curl http://127.0.0.1:3000/api/health
```

## Search API

```sh
curl 'http://127.0.0.1:3000/api/search?q=rust%20AND%20performance&page=1&per_page=10'
```

`q` is required. `page` is one-based and defaults to `1`; `per_page` defaults to `10` and is limited to `50`. Search supports quoted phrases, `AND`/`OR`/`NOT`, parentheses, and field-scoped terms such as `title:rust`, `url:guide`, and `category:docs`. Adjacent terms are treated as `AND`. `site:example.com` limits matches to that host and its subdomains. BM25 ranking covers title, body, category, and URL terms, with title matches weighted higher; long results receive excerpts centered on matching terms.

The crawl resource budget defaults to `20`. Set `CRAWL_MAX_RESOURCES` to a value from `1` to `1000` to configure the maximum page and sitemap fetches attempted per crawl run. The separate seed-host `robots.txt` check is also performed once per origin and is not included in this budget.

## Experimental shard fanout

Set `SEARCH_CLUSTER_SHARDS` to a comma-separated list of remote shard origins to make this node query its local index and those peers concurrently. Every node must contain a **disjoint** part of the corpus; this prototype broadcasts each query to every configured peer rather than routing by document key. Remote shards must use HTTPS except for loopback addresses, and every cluster node must share a `SEARCH_CLUSTER_TOKEN` of at least 32 visible ASCII characters. Configure that token on a node even if it has no peers, so it can authenticate incoming shard requests. The internal shard endpoint is separate from `/api/search`, so peer queries do not recursively fan out.

Run a local three-node demo with two disjoint, synthetic sample corpora:

```sh
sh examples/cluster-demo/run.sh
```

The demo builds the release binary, runs two shard nodes and a coordinator on loopback ports `3100`-`3102`, prints health and federated results, and stops the processes when you press Ctrl-C. The sample documents are synthetic and live in separate JSON files, not Rust code.

The coordinator supports up to 15 remote shards and the first 200 global results. It fails the whole request if a configured peer is unavailable or returns inconsistent data. Results are globally ordered after normalizing each shard's scores by its top score, so ranking is approximate and shard-local BM25 scores are not globally calibrated. There is no replication, write propagation, replica failover, membership discovery, or consistency protocol; crawling on one node does not update other nodes. See [`WARNING.md`](WARNING.md) before exposing any node.

## Configuration

- `SEARCH_BIND`: listening address; defaults to `127.0.0.1:3000`
- `CRAWL_API_TOKEN`: bearer token for crawl requests; required with at least 32 visible ASCII characters when `SEARCH_BIND` is not loopback
- `SEARCH_INDEX_DIR`: crawled-document storage directory; defaults to `data/crawled`
- `CRAWL_SEEDS_FILE`: seed URL file; defaults to `crawler/seeds.txt`
- `CRAWL_MAX_RESOURCES`: maximum queued page/sitemap resources per run; defaults to `20`, maximum `1000`
- `SEARCH_CLUSTER_SHARDS`: comma-separated HTTPS shard origins; HTTP is allowed for loopback-only local demos
- `SEARCH_CLUSTER_TOKEN`: shared bearer token for cluster shard requests; required on coordinators and all nodes serving shard requests

## Project layout

```text
src/                  Rust HTTP server, crawler, query parser, inverted index, and ranking
web/                  Search interface (HTML, CSS, and API-connected JavaScript)
crawler/seeds.txt     Initial URLs; edit to choose crawl sources
data/crawled/         Persistent pages fetched by the crawler (local, not committed)
examples/cluster-demo/ Synthetic shard data and a local multi-node demo
docs/architecture.md  Research notes, design decisions, and sources
WARNING.md            Production, capacity, and crawler-use warnings
```

## Development

```sh
cargo fmt --check
cargo test
cargo clippy --all-targets --all-features -- -D warnings
```

## Contributing

Bug reports and feature proposals can be opened as [GitHub issues](https://github.com/everythingisopensource/rust-search-engine/issues). Pull requests are welcome; run the formatting, test, and lint commands above before submitting changes.

## License

Project code is licensed under the [Apache License, Version 2.0](LICENSE). Third-party crates retain their own licenses; for example, the HTML parser crate is ISC-licensed, while other dependencies are MIT and/or Apache-2.0. These dependency licenses do not change the license of this project. Review and preserve their notices when redistributing.

See [architecture and design notes](docs/architecture.md) for the external references and the original design choices they informed.
