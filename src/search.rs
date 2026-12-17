use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const MAX_PAGE_SIZE: usize = 50;
const MAX_QUERY_LENGTH: usize = 512;
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;
const FIELD_WEIGHTS: [f64; 3] = [2.5, 1.0, 1.5];
const FIELD_NAMES: [&str; 3] = ["title", "body", "category"];
const DOCUMENTS_FILE: &str = "documents.json";

pub struct SearchEngine {
    index: SearchIndex,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Document {
    title: String,
    url: String,
    body: String,
    category: String,
}

#[derive(Debug)]
pub enum SearchError {
    InvalidQuery(String),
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

struct SearchIndex {
    documents: Vec<Document>,
    postings: HashMap<String, PostingList>,
    document_lengths: Vec<[usize; 3]>,
    average_lengths: [f64; 3],
}

#[derive(Default)]
struct PostingList {
    entries: Vec<Posting>,
    field_document_frequencies: [usize; 3],
}

struct Posting {
    document_id: usize,
    fields: [Option<Occurrence>; 3],
}

struct Occurrence {
    positions: Vec<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Field {
    Title,
    Body,
    Category,
}

impl Field {
    fn index(self) -> usize {
        match self {
            Self::Title => 0,
            Self::Body => 1,
            Self::Category => 2,
        }
    }

    fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "title" => Some(Self::Title),
            "body" => Some(Self::Body),
            "category" => Some(Self::Category),
            _ => None,
        }
    }
}

#[derive(Debug)]
enum Query {
    Term {
        value: String,
        field: Option<Field>,
    },
    Phrase {
        terms: Vec<String>,
        field: Option<Field>,
    },
    And(Box<Query>, Box<Query>),
    Or(Box<Query>, Box<Query>),
}

#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    Phrase(String),
    And,
    Or,
    LeftParen,
    RightParen,
    Colon,
}

struct QueryParser {
    tokens: Vec<Token>,
    position: usize,
}

impl SearchEngine {
    pub fn open(path: PathBuf) -> Result<Self> {
        fs::create_dir_all(&path)
            .with_context(|| format!("could not create index directory {}", path.display()))?;
        let documents_path = path.join(DOCUMENTS_FILE);
        let documents = if documents_path.exists() {
            let contents = fs::read(&documents_path)
                .with_context(|| format!("could not read {}", documents_path.display()))?;
            serde_json::from_slice(&contents)
                .with_context(|| format!("could not parse {}", documents_path.display()))?
        } else {
            let documents = showcase_documents();
            save_documents(&documents_path, &documents)?;
            documents
        };
        Ok(Self {
            index: SearchIndex::build(documents),
        })
    }

