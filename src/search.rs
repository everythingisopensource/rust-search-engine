use std::{fs, path::PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;
use tantivy::{
    Index, IndexReader, IndexWriter, TantivyDocument,
    collector::{Count, TopDocs},
    doc,
    query::QueryParser,
    schema::{Field, STORED, STRING, Schema, TEXT, Value},
};

const MAX_PAGE_SIZE: usize = 50;
const WRITER_MEMORY_BUDGET: usize = 50_000_000;

#[derive(Clone)]
pub struct SearchEngine {
    index: Index,
    reader: IndexReader,
    fields: SearchFields,
}

#[derive(Clone, Copy)]
struct SearchFields {
    title: Field,
    url: Field,
    body: Field,
    category: Field,
}

#[derive(Debug)]
pub enum SearchError {
    InvalidQuery(String),
    Internal(anyhow::Error),
}

#[derive(Debug, Serialize)]
pub struct SearchResponse {
    pub query: String,
    pub page: usize,
    pub per_page: usize,
    pub total_results: usize,
    pub has_more: bool,
    pub results: Vec<SearchResult>,
}

#[derive(Debug, Serialize)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub category: String,
    pub excerpt: String,
    pub score: f32,
}

impl SearchEngine {
    pub fn open(path: PathBuf) -> Result<Self> {
        fs::create_dir_all(&path)
            .with_context(|| format!("could not create index directory {}", path.display()))?;
        let is_new_index = fs::read_dir(&path)
            .with_context(|| format!("could not inspect index directory {}", path.display()))?
            .next()
            .is_none();

        let (schema, fields) = build_schema();
        let index = if is_new_index {
            Index::create_in_dir(&path, schema.clone())
                .with_context(|| format!("could not create index in {}", path.display()))?
        } else {
            Index::open_in_dir(&path)
                .with_context(|| format!("could not open index in {}", path.display()))?
        };

        if is_new_index {
            seed_index(&index, fields)?;
        }

        let reader = index
            .reader()
            .context("could not initialize the search index reader")?;
        Ok(Self {
            index,
            reader,
            fields,
        })
    }

    pub fn document_count(&self) -> u64 {
        self.reader.searcher().num_docs()
    }

    pub fn search(
        &self,
        query_text: &str,
        page: usize,
        per_page: usize,
    ) -> std::result::Result<SearchResponse, SearchError> {
        let query_text = query_text.trim();
        if query_text.is_empty() {
            return Err(SearchError::InvalidQuery(
                "The query parameter must not be empty.".to_owned(),
            ));
        }
        if page == 0 {
            return Err(SearchError::InvalidQuery(
                "Page numbers start at 1.".to_owned(),
            ));
        }
        if per_page == 0 || per_page > MAX_PAGE_SIZE {
            return Err(SearchError::InvalidQuery(format!(
                "per_page must be between 1 and {MAX_PAGE_SIZE}."
            )));
        }

        let parser = QueryParser::for_index(
            &self.index,
            vec![self.fields.title, self.fields.body, self.fields.category],
        );
        let query = parser
            .parse_query(query_text)
            .map_err(|error| SearchError::InvalidQuery(error.to_string()))?;
        let searcher = self.reader.searcher();
        let offset = page.saturating_sub(1).saturating_mul(per_page);
        let (total_results, top_docs) = searcher
            .search(
                &query,
                &(
                    Count,
                    TopDocs::with_limit(per_page)
                        .and_offset(offset)
                        .order_by_score(),
                ),
            )
            .map_err(|error| SearchError::Internal(error.into()))?;
        let has_more = total_results > offset.saturating_add(per_page);
        let results = top_docs
            .into_iter()
            .map(|(score, address)| {
                let document: TantivyDocument = searcher
                    .doc(address)
                    .map_err(|error| SearchError::Internal(error.into()))?;
                Ok(SearchResult {
                    title: stored_text(&document, self.fields.title),
                    url: stored_text(&document, self.fields.url),
                    category: stored_text(&document, self.fields.category),
                    excerpt: excerpt(&stored_text(&document, self.fields.body), query_text),
                    score,
                })
            })
            .collect::<std::result::Result<Vec<_>, SearchError>>()?;

        Ok(SearchResponse {
            query: query_text.to_owned(),
            page,
            per_page,
            total_results,
            has_more,
            results,
        })
    }
}

