//! Knowledge base: operator-provided documents (Markdown, text), searchable by the model with
//! the `search_knowledge` tool. Loaded into memory at startup, read-only, ranked with BM25 —
//! no vector database, no embeddings API. These are files you ship with the agent, never chat
//! messages (agents don't store messages).
//!
//! ```yaml
//! agent:
//!   knowledge:
//!     path: knowledge            # folder, relative to the working directory
//!     include: ["**/*.md"]       # default: **/*.md, **/*.txt
//!     top_k: 4
//! ```

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;

use crate::{Tool, ToolContext, tool};

/// `knowledge:` config section. Off unless `path` is set.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct KnowledgeConfig {
    pub path: Option<PathBuf>,
    /// Glob patterns relative to `path` (`*`, `?`, `**`).
    pub include: Vec<String>,
    /// Passages returned per search.
    pub top_k: usize,
    /// Target passage size in characters.
    pub chunk_chars: usize,
    /// Larger files are skipped.
    pub max_file_bytes: u64,
}

impl Default for KnowledgeConfig {
    fn default() -> Self {
        Self {
            path: None,
            include: vec!["**/*.md".into(), "**/*.txt".into()],
            top_k: 4,
            chunk_chars: 1500,
            max_file_bytes: 2_000_000,
        }
    }
}

/// A passage of a document.
#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    /// Path relative to the knowledge folder.
    pub source: String,
    /// Nearest Markdown heading above the passage (empty if none).
    pub heading: String,
    pub text: String,
}

/// An in-memory, searchable set of passages.
pub struct Knowledge {
    chunks: Vec<Chunk>,
    index: Bm25,
}

impl Knowledge {
    /// Load the files under `cfg.path` matching `cfg.include`.
    pub fn load(cfg: &KnowledgeConfig) -> std::io::Result<Self> {
        let Some(root) = &cfg.path else {
            return Ok(Self::from_documents(Vec::new(), cfg.chunk_chars));
        };
        let mut files = Vec::new();
        walk(root, root, &mut files)?;
        files.sort();
        let mut docs = Vec::new();
        for (rel, path) in files {
            if !cfg.include.iter().any(|p| glob_match(p, &rel)) {
                continue;
            }
            if std::fs::metadata(&path)?.len() > cfg.max_file_bytes {
                tracing::warn!(file = %rel, "knowledge file too large; skipped");
                continue;
            }
            match std::fs::read_to_string(&path) {
                Ok(text) => docs.push((rel, text)),
                Err(e) => {
                    tracing::warn!(file = %rel, error = %e, "knowledge file unreadable; skipped")
                }
            }
        }
        let knowledge = Self::from_documents(docs, cfg.chunk_chars);
        tracing::info!(
            path = %root.display(),
            passages = knowledge.len(),
            "knowledge loaded"
        );
        Ok(knowledge)
    }

    /// Build from `(source, text)` pairs.
    pub fn from_documents(
        docs: impl IntoIterator<Item = (String, String)>,
        chunk_chars: usize,
    ) -> Self {
        let chunks: Vec<Chunk> = docs
            .into_iter()
            .flat_map(|(source, text)| chunk(&source, &text, chunk_chars.max(200)))
            .collect();
        let index = Bm25::new(
            chunks
                .iter()
                .map(|c| tokens(&format!("{} {} {}", c.source, c.heading, c.text)))
                .collect(),
        );
        Self { chunks, index }
    }

    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// The `k` best passages for `query`, best first (only passages sharing a term with it).
    pub fn search(&self, query: &str, k: usize) -> Vec<&Chunk> {
        self.index
            .top(&tokens(query), k)
            .into_iter()
            .map(|i| &self.chunks[i])
            .collect()
    }

    /// The `search_knowledge` tool.
    pub fn tool(self: Arc<Self>, top_k: usize) -> Arc<dyn Tool> {
        tool(
            "search_knowledge",
            "Search the knowledge base (documents provided by the operator) and return the most \
             relevant passages with their source. Use specific keywords; search again with other \
             words if the first results don't answer the question.",
            move |args: SearchArgs, _ctx: ToolContext| {
                let kb = Arc::clone(&self);
                async move {
                    let hits = kb.search(&args.query, top_k);
                    if hits.is_empty() {
                        return "No matching passages.".to_owned();
                    }
                    hits.iter()
                        .map(|c| {
                            let at = if c.heading.is_empty() {
                                c.source.clone()
                            } else {
                                format!("{} § {}", c.source, c.heading)
                            };
                            format!("[source: {at}]\n{}", c.text)
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n---\n\n")
                }
            },
        )
    }
}

#[derive(Deserialize, JsonSchema)]
struct SearchArgs {
    /// Keywords or a question.
    query: String,
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(root, &path, out)?;
        } else if kind.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            let rel = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.push((rel, path));
        }
    }
    Ok(())
}

