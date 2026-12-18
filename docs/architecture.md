# Search architecture and design notes

This project uses familiar search-system stages as inspiration, while keeping its implementation small and independently written.

## What established systems do

- **Apache Nutch** describes an extensible, scalable crawler and exposes separate crawl/fetch/parse/index stages. Its crawler threat-model draft treats fetched pages, redirects, robots files, and sitemaps as untrusted input and calls out URL scope and parser/resource limits as important controls. Those are useful architectural and safety lessons; the threat-model document itself identifies some recommendations as draft or inferred.
- **Google's robots.txt parser project** explains the Robots Exclusion Protocol as a way for site owners to express crawler access preferences and links to [RFC 9309](https://www.rfc-editor.org/rfc/rfc9309), the protocol specification. The crawler uses a published robots parser rather than inventing directive matching rules.
- **BM25 and inverted indexes** are a common information-retrieval design: terms map to documents, and term frequency, document frequency, and document length contribute to ranking. This repository implements its own compact index and BM25 scoring in Rust.

## How this project applies those ideas

The code separates URL discovery/fetching/parsing (`src/crawler.rs`), persistence and index construction (`src/search.rs`), and HTTP/UI routes (`src/main.rs`, `web/`). Crawling starts from the editable `crawler/seeds.txt`, discovers same-origin links and robots-declared sitemaps, and feeds parsed pages into the local document store. Its per-run queued-resource budget can be configured from 1 to 1,000. The index is rebuilt from that store when the process starts.

Pages marked `noindex` are not indexed; `nofollow` links are not added to the crawl frontier; and an eligible same-origin canonical URL becomes the stored result URL. Per-host request spacing, bounded response size, crawl-resource limits, robots checks, same-origin restrictions, and public-address validation limit the crawler's footprint. Search supports Boolean exclusion and host-scoped `site:` filters in addition to the basic query operators; URL tokens are indexed at a lower ranking weight than page content.

This is deliberately not a distributed crawler, a complete RFC implementation beyond the robots parser's behavior, or a substitute for Google, Brave, or DuckDuckGo. It does not crawl the open web automatically, execute page JavaScript, process compressed or every other sitemap format, or provide the scale and ranking signals of commercial engines. The implementation is original and does not copy source code from the referenced projects.

## Experimental distributed-query prototype

When `SEARCH_CLUSTER_SHARDS` is configured, a coordinator broadcasts each query to its local index and every listed peer's authenticated local-only shard endpoint. Each peer must have a disjoint corpus; the coordinator merges the returned results and paginates the combined first 200 results. The endpoint is separate from `/api/search` to prevent recursive coordinator fanout. `SEARCH_CLUSTER_TOKEN` is a shared bearer credential, and remote non-loopback origins must use HTTPS.

This design is deliberately a query-fanout prototype, not a complete distributed search architecture. There is no document-key routing, replica, write/crawl replication, peer discovery, partition rebalancing, consistency protocol, failover, or cross-shard calibrated ranking. A missing or malformed peer response fails the query rather than returning a partial result set. Per-shard score normalization is only a rough way to merge local BM25 rankings; quality may vary with shard sizes and content. The local JSON store and index are still loaded fully into each process's memory.

## Sources

- Apache Nutch project README: <https://github.com/apache/nutch/blob/master/README.md>
- Apache Nutch crawler threat-model draft: <https://github.com/apache/nutch/blob/master/THREAT_MODEL.md>
- Google robots.txt parser project and its links to the REP standard: <https://github.com/google/robotstxt>
- Robots Exclusion Protocol: <https://www.rfc-editor.org/rfc/rfc9309>
