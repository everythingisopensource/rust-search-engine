# Warning: production use and crawler operation

This repository is an experimental, open-source search-engine project. Its Apache-2.0 license permits use and modification, but does **not** mean the software is production-certified, secure for every deployment, or capable of web-scale crawling. There is no service-level guarantee or warranty.

## Capacity and reliability

The current engine loads the complete JSON document collection into memory and rebuilds an in-memory inverted index when it starts and after a crawl. Index updates rewrite the document store. Its optional distributed-query mode is an experimental broadcast coordinator over manually configured, disjoint shard indexes. It has no replicas, failover, incremental on-disk index, peer discovery, or tested capacity target. Large collections can use substantial memory, make startup and updates slow, or exhaust available resources. Thousands of visitors or billions of documents have not been tested or established as supported workloads.

Cluster mode sends every search query to every configured peer and only supports the first 200 merged results. It fails searches when any peer is unavailable, and its per-shard score normalization is not globally calibrated. All nodes must use a shared `SEARCH_CLUSTER_TOKEN`; use HTTPS for non-loopback peers because the token is a bearer credential. This does not provide replication or make crawling on one node visible on other nodes.

Do not advertise or rely on this version as a general-purpose public search service. Before handling important traffic or data, measure it with representative corpora and load, add monitoring and backup/restore procedures, and independently review its security and operational behavior.

## Network exposure

The server binds to `127.0.0.1` by default. A non-loopback bind requires a `CRAWL_API_TOKEN` of at least 32 visible ASCII characters, which protects the crawl endpoint; the public search and health endpoints have no built-in rate limiting. The internal shard-search endpoint requires `SEARCH_CLUSTER_TOKEN`, but is not a replacement for network isolation and TLS. **Do not expose it to a public or shared network without adding appropriate access controls, TLS, abuse monitoring, and resource quotas**, typically at a reverse proxy. Anyone able to reach the crawl endpoint with a valid token can request outbound fetches to the configured seed sites and consume your network and compute resources.

## Crawling and indexed content

Crawling sends requests to third-party servers. Configure only sites you are authorized to crawl, follow their terms and applicable law, and use conservative limits. `robots.txt` is a crawler preference protocol, not proof of permission. The crawler's scope, robots, timing, response-size, and page-count safeguards reduce risk but cannot eliminate every operational, legal, or security issue.

Crawled text is stored locally and exposed through search results to anyone who can access the service. Do not crawl private, confidential, personal, or otherwise restricted material unless you have authorization and have configured suitable access controls, retention, and deletion procedures.

## Before production deployment

At minimum, assess authentication and authorization, TLS and network boundaries, rate limits and quotas, observability and alerting, backups and recovery, data-retention requirements, dependency updates, and load/failure testing. A deployment that needs millions or billions of documents also needs substantial indexing and storage architecture beyond the current single-process implementation.