/// Glob match on `/`-separated paths: `**` spans directories, `*` and `?` stay within one.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    fn segments(p: &[&str], s: &[&str]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some(&"**"), _) => segments(&p[1..], s) || (!s.is_empty() && segments(p, &s[1..])),
            (Some(pat), Some(seg)) => {
                segment(pat.as_bytes(), seg.as_bytes()) && segments(&p[1..], &s[1..])
            }
            _ => false,
        }
    }
    fn segment(p: &[u8], s: &[u8]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some(b'*'), _) => segment(&p[1..], s) || (!s.is_empty() && segment(p, &s[1..])),
            (Some(b'?'), Some(_)) => segment(&p[1..], &s[1..]),
            (Some(a), Some(b)) => a == b && segment(&p[1..], &s[1..]),
            _ => false,
        }
    }
    let p: Vec<&str> = pattern.split('/').collect();
    let s: Vec<&str> = path.split('/').collect();
    segments(&p, &s)
}

/// Split a document into passages: a new passage at every Markdown heading, and paragraphs
/// packed up to `max` characters.
fn chunk(source: &str, text: &str, max: usize) -> Vec<Chunk> {
    let markdown = source.ends_with(".md") || source.ends_with(".markdown");
    let mut out = Vec::new();
    let mut heading = String::new();
    let mut current = String::new();
    let flush = |current: &mut String, heading: &str, out: &mut Vec<Chunk>| {
        let text = current.trim();
        if !text.is_empty() {
            out.push(Chunk {
                source: source.to_owned(),
                heading: heading.to_owned(),
                text: text.to_owned(),
            });
        }
        current.clear();
    };
    for para in text.split("\n\n") {
        let mut para = para.trim();
        if markdown && let Some(h) = para.lines().next().filter(|l| l.starts_with('#')) {
            flush(&mut current, &heading, &mut out);
            heading = h.trim_start_matches('#').trim().to_owned();
            // The heading is shown with the passage; keep only what follows it.
            para = para[h.len()..].trim();
        }
        if para.is_empty() {
            continue;
        }
        for piece in split_long(para, max) {
            if !current.is_empty() && current.len() + piece.len() + 2 > max {
                flush(&mut current, &heading, &mut out);
            }
            if !current.is_empty() {
                current.push_str("\n\n");
            }
            current.push_str(piece);
        }
    }
    flush(&mut current, &heading, &mut out);
    out
}

/// Split `text` into pieces of at most ~`max` bytes at whitespace (char boundaries kept).
fn split_long(text: &str, max: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while rest.len() > max {
        let mut cut = max;
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        let cut = rest[..cut]
            .rfind(char::is_whitespace)
            .filter(|&i| i > 0)
            .unwrap_or(cut);
        pieces.push(rest[..cut].trim_end());
        rest = rest[cut..].trim_start();
    }
    if !rest.is_empty() {
        pieces.push(rest);
    }
    pieces
}

/// Lowercased alphanumeric words of 2+ characters.
fn tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 2)
        .map(str::to_lowercase)
        .collect()
}

/// Okapi BM25 over pre-tokenized documents.
struct Bm25 {
    docs: Vec<HashMap<String, u32>>,
    lengths: Vec<f64>,
    avg_len: f64,
    df: HashMap<String, usize>,
}

impl Bm25 {
    const K1: f64 = 1.2;
    const B: f64 = 0.75;

