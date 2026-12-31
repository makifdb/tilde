use async_trait::async_trait;
use ignore::WalkBuilder;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tilde_core::{Tool, ToolContext, ToolError, ToolOutput, ToolTier};
use tokio_util::sync::CancellationToken;

use crate::helpers::{display_relative, parse_args, read_bytes};

const MAX_FILES: usize = 2000;
const MAX_DOCS: usize = 50_000;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_LINE_CHARS: usize = 240;

#[derive(Debug, Deserialize)]
struct SearchArgs {
    query: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    refresh: bool,
}

#[derive(Default)]
pub struct SearchTool {
    cache: Mutex<Option<CachedIndex>>,
}

struct CachedIndex {
    root: PathBuf,
    index: Index,
}

struct Index {
    docs: Vec<Doc>,
    document_frequency: HashMap<String, usize>,
    average_length: f64,
}

struct Doc {
    path: String,
    line: usize,
    text: String,
    length: usize,
    terms: HashMap<String, usize>,
}

struct Hit {
    score: f64,
    path: String,
    line: usize,
    text: String,
}

#[async_trait]
impl Tool for SearchTool {
    fn name(&self) -> &str {
        "search"
    }

    fn description(&self) -> &str {
        "Search workspace source and text files with BM25 lexical ranking. Default-off retrieval aid."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &["Use search for conceptual or natural-language lookup when exact text matching is insufficient."]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "path": {
                    "type": "string",
                    "description": "Optional file or directory root; absolute paths outside the workspace are allowed, credential stores are denied"
                },
                "max_results": { "type": "integer", "minimum": 1, "maximum": 20 },
                "refresh": { "type": "boolean", "description": "Rebuild the in-memory index" }
            },
            "required": ["query"]
        })
    }

    fn lazy(&self) -> bool {
        true
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args: SearchArgs = parse_args(args)?;
        let query = args.query.trim();
        if query.is_empty() {
            return Err(ToolError::Message("query must not be empty".to_string()));
        }
        let root = match &args.path {
            Some(path) => ctx.resolve_read(path)?,
            None => ctx.cwd().to_path_buf(),
        };
        let max_results = args.max_results.unwrap_or(8).clamp(1, 20);
        let hits = {
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| ToolError::Message("search index lock poisoned".to_string()))?;
            let rebuild = args.refresh
                || cache
                    .as_ref()
                    .map(|cached| cached.root != root)
                    .unwrap_or(true);
            if rebuild {
                *cache = Some(CachedIndex {
                    root: root.clone(),
                    index: Index::build(ctx, &root),
                });
            }
            let index = cache
                .as_ref()
                .map(|cached| &cached.index)
                .expect("search cache initialized");
            index.search(query, max_results)
        };
        if hits.is_empty() {
            return Ok(ToolOutput::new(
                format!("no matches for {query:?}\n"),
                "search: 0 matches".to_string(),
            ));
        }
        let mut content = String::new();
        for hit in &hits {
            content.push_str(&format!("{}:{}: {}\n", hit.path, hit.line, hit.text));
        }
        Ok(ToolOutput::new(
            content,
            format!("search: {} matches", hits.len()),
        ))
    }
}

impl Index {
    fn build(ctx: &ToolContext, root: &Path) -> Self {
        let mut docs = Vec::new();
        if root.is_file() {
            index_file(ctx, root, &mut docs);
        } else {
            let mut walker = WalkBuilder::new(root);
            walker
                .hidden(true)
                .git_ignore(true)
                .git_global(true)
                .git_exclude(true);
            let mut files = 0usize;
            for entry in walker.build().flatten() {
                if files >= MAX_FILES || docs.len() >= MAX_DOCS {
                    break;
                }
                if !entry
                    .file_type()
                    .map(|kind| kind.is_file())
                    .unwrap_or(false)
                {
                    continue;
                }
                files += 1;
                index_file(ctx, entry.path(), &mut docs);
            }
        }

        let mut document_frequency: HashMap<String, usize> = HashMap::new();
        let mut total_length = 0usize;
        for doc in &docs {
            total_length += doc.length;
            for term in doc.terms.keys() {
                *document_frequency.entry(term.clone()).or_insert(0) += 1;
            }
        }
        let average_length = if docs.is_empty() {
            0.0
        } else {
            total_length as f64 / docs.len() as f64
        };
        Self {
            docs,
            document_frequency,
            average_length,
        }
    }

