use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const MAX_PAGE_SIZE: usize = 50;
const MAX_QUERY_LENGTH: usize = 512;
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;
const FIELD_WEIGHTS: [f64; 4] = [2.5, 1.0, 1.5, 0.45];
const FIELD_NAMES: [&str; 4] = ["title", "body", "category", "url"];
const DOCUMENTS_FILE: &str = "documents.json";
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct SearchEngine {
    index: RwLock<SearchIndex>,
    update_lock: Mutex<()>,
    documents_path: PathBuf,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct IndexedDocument {
    pub title: String,
    pub url: String,
    pub body: String,
    pub category: String,
}

#[derive(Debug)]
pub enum SearchError {
    InvalidQuery(String),
    Internal(anyhow::Error),
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SearchResponse {
    pub query: String,
    pub page: usize,
    pub per_page: usize,
    pub total_results: usize,
    pub has_more: bool,
    pub results: Vec<SearchResult>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub category: String,
    pub excerpt: String,
    pub score: f32,
}

struct SearchIndex {
    documents: Vec<IndexedDocument>,
    postings: HashMap<String, PostingList>,
    site_documents: HashMap<String, Vec<usize>>,
    document_lengths: Vec<[usize; 4]>,
    average_lengths: [f64; 4],
}

#[derive(Default)]
struct PostingList {
    entries: Vec<Posting>,
    field_document_frequencies: [usize; 4],
}

struct Posting {
    document_id: usize,
    fields: [Option<Occurrence>; 4],
}

struct Occurrence {
    positions: Vec<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Field {
    Title,
    Body,
    Category,
    Url,
}

impl Field {
    fn index(self) -> usize {
        match self {
            Self::Title => 0,
            Self::Body => 1,
            Self::Category => 2,
            Self::Url => 3,
        }
    }

    fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "title" => Some(Self::Title),
            "body" => Some(Self::Body),
            "category" => Some(Self::Category),
            "url" => Some(Self::Url),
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
    Site(String),
    Phrase {
        terms: Vec<String>,
        field: Option<Field>,
    },
    Not(Box<Query>),
    And(Box<Query>, Box<Query>),
    Or(Box<Query>, Box<Query>),
}

#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    Phrase(String),
    And,
    Not,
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
            let documents = Vec::new();
            save_documents(&documents_path, &documents)?;
            documents
        };
        Ok(Self {
            index: RwLock::new(SearchIndex::build(documents)),
            update_lock: Mutex::new(()),
            documents_path,
        })
    }

    pub fn document_count(&self) -> Result<u64> {
        let index = self
            .index
            .read()
            .map_err(|_| anyhow::anyhow!("search index lock is poisoned"))?;
        Ok(index.documents.len() as u64)
    }

    pub fn index_documents(&self, documents: Vec<IndexedDocument>) -> Result<()> {
        let _update_guard = self
            .update_lock
            .lock()
            .map_err(|_| anyhow::anyhow!("search index update lock is poisoned"))?;
        let index = self
            .index
            .read()
            .map_err(|_| anyhow::anyhow!("search index lock is poisoned"))?;
        let mut all_documents = index.documents.clone();
        drop(index);
        let mut document_ids: HashMap<String, usize> = all_documents
            .iter()
            .enumerate()
            .map(|(document_id, document)| (document.url.clone(), document_id))
            .collect();
        for document in documents {
            if let Some(document_id) = document_ids.get(&document.url).copied() {
                all_documents[document_id] = document;
            } else {
                document_ids.insert(document.url.clone(), all_documents.len());
                all_documents.push(document);
            }
        }
        let updated_index = SearchIndex::build(all_documents);
        save_documents(&self.documents_path, &updated_index.documents)?;
        *self
            .index
            .write()
            .map_err(|_| anyhow::anyhow!("search index lock is poisoned"))? = updated_index;
        Ok(())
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
        let index = self
            .index
            .read()
            .map_err(|_| SearchError::Internal(anyhow::anyhow!("search index lock is poisoned")))?;
        let mut matches = index.evaluate(&query);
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
                let document = &index.documents[document_id];
                SearchResult {
                    title: document.title.clone(),
                    url: document.url.clone(),
                    category: document.category.clone(),
                    excerpt: excerpt(&document.body, &query_terms(&query)),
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
    fn build(documents: Vec<IndexedDocument>) -> Self {
        let mut postings: HashMap<String, PostingList> = HashMap::new();
        let mut site_documents: HashMap<String, Vec<usize>> = HashMap::new();
        let mut document_lengths = Vec::with_capacity(documents.len());
        let mut total_lengths = [0usize; 4];

        for (document_id, document) in documents.iter().enumerate() {
            let parsed_url = url::Url::parse(&document.url).ok();
            if let Some(host) = parsed_url.as_ref().and_then(url::Url::host_str) {
                site_documents
                    .entry(host.to_owned())
                    .or_default()
                    .push(document_id);
                if matches!(
                    parsed_url.as_ref().and_then(url::Url::host),
                    Some(url::Host::Domain(_))
                ) {
                    let mut suffix = host;
                    while let Some((_, parent)) = suffix.split_once('.') {
                        site_documents
                            .entry(parent.to_owned())
                            .or_default()
                            .push(document_id);
                        suffix = parent;
                    }
                }
            }
            let url_text = parsed_url
                .as_ref()
                .map(|url| format!("{} {}", url.host_str().unwrap_or_default(), url.path()))
                .unwrap_or_else(|| document.url.clone());
            let fields = [
                &document.title,
                &document.body,
                &document.category,
                &url_text,
            ];
            let mut document_terms: HashMap<String, [Vec<usize>; 4]> = HashMap::new();
            let mut lengths = [0usize; 4];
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
            site_documents,
            document_lengths,
            average_lengths,
        }
    }

    fn evaluate(&self, query: &Query) -> HashMap<usize, f64> {
        match query {
            Query::Term { value, field } => self.evaluate_term(value, *field),
            Query::Site(host) => self.evaluate_site(host),
            Query::Phrase { terms, field } => self.evaluate_phrase(terms, *field),
            Query::Not(query) => {
                let excluded = self.evaluate(query);
                self.documents
                    .iter()
                    .enumerate()
                    .filter(|(document_id, _)| !excluded.contains_key(document_id))
                    .map(|(document_id, _)| (document_id, 0.0))
                    .collect()
            }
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

    fn evaluate_site(&self, host: &str) -> HashMap<usize, f64> {
        self.site_documents
            .get(host)
            .into_iter()
            .flatten()
            .map(|document_id| (*document_id, 0.0))
            .collect()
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
        let mut query = self.parse_not()?;
        loop {
            if self.peek() == Some(&Token::And) {
                self.position += 1;
                let right = self.parse_not()?;
                query = Query::And(Box::new(query), Box::new(right));
            } else if self.starts_primary() {
                let right = self.parse_not()?;
                query = Query::And(Box::new(query), Box::new(right));
            } else {
                return Ok(query);
            }
        }
    }

    fn parse_not(&mut self) -> std::result::Result<Query, String> {
        if self.peek() == Some(&Token::Not) {
            self.position += 1;
            Ok(Query::Not(Box::new(self.parse_not()?)))
        } else {
            self.parse_primary()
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

        let field_name = match (
            self.tokens.get(self.position),
            self.tokens.get(self.position + 1),
        ) {
            (Some(Token::Word(name)), Some(Token::Colon)) => {
                let name = name.to_ascii_lowercase();
                self.position += 2;
                Some(name)
            }
            _ => None,
        };

        let token = self
            .tokens
            .get(self.position)
            .ok_or_else(|| "Expected a search term.".to_owned())?;
        self.position += 1;
        if field_name.as_deref() == Some("site") {
            let Token::Word(host) = token else {
                return Err("site: expects a host name such as site:example.com.".to_owned());
            };
            let host = host.trim_end_matches('.').to_ascii_lowercase();
            if host.is_empty()
                || host.contains('/')
                || host.contains('@')
                || host.contains(':')
                || host.chars().any(char::is_whitespace)
                || url::Host::parse(&host).is_err()
            {
                return Err("site: expects a valid host name such as site:example.com.".to_owned());
            }
            return Ok(Query::Site(host));
        }
        let field = field_name
            .as_deref()
            .map(|name| {
                Field::parse(name).ok_or_else(|| {
                    format!("Unknown field '{name}'. Use title, body, category, url, or site.")
                })
            })
            .transpose()?;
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
            Some(Token::Word(_) | Token::Phrase(_) | Token::LeftParen | Token::Not)
        )
    }
}

impl Token {
    fn display(&self) -> &str {
        match self {
            Self::Word(_) => "word",
            Self::Phrase(_) => "phrase",
            Self::And => "AND",
            Self::Not => "NOT",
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
                    "NOT" => tokens.push(Token::Not),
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

fn query_terms(query: &Query) -> Vec<String> {
    match query {
        Query::Term { value, .. } => vec![value.clone()],
        Query::Site(_) => Vec::new(),
        Query::Phrase { terms, .. } => terms.clone(),
        Query::Not(_) => Vec::new(),
        Query::And(left, right) | Query::Or(left, right) => {
            let mut terms = query_terms(left);
            terms.extend(query_terms(right));
            terms
        }
    }
}

fn save_documents(path: &Path, documents: &[IndexedDocument]) -> Result<()> {
    let encoded = serde_json::to_vec_pretty(documents).context("could not encode documents")?;
    let parent = path
        .parent()
        .context("document store path does not have a parent directory")?;
    let (temporary_path, mut temporary_file) = create_temporary_file(path)?;
    let write_result: Result<()> = (|| {
        temporary_file
            .write_all(&encoded)
            .with_context(|| format!("could not write {}", temporary_path.display()))?;
        temporary_file
            .sync_all()
            .with_context(|| format!("could not sync {}", temporary_path.display()))?;
        drop(temporary_file);
        fs::rename(&temporary_path, path)
            .with_context(|| format!("could not replace {}", path.display()))?;
        Ok(())
    })();

    match write_result {
        Ok(()) => Ok(()),
        Err(error) => match fs::remove_file(&temporary_path) {
            Ok(()) => Err(error),
            Err(cleanup_error) if cleanup_error.kind() == std::io::ErrorKind::NotFound => {
                Err(error)
            }
            Err(cleanup_error) => Err(error.context(format!(
                "additionally, temporary file cleanup failed for {}: {cleanup_error}",
                temporary_path.display()
            ))),
        },
    }
    .with_context(|| format!("could not persist documents in {}", parent.display()))
}

fn create_temporary_file(path: &Path) -> Result<(PathBuf, File)> {
    let parent = path
        .parent()
        .context("document store path does not have a parent directory")?;
    let file_name = path
        .file_name()
        .context("document store path does not have a file name")?;
    for _ in 0..100 {
        let mut temporary_name = file_name.to_os_string();
        temporary_name.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let temporary_path = parent.join(temporary_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)
        {
            Ok(file) => return Ok((temporary_path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "could not create temporary document store file in {}",
                        parent.display()
                    )
                });
            }
        }
    }
    anyhow::bail!(
        "could not allocate a unique temporary document store file in {}",
        parent.display()
    )
}

fn excerpt(body: &str, query_terms: &[String]) -> String {
    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if body.chars().count() <= 220 {
        return body;
    }

    let lower_body = body.to_lowercase();
    let start = query_terms
        .iter()
        .filter_map(|term| lower_body.find(term))
        .min()
        .map_or(0, |position| position.saturating_sub(70));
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
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if end < excerpt.len() { "…" } else { "" };
    format!("{prefix}{}{suffix}", excerpt[..end].trim())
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

    fn test_documents() -> Vec<IndexedDocument> {
        [
            (
                "Rust Performance",
                "https://example.test/rust-performance",
                "Rust",
                "Rust performance search systems improve speed.",
            ),
            (
                "Tokio Concurrency",
                "https://example.test/tokio",
                "Rust",
                "Rust services use Tokio for concurrency.",
            ),
            (
                "Understanding BM25 Ranking",
                "https://example.test/bm25",
                "Search",
                "BM25 ranking improves search relevance.",
            ),
            (
                "Search API Design",
                "https://example.test/api",
                "Web",
                "Design a search API for useful results.",
            ),
        ]
        .into_iter()
        .map(|(title, url, category, body)| IndexedDocument {
            title: title.to_owned(),
            url: url.to_owned(),
            category: category.to_owned(),
            body: body.to_owned(),
        })
        .collect()
    }

    #[test]
    fn custom_index_supports_search_ranking_phrases_and_pagination() {
        let path = temporary_index_path();
        let engine = SearchEngine::open(path.clone()).expect("index should open");
        engine
            .index_documents(test_documents())
            .expect("documents should be indexed");
        let first_page = engine.search("search", 1, 2).expect("query should succeed");
        let second_page = engine.search("search", 2, 2).expect("query should succeed");
        let phrase = engine
            .search("\"BM25 ranking\"", 1, 10)
            .expect("phrase query should succeed");

        assert_eq!(
            engine.document_count().expect("count should be available"),
            4
        );
        assert_eq!(first_page.total_results, 3);
        assert!(first_page.has_more);
        assert_eq!(first_page.results.len(), 2);
        assert_eq!(second_page.results.len(), 1);
        assert_ne!(first_page.results[0].url, second_page.results[0].url);
        assert_eq!(phrase.total_results, 1);
        assert_eq!(phrase.results[0].title, "Understanding BM25 Ranking");
        drop(engine);

        let reopened = SearchEngine::open(path.clone()).expect("documents should reload");
        assert_eq!(
            reopened
                .document_count()
                .expect("count should be available"),
            4
        );
        fs::remove_dir_all(path).expect("temporary index should be removed");
    }

    #[test]
    fn custom_query_parser_supports_boolean_fielded_and_grouped_queries() {
        let path = temporary_index_path();
        let engine = SearchEngine::open(path.clone()).expect("index should open");
        engine
            .index_documents(test_documents())
            .expect("documents should be indexed");

        let title_search = engine
            .search("title:rust", 1, 10)
            .expect("field query should succeed");
        assert_eq!(title_search.total_results, 1);
        assert_eq!(title_search.results[0].title, "Rust Performance");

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
    fn query_supports_exclusions_and_site_scope() {
        let path = temporary_index_path();
        let engine = SearchEngine::open(path.clone()).expect("index should open");
        let mut documents = test_documents();
        documents[0].url = "https://docs.example.test/rust".to_owned();
        documents[1].url = "https://notexample.test/tokio".to_owned();
        engine
            .index_documents(documents)
            .expect("documents should be indexed");

        let excluded = engine
            .search("rust NOT tokio", 1, 10)
            .expect("exclusion query should succeed");
        assert_eq!(excluded.total_results, 1);
        assert_eq!(excluded.results[0].title, "Rust Performance");

        let scoped = engine
            .search("rust site:example.test", 1, 10)
            .expect("site query should succeed");
        assert_eq!(scoped.total_results, 1);
        assert_eq!(scoped.results[0].url, "https://docs.example.test/rust");

        let url_search = engine
            .search("url:rust", 1, 10)
            .expect("URL field query should succeed");
        assert_eq!(url_search.total_results, 1);
        assert_eq!(url_search.results[0].url, "https://docs.example.test/rust");

        let negated = engine
            .search("NOT rust", 1, 10)
            .expect("negated query should succeed");
        assert_eq!(negated.total_results, 2);

        assert!(matches!(
            engine.search("site:example.test:443 rust", 1, 10),
            Err(SearchError::InvalidQuery(_))
        ));
        drop(engine);
        fs::remove_dir_all(path).expect("temporary index should be removed");
    }

    #[test]
    fn rejects_empty_queries_and_invalid_page_sizes() {
        let path = temporary_index_path();
        let engine = SearchEngine::open(path.clone()).expect("index should open");
        engine
            .index_documents(test_documents())
            .expect("documents should be indexed");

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

    #[test]
    fn long_result_excerpts_center_on_a_query_match() {
        let body = format!(
            "{}needle {}",
            "opening text ".repeat(30),
            "closing text ".repeat(30)
        );
        let result = excerpt(&body, &["needle".to_owned()]);
        assert!(result.starts_with('…'));
        let needle_position = result.find("needle").expect("excerpt should contain match");
        assert!(needle_position > 30 && needle_position < 100);
        assert!(result.ends_with('…'));
    }

    #[test]
    fn replacing_a_document_keeps_one_current_result_per_url() {
        let path = temporary_index_path();
        let engine = SearchEngine::open(path.clone()).expect("index should open");
        let mut document = test_documents().remove(0);
        engine
            .index_documents(vec![document.clone()])
            .expect("initial document should be indexed");

        document.title = "Fresh Result".to_owned();
        document.body = "Fresh replacement text for the indexed document.".to_owned();
        engine
            .index_documents(vec![document])
            .expect("replacement document should be indexed");

        let response = engine
            .search("fresh", 1, 10)
            .expect("replacement query should succeed");
        assert_eq!(
            engine.document_count().expect("count should be available"),
            1
        );
        assert_eq!(response.total_results, 1);
        assert_eq!(response.results[0].title, "Fresh Result");
        drop(engine);
        fs::remove_dir_all(path).expect("temporary index should be removed");
    }

    #[test]
    fn failed_persistence_does_not_publish_an_index_update() {
        let path = temporary_index_path();
        let engine = SearchEngine::open(path.clone()).expect("index should open");
        let documents_path = path.join(DOCUMENTS_FILE);
        fs::remove_file(&documents_path).expect("empty document store should exist");
        fs::create_dir(&documents_path).expect("replacement target directory should be created");

        assert!(engine.index_documents(test_documents()).is_err());
        assert_eq!(
            engine.document_count().expect("count should be available"),
            0
        );
        assert_eq!(
            fs::read_dir(&path)
                .expect("index directory should be readable")
                .count(),
            1,
            "failed persistence should clean up its temporary file"
        );

        drop(engine);
        fs::remove_dir_all(path).expect("temporary index should be removed");
    }
}