    pub fn document_count(&self) -> u64 {
        self.index.documents.len() as u64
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
        if query_text.chars().count() > MAX_QUERY_LENGTH {
            return Err(SearchError::InvalidQuery(format!(
                "Queries are limited to {MAX_QUERY_LENGTH} characters."
            )));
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

        let query = QueryParser::parse(query_text).map_err(SearchError::InvalidQuery)?;
        let mut matches = self.index.evaluate(&query);
        let total_results = matches.len();
        let offset = page.saturating_sub(1).saturating_mul(per_page);
        let has_more = total_results > offset.saturating_add(per_page);

        let mut ranked: Vec<_> = matches.drain().collect();
        ranked.sort_unstable_by(|(left_id, left_score), (right_id, right_score)| {
            right_score
                .total_cmp(left_score)
                .then_with(|| left_id.cmp(right_id))
        });
        let results = ranked
            .into_iter()
            .skip(offset)
            .take(per_page)
            .map(|(document_id, score)| {
                let document = &self.index.documents[document_id];
                SearchResult {
                    title: document.title.clone(),
                    url: document.url.clone(),
                    category: document.category.clone(),
                    excerpt: excerpt(&document.body, query_text),
                    score: score as f32,
                }
            })
            .collect();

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

impl SearchIndex {
    fn build(documents: Vec<Document>) -> Self {
        let mut postings: HashMap<String, PostingList> = HashMap::new();
        let mut document_lengths = Vec::with_capacity(documents.len());
        let mut total_lengths = [0usize; 3];

        for (document_id, document) in documents.iter().enumerate() {
            let fields = [&document.title, &document.body, &document.category];
            let mut document_terms: HashMap<String, [Vec<usize>; 3]> = HashMap::new();
            let mut lengths = [0usize; 3];
            for (field_id, text) in fields.into_iter().enumerate() {
                for (position, term) in tokenize(text).into_iter().enumerate() {
                    document_terms
                        .entry(term)
                        .or_insert_with(|| std::array::from_fn(|_| Vec::new()))[field_id]
                        .push(position);
                    lengths[field_id] += 1;
                }
            }
            for (term, positions) in document_terms {
                let occurrences = std::array::from_fn(|field_id| {
                    (!positions[field_id].is_empty()).then(|| Occurrence {
                        positions: positions[field_id].clone(),
                    })
                });
                let posting_list = postings.entry(term).or_default();
                for (field_id, occurrence) in occurrences.iter().enumerate() {
                    if occurrence.is_some() {
                        posting_list.field_document_frequencies[field_id] += 1;
                    }
                }
                posting_list.entries.push(Posting {
                    document_id,
                    fields: occurrences,
                });
            }
            for (total, length) in total_lengths.iter_mut().zip(lengths) {
                *total += length;
            }
            document_lengths.push(lengths);
        }

        let document_count = documents.len().max(1) as f64;
        let average_lengths = total_lengths.map(|length| length as f64 / document_count);
        Self {
            documents,
            postings,
            document_lengths,
            average_lengths,
        }
    }

    fn evaluate(&self, query: &Query) -> HashMap<usize, f64> {
        match query {
            Query::Term { value, field } => self.evaluate_term(value, *field),
            Query::Phrase { terms, field } => self.evaluate_phrase(terms, *field),
            Query::And(left, right) => {
                let mut left_matches = self.evaluate(left);
                let right_matches = self.evaluate(right);
                left_matches.retain(|document_id, score| {
                    if let Some(right_score) = right_matches.get(document_id) {
                        *score += right_score;
                        true
                    } else {
                        false
                    }
                });
                left_matches
            }
            Query::Or(left, right) => {
                let mut matches = self.evaluate(left);
                for (document_id, score) in self.evaluate(right) {
                    *matches.entry(document_id).or_default() += score;
                }
                matches
            }
        }
    }

    fn evaluate_term(&self, term: &str, field: Option<Field>) -> HashMap<usize, f64> {
        let Some(posting_list) = self.postings.get(term) else {
            return HashMap::new();
        };
        let selected_fields: Vec<usize> = match field {
            Some(field) => vec![field.index()],
            None => (0..FIELD_NAMES.len()).collect(),
        };
        let mut matches = HashMap::with_capacity(posting_list.entries.len());
        for posting in &posting_list.entries {
            let score = selected_fields
                .iter()
                .map(|field_id| self.term_field_score(term, posting, *field_id))
                .sum::<f64>();
            if score > 0.0 {
                matches.insert(posting.document_id, score);
            }
        }
        matches
    }

    fn evaluate_phrase(&self, terms: &[String], field: Option<Field>) -> HashMap<usize, f64> {
        let Some(first_term) = terms.first() else {
            return HashMap::new();
        };
        let Some(first_postings) = self.postings.get(first_term) else {
            return HashMap::new();
        };
        let selected_fields: Vec<usize> = match field {
            Some(field) => vec![field.index()],
            None => (0..FIELD_NAMES.len()).collect(),
        };
        let mut matches = HashMap::new();

        for first_posting in &first_postings.entries {
            let mut best_score = 0.0f64;
            for field_id in &selected_fields {
                let Some(first_occurrence) = &first_posting.fields[*field_id] else {
                    continue;
                };
                let score = first_occurrence
                    .positions
                    .iter()
                    .filter_map(|start_position| {
                        let mut phrase_score = 0.0;
                        for (offset, term) in terms.iter().enumerate() {
                            let posting = self.posting_for(term, first_posting.document_id)?;
                            let Some(occurrence) = &posting.fields[*field_id] else {
                                return None;
                            };
                            if occurrence
                                .positions
                                .binary_search(&(start_position + offset))
                                .is_err()
                            {
                                return None;
                            }
                            phrase_score += self.term_field_score(term, posting, *field_id);
                        }
                        Some(phrase_score)
                    })
                    .sum::<f64>();
                best_score = best_score.max(score);
            }
            if best_score > 0.0 {
                matches.insert(first_posting.document_id, best_score);
            }
        }
        matches
    }

    fn posting_for(&self, term: &str, document_id: usize) -> Option<&Posting> {
        let entries = &self.postings.get(term)?.entries;
        entries
            .binary_search_by_key(&document_id, |posting| posting.document_id)
            .ok()
            .map(|index| &entries[index])
    }

    fn term_field_score(&self, term: &str, posting: &Posting, field_id: usize) -> f64 {
        let Some(occurrence) = &posting.fields[field_id] else {
            return 0.0;
        };
        let Some(posting_list) = self.postings.get(term) else {
            return 0.0;
        };
        let document_frequency = posting_list.field_document_frequencies[field_id];
        if document_frequency == 0 {
            return 0.0;
        }
        let document_count = self.documents.len() as f64;
        let df = document_frequency as f64;
        let inverse_document_frequency = (1.0 + (document_count - df + 0.5) / (df + 0.5)).ln();
        let term_frequency = occurrence.positions.len() as f64;
        let document_length = self.document_lengths[posting.document_id][field_id] as f64;
        let average_length = self.average_lengths[field_id].max(1.0);
        let normalization =
            term_frequency + BM25_K1 * (1.0 - BM25_B + BM25_B * document_length / average_length);
        FIELD_WEIGHTS[field_id] * inverse_document_frequency * term_frequency * (BM25_K1 + 1.0)
            / normalization
    }
}

impl QueryParser {
    fn parse(input: &str) -> std::result::Result<Query, String> {
        let tokens = lex(input)?;
        if tokens.is_empty() {
            return Err("The query does not contain any searchable terms.".to_owned());
        }
        let mut parser = Self {
            tokens,
            position: 0,
        };
        let query = parser.parse_or()?;
        if parser.position != parser.tokens.len() {
            return Err(format!(
                "Unexpected token near {}.",
                parser.tokens[parser.position].display()
            ));
        }
        Ok(query)
    }

    fn parse_or(&mut self) -> std::result::Result<Query, String> {
        let mut query = self.parse_and()?;
        while self.peek() == Some(&Token::Or) {
            self.position += 1;
            let right = self.parse_and()?;
            query = Query::Or(Box::new(query), Box::new(right));
        }
        Ok(query)
    }

    fn parse_and(&mut self) -> std::result::Result<Query, String> {
        let mut query = self.parse_primary()?;
        loop {
            if self.peek() == Some(&Token::And) {
                self.position += 1;
                let right = self.parse_primary()?;
                query = Query::And(Box::new(query), Box::new(right));
            } else if self.starts_primary() {
                let right = self.parse_primary()?;
                query = Query::And(Box::new(query), Box::new(right));
            } else {
                return Ok(query);
            }
        }
    }

    fn parse_primary(&mut self) -> std::result::Result<Query, String> {
        if self.peek() == Some(&Token::LeftParen) {
            self.position += 1;
            let query = self.parse_or()?;
            if self.peek() != Some(&Token::RightParen) {
                return Err("Missing closing parenthesis.".to_owned());
            }
            self.position += 1;
            return Ok(query);
        }

        let field = if let (Some(Token::Word(name)), Some(Token::Colon)) =
            (self.peek(), self.tokens.get(self.position + 1))
        {
            let field = Field::parse(name)
                .ok_or_else(|| format!("Unknown field '{name}'. Use title, body, or category."))?;
            self.position += 2;
            Some(field)
        } else {
            None
        };

        let token = self
            .tokens
            .get(self.position)
            .ok_or_else(|| "Expected a search term.".to_owned())?;
        self.position += 1;
        match token {
            Token::Word(value) => {
                let terms = tokenize(value);
                terms_to_query(terms, field)
            }
            Token::Phrase(value) => {
                let terms = tokenize(value);
                if terms.is_empty() {
                    return Err("A phrase must contain at least one searchable term.".to_owned());
                }
                if terms.len() == 1 {
                    Ok(Query::Term {
                        value: terms.into_iter().next().expect("one term exists"),
                        field,
                    })
                } else {
                    Ok(Query::Phrase { terms, field })
                }
            }
            _ => Err("Expected a search term or quoted phrase.".to_owned()),
        }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.position)
    }

    fn starts_primary(&self) -> bool {
        matches!(
            self.peek(),
            Some(Token::Word(_) | Token::Phrase(_) | Token::LeftParen)
        )
    }
}

impl Token {
    fn display(&self) -> &str {
        match self {
            Self::Word(_) => "word",
            Self::Phrase(_) => "phrase",
            Self::And => "AND",
            Self::Or => "OR",
            Self::LeftParen => "(",
            Self::RightParen => ")",
            Self::Colon => ":",
        }
    }
}

fn terms_to_query(terms: Vec<String>, field: Option<Field>) -> std::result::Result<Query, String> {
    let mut terms = terms.into_iter();
    let first = terms
        .next()
        .ok_or_else(|| "A search term must contain letters or numbers.".to_owned())?;
    Ok(terms.fold(
        Query::Term {
            value: first,
            field,
        },
        |query, value| Query::And(Box::new(query), Box::new(Query::Term { value, field })),
    ))
}

fn lex(input: &str) -> std::result::Result<Vec<Token>, String> {
    let characters: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut position = 0;
    while position < characters.len() {
        let character = characters[position];
        if character.is_whitespace() {
            position += 1;
            continue;
        }
        match character {
            '(' => {
                tokens.push(Token::LeftParen);
                position += 1;
            }
            ')' => {
                tokens.push(Token::RightParen);
                position += 1;
            }
            ':' => {
                tokens.push(Token::Colon);
                position += 1;
            }
            '"' => {
                position += 1;
                let mut phrase = String::new();
                let mut closed = false;
                while position < characters.len() {
                    match characters[position] {
                        '\\' if position + 1 < characters.len()
                            && characters[position + 1] == '"' =>
                        {
                            phrase.push('"');
                            position += 2;
                        }
                        '"' => {
                            position += 1;
                            closed = true;
                            break;
                        }
                        value => {
                            phrase.push(value);
                            position += 1;
                        }
                    }
                }
                if !closed {
                    return Err("Unterminated quoted phrase.".to_owned());
                }
                tokens.push(Token::Phrase(phrase));
            }
            _ => {
                let start = position;
                while position < characters.len()
                    && !characters[position].is_whitespace()
                    && !matches!(characters[position], '(' | ')' | ':' | '"')
                {
                    position += 1;
                }
                let word: String = characters[start..position].iter().collect();
                match word.to_ascii_uppercase().as_str() {
                    "AND" => tokens.push(Token::And),
                    "OR" => tokens.push(Token::Or),
                    _ => tokens.push(Token::Word(word)),
                }
            }
        }
    }
    Ok(tokens)
}

fn tokenize(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut current = String::new();
    for character in text.chars() {
        if character.is_alphanumeric() {
            current.extend(character.to_lowercase());
        } else if !current.is_empty() {
            terms.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        terms.push(current);
    }
    terms
}

fn save_documents(path: &Path, documents: &[Document]) -> Result<()> {
    let encoded = serde_json::to_vec_pretty(documents).context("could not encode documents")?;
    fs::write(path, encoded).with_context(|| format!("could not write {}", path.display()))
}

fn excerpt(body: &str, query: &str) -> String {
    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if body.chars().count() <= 220 {
        return body;
    }

    let query_term = tokenize(query).into_iter().next();
    let start = query_term
        .and_then(|term| {
            body.to_lowercase()
                .find(&term)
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

fn showcase_documents() -> Vec<Document> {
    [
        (
            "Building a Full-Text Search Index",
            "https://example.com/guides/full-text-indexing",
            "Search",
            "A practical introduction to building a full-text index. Learn how tokenization, inverted indexes, and relevance ranking help search systems find useful documents quickly.",
        ),
        (
            "Rust Performance Engineering",
            "https://example.com/guides/rust-performance",
            "Rust",
            "Measure Rust programs before optimizing them. This guide covers profiling, allocation reduction, efficient data structures, and repeatable benchmarks for performance-sensitive services.",
        ),
        (
            "Understanding BM25 Ranking",
            "https://example.com/search/bm25-ranking",
            "Search",
            "BM25 ranks documents by balancing term frequency, document length, and how rare a search term is across the collection. It is a reliable baseline for text relevance.",
        ),
        (
            "Designing a Search API",
            "https://example.com/architecture/search-api",
            "Architecture",
            "A search API should validate queries, return stable result shapes, support bounded pagination, and report errors clearly. Keep indexing and HTTP concerns separated.",
        ),
        (
            "Inverted Indexes Explained",
            "https://example.com/search/inverted-indexes",
            "Search",
            "An inverted index maps each normalized token to the documents that contain it. Posting lists make text retrieval efficient without scanning every document for every query.",
        ),
        (
            "Concurrency with Tokio",
            "https://example.com/rust/tokio-concurrency",
            "Rust",
            "Tokio provides an asynchronous runtime for network services. Use bounded work, share immutable search readers, and keep blocking indexing tasks away from async request workers.",
        ),
        (
            "Search Query Syntax",
            "https://example.com/search/query-syntax",
            "Search",
            "Searchers can support phrase queries, boolean operators, and field-scoped terms. Clear syntax errors and query limits help users build valid searches safely.",
        ),
        (
            "Pagination for Search Results",
            "https://example.com/web/paginated-results",
            "Web",
            "Paginated search results should have a bounded page size, a stable sort order, and explicit metadata indicating whether more matches are available.",
        ),
        (
            "Indexing Documents Incrementally",
            "https://example.com/search/incremental-indexing",
            "Search",
            "Incremental indexing applies new and updated documents without rebuilding an entire collection. Commit boundaries determine when newly indexed documents become visible to searchers.",
        ),
        (
            "Open Source Project Health",
            "https://example.com/open-source/project-health",
            "Open Source",
            "A healthy open source project documents installation, usage, contribution workflows, supported features, licensing, and known limitations so that new contributors can get started.",
        ),
        (
            "Faceted Search Interfaces",
            "https://example.com/search/facets",
            "Search",
            "Facets summarize matching documents by attributes such as category or date. They help people narrow broad result sets while preserving relevant ranking.",
        ),
        (
            "Benchmarking Search Latency",
            "https://example.com/performance/search-benchmarks",
            "Performance",
            "Search benchmarks should use representative corpora and queries, report latency percentiles and throughput, and record hardware and configuration to make comparisons meaningful.",
        ),
    ]
    .into_iter()
    .map(|(title, url, category, body)| Document {
        title: title.to_owned(),
        url: url.to_owned(),
        body: body.to_owned(),
        category: category.to_owned(),
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
        time::SystemTime,
    };

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    fn temporary_index_path() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("system clock should be after the Unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "rust-search-engine-test-{nonce}-{}",
            NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn custom_index_supports_search_ranking_phrases_and_pagination() {
        let path = temporary_index_path();
        let engine = SearchEngine::open(path.clone()).expect("index should open");
        let first_page = engine.search("search", 1, 2).expect("query should succeed");
        let second_page = engine.search("search", 2, 2).expect("query should succeed");
        let phrase = engine
            .search("\"BM25 ranking\"", 1, 10)
            .expect("phrase query should succeed");

        assert_eq!(engine.document_count(), 12);
        assert!(first_page.total_results > 2);
        assert!(first_page.has_more);
        assert_eq!(first_page.results.len(), 2);
        assert!(!second_page.results.is_empty());
        assert_ne!(first_page.results[0].url, second_page.results[0].url);
        assert_eq!(phrase.total_results, 1);
        assert_eq!(phrase.results[0].title, "Understanding BM25 Ranking");
        drop(engine);

        let reopened = SearchEngine::open(path.clone()).expect("documents should reload");
        assert_eq!(reopened.document_count(), 12);
        fs::remove_dir_all(path).expect("temporary index should be removed");
    }

    #[test]
    fn custom_query_parser_supports_boolean_fielded_and_grouped_queries() {
        let path = temporary_index_path();
        let engine = SearchEngine::open(path.clone()).expect("index should open");

        let title_search = engine
            .search("title:rust", 1, 10)
            .expect("field query should succeed");
        assert_eq!(title_search.total_results, 1);
        assert_eq!(
            title_search.results[0].title,
            "Rust Performance Engineering"
        );

        let boolean = engine
            .search("rust AND (performance OR tokio)", 1, 10)
            .expect("boolean query should succeed");
        assert_eq!(boolean.total_results, 2);

        let unknown_field = engine.search("author:rust", 1, 10);
        assert!(matches!(unknown_field, Err(SearchError::InvalidQuery(_))));
        let unterminated_phrase = engine.search("\"rust", 1, 10);
        assert!(matches!(
            unterminated_phrase,
            Err(SearchError::InvalidQuery(_))
        ));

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