    fn new(docs: Vec<Vec<String>>) -> Self {
        let mut df: HashMap<String, usize> = HashMap::new();
        let mut tfs = Vec::with_capacity(docs.len());
        let mut lengths = Vec::with_capacity(docs.len());
        for doc in docs {
            let mut tf: HashMap<String, u32> = HashMap::new();
            lengths.push(doc.len() as f64);
            for t in doc {
                *tf.entry(t).or_default() += 1;
            }
            for t in tf.keys() {
                *df.entry(t.clone()).or_default() += 1;
            }
            tfs.push(tf);
        }
        let avg_len = if lengths.is_empty() {
            1.0
        } else {
            (lengths.iter().sum::<f64>() / lengths.len() as f64).max(1.0)
        };
        Self {
            docs: tfs,
            lengths,
            avg_len,
            df,
        }
    }

    fn top(&self, query: &[String], k: usize) -> Vec<usize> {
        let n = self.docs.len() as f64;
        let mut terms: Vec<&String> = query.iter().collect();
        terms.sort();
        terms.dedup();
        let mut scored: Vec<(usize, f64)> = self
            .docs
            .iter()
            .enumerate()
            .filter_map(|(i, tf)| {
                let mut score = 0.0;
                for t in &terms {
                    let Some(&f) = tf.get(*t) else { continue };
                    let df = self.df.get(*t).copied().unwrap_or_default() as f64;
                    let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                    let f = f64::from(f);
                    let norm =
                        Self::K1 * (1.0 - Self::B + Self::B * self.lengths[i] / self.avg_len);
                    score += idf * f * (Self::K1 + 1.0) / (f + norm);
                }
                (score > 0.0).then_some((i, score))
            })
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        scored.into_iter().take(k).map(|(i, _)| i).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn kb() -> Knowledge {
        Knowledge::from_documents(
            [
                (
                    "shipping.md".to_owned(),
                    "# Shipping\n\nWe ship with DHL.\n\n## Returns\n\nReturns are free within 30 \
                     days. Use the returns portal."
                        .to_owned(),
                ),
                (
                    "billing/invoices.md".to_owned(),
                    "# Invoices\n\nInvoices are sent by email on the 1st of each month.".to_owned(),
                ),
                (
                    "notes.txt".to_owned(),
                    "# not a heading in txt\n\nMisc notes.".to_owned(),
                ),
            ],
            1500,
        )
    }

    #[test]
    fn chunks_by_heading_and_ranks_with_bm25() {
        let kb = kb();
        assert_eq!(kb.len(), 4);
        let hits = kb.search("how do returns work?", 2);
        assert_eq!(hits[0].heading, "Returns");
        assert!(hits[0].text.contains("30 days"));
        assert_eq!(
            kb.search("invoice email", 1)[0].source,
            "billing/invoices.md"
        );
        assert!(kb.search("zebra", 3).is_empty());
        let txt = kb.search("misc", 1);
        assert_eq!(txt[0].heading, "", "headings only in Markdown");
    }

    #[test]
    fn long_paragraphs_are_split_on_whitespace() {
        let long = "word ".repeat(200) + "ünïcödé";
        let chunks = chunk("a.txt", &long, 200);
        assert!(chunks.len() > 4);
        assert!(chunks.iter().all(|c| c.text.len() <= 200));
        assert!(chunks.last().unwrap().text.ends_with("ünïcödé"));
    }

    #[test]
    fn globs() {
        assert!(glob_match("**/*.md", "a.md"));
        assert!(glob_match("**/*.md", "x/y/a.md"));
        assert!(!glob_match("*.md", "x/a.md"));
        assert!(glob_match("docs/?.txt", "docs/a.txt"));
        assert!(!glob_match("**/*.md", "a.mdx"));
    }

    #[tokio::test]
    async fn loads_a_folder_and_serves_the_tool() {
        let dir = std::env::temp_dir().join(format!("kb-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/faq.md"), "# FAQ\n\nThe office opens at 9.").unwrap();
        std::fs::write(dir.join("image.png"), [0u8, 159, 146, 150]).unwrap();
        let kb = Knowledge::load(&KnowledgeConfig {
            path: Some(dir.clone()),
            ..KnowledgeConfig::default()
        })
        .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(kb.len(), 1, "only included files");
        let tool = Arc::new(kb).tool(3);
        let out = tool
            .call(
                json!({"query": "when does the office open"}),
                &ToolContext::detached(),
            )
            .await;
        assert_eq!(
            out.text,
            "[source: sub/faq.md § FAQ]\nThe office opens at 9."
        );
        let none = tool
            .call(json!({"query": "parking"}), &ToolContext::detached())
            .await;
        assert_eq!(none.text, "No matching passages.");
    }
}
