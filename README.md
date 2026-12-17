# Rust Search Engine

[![License: Apache-2.0](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](LICENSE)

A small, self-hosted full-text search service written in Rust. It combines the Tantivy search library with an HTTP API and a browser-based demo interface.

## Features

- Full-text indexing and BM25 relevance ranking powered by [Tantivy](https://github.com/quickwit-oss/tantivy)
- Query syntax for phrases, boolean operators, and field-scoped searches
- Paginated JSON search API
- Lightweight web interface with showcase records indexed automatically on first startup
- Persistent local index; showcase records are not added again when an existing index is reopened

This repository is an extensible starting point, not a web crawler or a distributed web-scale search service. Crawling, distributed indexing, production authentication, and operational hardening require additional components and are not included.

## Requirements

- Rust stable (edition 2024)

## Run

```sh
cargo run --release
```

Open [http://127.0.0.1:3000](http://127.0.0.1:3000). The first run creates `data/index` and indexes the bundled showcase records. Set `SEARCH_INDEX_DIR` to use another index directory and `SEARCH_BIND` to change the listening address.

## Search API

```sh
curl 'http://127.0.0.1:3000/api/search?q=rust%20AND%20search&page=1&per_page=10'
```

`q` is required. `page` is one-based and defaults to `1`; `per_page` defaults to `10` and is limited to `50`. Search terms use Tantivy's query parser, including quoted phrases, `AND`/`OR`, and field names such as `title:rust`.

The response contains the query, current page, page size, total match count, whether another page exists, and the matching records with title, URL, category, excerpt, and relevance score. Invalid query syntax returns HTTP `400`.

## Project layout

```text
src/             Rust HTTP server and search/indexing logic
web/index.html   Static search interface
data/index/      Generated local Tantivy index (not committed)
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

Licensed under the [Apache License, Version 2.0](LICENSE).