fn build_schema() -> (Schema, SearchFields) {
    let mut builder = Schema::builder();
    let title = builder.add_text_field("title", TEXT | STORED);
    let url = builder.add_text_field("url", STRING | STORED);
    let body = builder.add_text_field("body", TEXT | STORED);
    let category = builder.add_text_field("category", TEXT | STORED);
    (
        builder.build(),
        SearchFields {
            title,
            url,
            body,
            category,
        },
    )
}

fn seed_index(index: &Index, fields: SearchFields) -> Result<()> {
    let mut writer: IndexWriter = index
        .writer(WRITER_MEMORY_BUDGET)
        .context("could not create the index writer")?;
    for record in showcase_records() {
        writer
            .add_document(doc!(
                fields.title => record.title,
                fields.url => record.url,
                fields.body => record.body,
                fields.category => record.category,
            ))
            .context("could not add a showcase record to the index")?;
    }
    writer
        .commit()
        .context("could not commit the search index")?;
    Ok(())
}

fn stored_text(document: &TantivyDocument, field: Field) -> String {
    document
        .get_first(field)
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_owned()
}

fn excerpt(body: &str, query: &str) -> String {
    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if body.chars().count() <= 220 {
        return body;
    }

    let query_term = query
        .split(|character: char| !character.is_alphanumeric())
        .find(|term| term.len() > 2);
    let start = query_term
        .and_then(|term| {
            body.to_lowercase()
                .find(&term.to_lowercase())
                .map(|position| position.saturating_sub(60))
        })
        .unwrap_or(0);
    let excerpt = body
        .char_indices()
        .find(|(position, _)| *position >= start)
        .map(|(position, _)| &body[position..])
        .unwrap_or(&body);
    let end = excerpt
        .char_indices()
        .nth(220)
        .map(|(position, _)| position)
        .unwrap_or(excerpt.len());
    format!("{}…", excerpt[..end].trim())
}

