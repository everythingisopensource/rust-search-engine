# Rust Search Engine

[![License: Apache-2.0](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](LICENSE)

A small, self-hosted full-text search service written in Rust. Its inverted index, query parser, phrase matching, and BM25 ranking are implemented in this project, alongside an HTTP API and a browser-based demo interface.

## Features

- Project-owned inverted index and BM25 relevance ranking
- Query syntax for phrases, boolean operators, and field-scoped searches
- Paginated JSON search API
- Lightweight web interface with showcase records indexed automatically on first startup
- Persistent showcase documents; the in-memory inverted index is built from them on startup

This repository is an extensible starting point, not a web crawler or a distributed web-scale search service. Crawling, distributed indexing, production authentication, and operational hardening require additional components and are not included.

## Requirements

- Rust stable (edition 2024)

## Run

```sh
cargo run --release
```

Open [http://127.0.0.1:3000](http://127.0.0.1:3000). The first run creates `data/index/documents.json` and stores the bundled showcase records. Set `SEARCH_INDEX_DIR` to use another data directory and `SEARCH_BIND` to change the listening address.

## Search API

```sh
curl 'http://127.0.0.1:3000/api/search?q=rust%20AND%20search&page=1&per_page=10'
```

`q` is required. `page` is one-based and defaults to `1`; `per_page` defaults to `10` and is limited to `50`. The project-owned query parser supports quoted phrases, `AND`/`OR`, parentheses, and field names such as `title:rust`. Adjacent terms are treated as `AND`. Searchable fields are `title`, `body`, and `category`.

The response contains the query, current page, page size, total match count, whether another page exists, and the matching records with title, URL, category, excerpt, and relevance score. Invalid query syntax returns HTTP `400`.

## Project layout

```text
src/             Rust HTTP server, query parser, inverted index, and ranking
web/index.html   Static search interface
data/index/      Generated showcase document store (not committed)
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

Licensed under the [Apache License, Version 2.0](LICENSE). The tokenizer, inverted-index construction, query parser, phrase matching, and BM25 ranking are implemented in this project. The service also uses third-party Rust crates for HTTP, serialization, and error handling; each crate retains its own license terms, which do not change this project's license.