    fn search(&self, query: &str, limit: usize) -> Vec<Hit> {
        let query_terms = tokenize(query);
        if query_terms.is_empty() || self.docs.is_empty() {
            return Vec::new();
        }
        let mut unique = Vec::new();
        for term in query_terms {
            if !unique.contains(&term) {
                unique.push(term);
            }
        }
        let document_count = self.docs.len() as f64;
        let average_length = self.average_length.max(1.0);
        let mut hits: Vec<Hit> = self
            .docs
            .iter()
            .filter_map(|doc| {
                let mut score = 0.0;
                for term in &unique {
                    let Some(frequency) = doc.terms.get(term) else {
                        continue;
                    };
                    let df = *self.document_frequency.get(term).unwrap_or(&0) as f64;
                    let idf = (1.0 + (document_count - df + 0.5) / (df + 0.5)).ln();
                    let length_norm =
                        1.2 * (1.0 - 0.75 + 0.75 * doc.length as f64 / average_length);
                    let term_score =
                        idf * (*frequency as f64 * 2.2) / (*frequency as f64 + length_norm);
                    score += term_score;
                }
                (score > 0.0).then(|| Hit {
                    score,
                    path: doc.path.clone(),
                    line: doc.line,
                    text: doc.text.clone(),
                })
            })
            .collect();
        hits.sort_by(|left, right| {
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.path.cmp(&right.path))
                .then_with(|| left.line.cmp(&right.line))
        });
        hits.truncate(limit);
        hits
    }
}

fn index_file(ctx: &ToolContext, path: &Path, docs: &mut Vec<Doc>) {
    if docs.len() >= MAX_DOCS {
        return;
    }
    let Ok(metadata) = path.metadata() else {
        return;
    };
    if metadata.len() > MAX_FILE_BYTES {
        return;
    }
    let Ok(bytes) = read_bytes(path) else {
        return;
    };
    if bytes.contains(&0) {
        return;
    }
    let Ok(source) = std::str::from_utf8(&bytes) else {
        return;
    };
    let display = display_relative(ctx, path);
    for (index, raw) in source.lines().enumerate() {
        if docs.len() >= MAX_DOCS {
            break;
        }
        let text = raw.trim();
        if text.is_empty() {
            continue;
        }
        let text: String = text.chars().take(MAX_LINE_CHARS).collect();
        let terms = term_frequencies(&text);
        if terms.is_empty() {
            continue;
        }
        let length = terms.values().sum();
        docs.push(Doc {
            path: display.clone(),
            line: index + 1,
            text,
            length,
            terms,
        });
    }
}

fn term_frequencies(text: &str) -> HashMap<String, usize> {
    let mut frequencies = HashMap::new();
    for term in tokenize(text) {
        *frequencies.entry(term).or_insert(0) += 1;
    }
    frequencies
}

fn tokenize(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            let boundary = ch.is_uppercase()
                && current
                    .chars()
                    .last()
                    .map(|previous| previous.is_lowercase())
                    .unwrap_or(false);
            if boundary && !current.is_empty() {
                push_term(&mut terms, &mut current);
            }
            for lower in ch.to_lowercase() {
                current.push(lower);
            }
        } else {
            push_term(&mut terms, &mut current);
        }
    }
    push_term(&mut terms, &mut current);
    terms
}

fn push_term(terms: &mut Vec<String>, current: &mut String) {
    if current.chars().count() >= 2 {
        terms.push(std::mem::take(current));
    } else {
        current.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    async fn run(
        tool: &SearchTool,
        ctx: &ToolContext,
        args: Value,
    ) -> Result<ToolOutput, ToolError> {
        tool.execute(ctx, args, CancellationToken::new()).await
    }

    fn corpus() -> (tempfile::TempDir, ToolContext) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/alpha.rs"),
            "fn unique_alpha() {}\n// shared helper\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/beta.rs"),
            "fn beta() {}\n// shared helper\n",
        )
        .unwrap();
        fs::write(dir.path().join("notes.md"), "misc note\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        (dir, ctx)
    }

    #[tokio::test]
    async fn ranks_the_matching_symbol() {
        let (_dir, ctx) = corpus();
        let tool = SearchTool::default();
        let out = run(&tool, &ctx, json!({"query": "unique_alpha"}))
            .await
            .unwrap();
        assert!(out.content.contains("src/alpha.rs:1"), "{}", out.content);
        assert!(!out.content.contains("src/beta.rs:1"), "{}", out.content);
        assert_eq!(out.summary, "search: 1 matches");
    }

    #[tokio::test]
    async fn shared_terms_return_multiple_files() {
        let (_dir, ctx) = corpus();
        let tool = SearchTool::default();
        let out = run(&tool, &ctx, json!({"query": "shared helper"}))
            .await
            .unwrap();
        assert!(out.content.contains("src/alpha.rs"), "{}", out.content);
        assert!(out.content.contains("src/beta.rs"), "{}", out.content);
    }

    #[tokio::test]
    async fn no_match_is_not_an_error() {
        let (_dir, ctx) = corpus();
        let tool = SearchTool::default();
        let out = run(&tool, &ctx, json!({"query": "absent_term"}))
            .await
            .unwrap();
        assert!(!out.is_error);
        assert!(out.content.contains("no matches"), "{}", out.content);
    }

    #[tokio::test]
    async fn rejects_empty_query() {
        let (_dir, ctx) = corpus();
        let tool = SearchTool::default();
        let error = run(&tool, &ctx, json!({"query": "  "})).await.unwrap_err();
        assert!(error.to_string().contains("query"));
    }

    #[test]
    fn tokenizer_splits_camel_case_and_snake_case() {
        assert_eq!(
            tokenize("readFile sync_state"),
            ["read", "file", "sync", "state"]
        );
    }
}