fn showcase_records() -> [ShowcaseRecord; 12] {
    [
        ShowcaseRecord {
            title: "Building a Full-Text Search Index",
            url: "https://example.com/guides/full-text-indexing",
            category: "Search",
            body: "A practical introduction to building a full-text index. Learn how tokenization, inverted indexes, and relevance ranking help search systems find useful documents quickly.",
        },
        ShowcaseRecord {
            title: "Rust Performance Engineering",
            url: "https://example.com/guides/rust-performance",
            category: "Rust",
            body: "Measure Rust programs before optimizing them. This guide covers profiling, allocation reduction, efficient data structures, and repeatable benchmarks for performance-sensitive services.",
        },
        ShowcaseRecord {
            title: "Understanding BM25 Ranking",
            url: "https://example.com/search/bm25-ranking",
            category: "Search",
            body: "BM25 ranks documents by balancing term frequency, document length, and how rare a search term is across the collection. It is a reliable baseline for text relevance.",
        },
        ShowcaseRecord {
            title: "Designing a Search API",
            url: "https://example.com/architecture/search-api",
            category: "Architecture",
            body: "A search API should validate queries, return stable result shapes, support bounded pagination, and report errors clearly. Keep indexing and HTTP concerns separated.",
        },
        ShowcaseRecord {
            title: "Inverted Indexes Explained",
            url: "https://example.com/search/inverted-indexes",
            category: "Search",
            body: "An inverted index maps each normalized token to the documents that contain it. Posting lists make text retrieval efficient without scanning every document for every query.",
        },
        ShowcaseRecord {
            title: "Concurrency with Tokio",
            url: "https://example.com/rust/tokio-concurrency",
            category: "Rust",
            body: "Tokio provides an asynchronous runtime for network services. Use bounded work, share immutable search readers, and keep blocking indexing tasks away from async request workers.",
        },
        ShowcaseRecord {
            title: "Search Query Syntax",
            url: "https://example.com/search/query-syntax",
            category: "Search",
            body: "Searchers can support phrase queries, boolean operators, and field-scoped terms. Clear syntax errors and query limits help users build valid searches safely.",
        },
        ShowcaseRecord {
            title: "Pagination for Search Results",
            url: "https://example.com/web/paginated-results",
            category: "Web",
            body: "Paginated search results should have a bounded page size, a stable sort order, and explicit metadata indicating whether more matches are available.",
        },
        ShowcaseRecord {
            title: "Indexing Documents Incrementally",
            url: "https://example.com/search/incremental-indexing",
            category: "Search",
            body: "Incremental indexing applies new and updated documents without rebuilding an entire collection. Commit boundaries determine when newly indexed documents become visible to searchers.",
        },
        ShowcaseRecord {
            title: "Open Source Project Health",
            url: "https://example.com/open-source/project-health",
            category: "Open Source",
            body: "A healthy open source project documents installation, usage, contribution workflows, supported features, licensing, and known limitations so that new contributors can get started.",
        },
        ShowcaseRecord {
            title: "Faceted Search Interfaces",
            url: "https://example.com/search/facets",
            category: "Search",
            body: "Facets summarize matching documents by attributes such as category or date. They help people narrow broad result sets while preserving relevant ranking.",
        },
        ShowcaseRecord {
            title: "Benchmarking Search Latency",
            url: "https://example.com/performance/search-benchmarks",
            category: "Performance",
            body: "Search benchmarks should use representative corpora and queries, report latency percentiles and throughput, and record hardware and configuration to make comparisons meaningful.",
        },
    ]
}

struct ShowcaseRecord {
    title: &'static str,
    url: &'static str,
    body: &'static str,
    category: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::SystemTime};

    fn temporary_index_path() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("system clock should be after the Unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("rust-search-engine-test-{nonce}"))
    }

    #[test]
    fn new_index_contains_searchable_showcase_records_and_paginates() {
        let path = temporary_index_path();
        let engine = SearchEngine::open(path.clone()).expect("index should open");
        let first_page = engine.search("search", 1, 2).expect("query should succeed");
        let second_page = engine.search("search", 2, 2).expect("query should succeed");

        assert_eq!(engine.document_count(), 12);
        assert!(first_page.total_results > 2);
        assert!(first_page.has_more);
        assert_eq!(first_page.results.len(), 2);
        assert!(!second_page.results.is_empty());
        assert_ne!(
            first_page.results[0].url, second_page.results[0].url,
            "pages should contain different records"
        );
        drop(engine);

        let reopened = SearchEngine::open(path.clone()).expect("existing index should reopen");
        assert_eq!(
            reopened.document_count(),
            12,
            "reopening the index should not duplicate showcase records"
        );
        fs::remove_dir_all(path).expect("temporary index should be removed");
    }

    #[test]
    fn rejects_empty_queries_and_invalid_page_sizes() {
        let path = temporary_index_path();
        let engine = SearchEngine::open(path.clone()).expect("index should open");

        assert!(matches!(
            engine.search("  ", 1, 10),
            Err(SearchError::InvalidQuery(_))
        ));
        assert!(matches!(
            engine.search("rust", 0, 10),
            Err(SearchError::InvalidQuery(_))
        ));
        assert!(matches!(
            engine.search("rust", 1, MAX_PAGE_SIZE + 1),
            Err(SearchError::InvalidQuery(_))
        ));

        fs::remove_dir_all(path).expect("temporary index should be removed");
    }
}
