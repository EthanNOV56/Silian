//! Generic domain knowledge base service, hot-reloading read-only Markdown rules loader,
//! namespace-scoped write sanitizers, L4 lightweight recall, Admin JSON helpers, and
//! 4 built-in L0 `kb_*` tools (`Phase 1A` · `v24`).
//!
//! Hard invariants:
//! - 100% persona-neutral and path-neutral.
//! - Zero `unsafe`, zero panics/unwraps, zero byte slicing or unchecked indexing.
//! - Read-only `rules.md` files are strictly confined within `rules_dir` (canonicalized symlink check)
//!   and bounded to `MAX_KB_RULES_FILE_BYTES`.
//! - L0 write tools (`kb_upsert`, `kb_delete`) are strictly Fail-Closed: only verified Owner
//!   private chats may write, and sanitizers run before any SQLite transaction.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use silian_kernel::{
    SideEffectClass, Tool, ToolAuditMeta, ToolContext, ToolFact, ToolOutcomeStatus, ToolOutput,
    ToolRegistry, ToolSpec,
};
use silian_memory::extract_terms;
use silian_protocol::{
    AdminKbNotesQuery, Error, KbNoteDto, KbSearchHit, KbUpsertReq, KnowledgeConfig,
    MAX_KB_RULES_FILE_BYTES, MAX_KB_SUMMARY_CHARS, MAX_KB_TAGS, MAX_KB_TITLE_CHARS, derive_kb_slug,
    validate_kb_namespace,
};
use silian_store_sqlite::{KbStoreError, Store};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::File,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};

const KB_SEARCH_DEFAULT_LIMIT: usize = 6;
const KB_SEARCH_MAX_TOOL_LIMIT: usize = 20;
const KB_SEARCH_MAX_SERVICE_LIMIT: usize = 200;
const KB_SNIPPET_MAX_CHARS: usize = 220;
const KB_L4_BODY_FALLBACK_CHARS: usize = 160;
const KB_L4_MIN_REMAINING_CHARS: usize = 16;

fn now_wall_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn file_mtime_ns(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    raw.trim().chars().take(max_chars).collect()
}

fn truncate_chars_with_ellipsis(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn collapse_whitespace(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn make_single_line_snippet(raw: &str, max_chars: usize) -> String {
    let compact = collapse_whitespace(raw);
    truncate_chars_with_ellipsis(&compact, max_chars)
}

fn make_note_snippet(summary: &str, body: &str, max_chars: usize) -> String {
    let preferred = summary.trim();
    if !preferred.is_empty() {
        make_single_line_snippet(preferred, max_chars)
    } else {
        make_single_line_snippet(body, max_chars)
    }
}

// ---------- 1. Read-Only Markdown Rules Loader ----------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KbRuleSection {
    pub heading: String,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedRulesDoc {
    pub namespace: String,
    pub mtime_ns: u128,
    pub byte_len: u64,
    pub loaded_at_ms: i64,
    pub raw_markdown: String,
    pub digest: String,
    pub sections: Vec<KbRuleSection>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KbRulesNamespaceStatus {
    pub namespace: String,
    pub rules_exists: bool,
    pub rules_bytes: u64,
    pub loaded_at_ms: i64,
    pub digest_chars: usize,
    pub digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn parse_markdown_sections(markdown: &str) -> Vec<KbRuleSection> {
    let mut sections: Vec<KbRuleSection> = Vec::new();
    let mut current_heading: Option<String> = None;
    let mut current_lines: Vec<&str> = Vec::new();

    for line in markdown.lines() {
        let trimmed_start = line.trim_start();
        if let Some(rest) = trimmed_start.strip_prefix("## ") {
            let heading = rest.trim();
            if !heading.is_empty() {
                let body = current_lines.join("\n").trim().to_owned();
                if let Some(prev_heading) = current_heading.take() {
                    sections.push(KbRuleSection {
                        heading: prev_heading,
                        body,
                    });
                } else if !body.is_empty() {
                    sections.push(KbRuleSection {
                        heading: "intro".to_owned(),
                        body,
                    });
                }
                current_lines.clear();
                current_heading = Some(heading.to_owned());
                continue;
            }
        }
        current_lines.push(line);
    }

    let tail_body = current_lines.join("\n").trim().to_owned();
    if let Some(heading) = current_heading {
        sections.push(KbRuleSection {
            heading,
            body: tail_body,
        });
    } else if !tail_body.is_empty() {
        sections.push(KbRuleSection {
            heading: "intro".to_owned(),
            body: tail_body,
        });
    }

    sections
}

fn extract_digest(raw_markdown: &str, sections: &[KbRuleSection], max_chars: usize) -> String {
    if let Some(sec) = sections
        .iter()
        .find(|s| s.heading.trim().eq_ignore_ascii_case("digest") && !s.body.trim().is_empty())
    {
        return truncate_chars(&sec.body, max_chars);
    }
    truncate_chars(raw_markdown, max_chars)
}

pub struct KbRulesLoader {
    rules_dir: PathBuf,
    l4_rules_max_chars: usize,
    cache: RwLock<HashMap<String, CachedRulesDoc>>,
}

impl KbRulesLoader {
    pub fn new(rules_dir: PathBuf, l4_rules_max_chars: usize) -> Self {
        Self {
            rules_dir,
            l4_rules_max_chars,
            cache: RwLock::new(HashMap::new()),
        }
    }

    pub fn rules_dir(&self) -> &Path {
        &self.rules_dir
    }

    fn evict(&self, namespace: &str) {
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(namespace);
    }

    /// Load `<rules_dir>/<namespace>/rules.md` with `(mtime_ns, byte_len)` cache validation,
    /// strict symlink escape protection, and bounded UTF-8 read.
    pub fn load_namespace(&self, namespace: &str) -> Result<Option<CachedRulesDoc>, String> {
        let ns = validate_kb_namespace(namespace)?;
        if !self.rules_dir.exists() {
            self.evict(&ns);
            return Ok(None);
        }
        let canon_root = std::fs::canonicalize(&self.rules_dir)
            .map_err(|e| format!("failed to canonicalize rules_dir: {e}"))?;

        let ns_dir = self.rules_dir.join(&ns);
        match std::fs::symlink_metadata(&ns_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    let canon_ns = std::fs::canonicalize(&ns_dir)
                        .map_err(|_| "rules path escapes rules_dir".to_owned())?;
                    if !canon_ns.starts_with(&canon_root) {
                        self.evict(&ns);
                        return Err("rules path escapes rules_dir".into());
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.evict(&ns);
                return Ok(None);
            }
            Err(e) => return Err(format!("failed to inspect rules namespace directory: {e}")),
        }

        let file_path = ns_dir.join("rules.md");
        let sym_meta = match std::fs::symlink_metadata(&file_path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.evict(&ns);
                return Ok(None);
            }
            Err(e) => return Err(format!("failed to inspect rules file: {e}")),
        };

        let canon_file = match std::fs::canonicalize(&file_path) {
            Ok(p) => p,
            Err(_) => {
                self.evict(&ns);
                if sym_meta.file_type().is_symlink() {
                    return Err("rules path escapes rules_dir".into());
                }
                return Ok(None);
            }
        };
        if !canon_file.starts_with(&canon_root) {
            self.evict(&ns);
            return Err("rules path escapes rules_dir".into());
        }

        let meta = std::fs::metadata(&canon_file)
            .map_err(|e| format!("failed to read rules file metadata: {e}"))?;
        if !meta.is_file() {
            self.evict(&ns);
            return Err("rules path is not a regular file".into());
        }

        let mtime_ns = file_mtime_ns(&meta);
        let byte_len = meta.len();

        {
            let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.get(&ns)
                && cached.mtime_ns == mtime_ns
                && cached.byte_len == byte_len
            {
                return Ok(Some(cached.clone()));
            }
        }

        if byte_len > MAX_KB_RULES_FILE_BYTES as u64 {
            self.evict(&ns);
            return Err(format!(
                "rules file exceeds maximum {MAX_KB_RULES_FILE_BYTES} bytes"
            ));
        }

        let file =
            File::open(&canon_file).map_err(|e| format!("failed to open rules file: {e}"))?;
        let max_plus_one = u64::try_from(MAX_KB_RULES_FILE_BYTES.saturating_add(1))
            .unwrap_or(MAX_KB_RULES_FILE_BYTES as u64);
        let mut buf = Vec::new();
        file.take(max_plus_one)
            .read_to_end(&mut buf)
            .map_err(|e| format!("failed to read rules file: {e}"))?;
        if buf.len() > MAX_KB_RULES_FILE_BYTES {
            self.evict(&ns);
            return Err(format!(
                "rules file exceeds maximum {MAX_KB_RULES_FILE_BYTES} bytes"
            ));
        }

        let raw_markdown =
            String::from_utf8(buf).map_err(|_| "rules file must be valid UTF-8".to_owned())?;
        let sections = parse_markdown_sections(&raw_markdown);
        let digest = extract_digest(&raw_markdown, &sections, self.l4_rules_max_chars);
        let loaded_at_ms = now_wall_ms();

        let doc = CachedRulesDoc {
            namespace: ns.clone(),
            mtime_ns,
            byte_len,
            loaded_at_ms,
            raw_markdown,
            digest,
            sections,
        };

        {
            let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
            guard.insert(ns, doc.clone());
        }

        Ok(Some(doc))
    }

    fn discover_namespace_dirs(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(&self.rules_dir) else {
            return Vec::new();
        };
        let mut names = BTreeSet::new();
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            let Ok(ns) = validate_kb_namespace(name_str) else {
                continue;
            };
            let candidate = entry.path().join("rules.md");
            if std::fs::symlink_metadata(&candidate).is_ok() {
                names.insert(ns);
            }
        }
        names.into_iter().collect()
    }

    fn status_for_namespace(&self, ns: &str) -> KbRulesNamespaceStatus {
        match self.load_namespace(ns) {
            Ok(Some(doc)) => KbRulesNamespaceStatus {
                namespace: doc.namespace,
                rules_exists: true,
                rules_bytes: doc.byte_len,
                loaded_at_ms: doc.loaded_at_ms,
                digest_chars: doc.digest.chars().count(),
                digest: doc.digest,
                error: None,
            },
            Ok(None) => KbRulesNamespaceStatus {
                namespace: ns.to_owned(),
                rules_exists: false,
                rules_bytes: 0,
                loaded_at_ms: 0,
                digest_chars: 0,
                digest: String::new(),
                error: None,
            },
            Err(err) => KbRulesNamespaceStatus {
                namespace: ns.to_owned(),
                rules_exists: false,
                rules_bytes: 0,
                loaded_at_ms: 0,
                digest_chars: 0,
                digest: String::new(),
                error: Some(err),
            },
        }
    }

    /// Clear all cached rules documents and reload every discovered `<namespace>/rules.md`.
    pub fn reload_all(&self) -> Vec<KbRulesNamespaceStatus> {
        {
            let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
            guard.clear();
        }
        let namespaces = self.discover_namespace_dirs();
        namespaces
            .iter()
            .map(|ns| self.status_for_namespace(ns))
            .collect()
    }

    /// Discover valid namespace subdirectories in `rules_dir` and hot-reload any modified files.
    pub fn list_rule_statuses(&self) -> Vec<KbRulesNamespaceStatus> {
        let namespaces = self.discover_namespace_dirs();
        namespaces
            .iter()
            .map(|ns| self.status_for_namespace(ns))
            .collect()
    }

    /// Search sections of `<rules_dir>/<namespace>/rules.md` by `extract_terms` coverage
    /// (title match weighted 2.0x vs body 1.0x).
    pub fn search_rules(
        &self,
        namespace: &str,
        query: Option<&str>,
        limit: usize,
    ) -> Result<Vec<KbSearchHit>, String> {
        let ns = validate_kb_namespace(namespace)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(doc) = self.load_namespace(&ns)? else {
            return Ok(Vec::new());
        };
        let q_clean = query.map(str::trim).filter(|s| !s.is_empty());

        let mut hits: Vec<KbSearchHit> = Vec::new();
        let Some(q) = q_clean else {
            for (idx, sec) in doc.sections.iter().enumerate() {
                let base_score = if sec.heading.trim().eq_ignore_ascii_case("digest") {
                    1.20
                } else {
                    (1.0 - (idx as f64) * 0.01).max(0.1)
                };
                hits.push(KbSearchHit {
                    kind: "rule".to_owned(),
                    namespace: ns.clone(),
                    ref_id: format!("rules.md#{}", sec.heading),
                    slug: derive_kb_slug(&sec.heading),
                    title: sec.heading.clone(),
                    snippet: make_single_line_snippet(&sec.body, KB_SNIPPET_MAX_CHARS),
                    tags: Vec::new(),
                    confidence: None,
                    score: base_score,
                    updated_at: doc.loaded_at_ms,
                });
            }
            hits.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| a.ref_id.cmp(&b.ref_id))
            });
            hits.truncate(limit);
            return Ok(hits);
        };

        let q_terms = extract_terms(q);
        let q_lower = q.to_lowercase();

        for sec in &doc.sections {
            let mut score = 0.0f64;
            if !q_terms.is_empty() {
                let title_terms = extract_terms(&sec.heading);
                let body_terms = extract_terms(&sec.body);
                let title_hits = q_terms
                    .iter()
                    .filter(|term| title_terms.contains(*term))
                    .count();
                let body_hits = q_terms
                    .iter()
                    .filter(|term| body_terms.contains(*term))
                    .count();
                if title_hits > 0 || body_hits > 0 {
                    let denom = q_terms.len() as f64;
                    score = (2.0 * (title_hits as f64) + (body_hits as f64)) / denom;
                }
            }
            if score <= 0.0 {
                if sec.heading.to_lowercase().contains(&q_lower) {
                    score = 1.0;
                } else if sec.body.to_lowercase().contains(&q_lower) {
                    score = 0.5;
                }
            }
            if score > 0.0 {
                hits.push(KbSearchHit {
                    kind: "rule".to_owned(),
                    namespace: ns.clone(),
                    ref_id: format!("rules.md#{}", sec.heading),
                    slug: derive_kb_slug(&sec.heading),
                    title: sec.heading.clone(),
                    snippet: make_single_line_snippet(&sec.body, KB_SNIPPET_MAX_CHARS),
                    tags: Vec::new(),
                    confidence: None,
                    score,
                    updated_at: doc.loaded_at_ms,
                });
            }
        }

        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.ref_id.cmp(&b.ref_id))
        });
        hits.truncate(limit);
        Ok(hits)
    }
}

// ---------- 2. Knowledge Sanitizers & Registry ----------

pub trait KbSanitizer: Send + Sync {
    fn check(&self, req: &KbUpsertReq, cfg: &KnowledgeConfig) -> Result<(), String>;
}

fn is_ascii_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn matches_ascii_ci_at(chars: &[char], start: usize, pattern: &[char]) -> bool {
    if start.saturating_add(pattern.len()) > chars.len() {
        return false;
    }
    for (offset, expected) in pattern.iter().enumerate() {
        let Some(actual) = chars.get(start.saturating_add(offset)) else {
            return false;
        };
        if !actual.eq_ignore_ascii_case(expected) {
            return false;
        }
    }
    true
}

fn contains_boundary_ci(chars: &[char], pattern: &[char]) -> bool {
    if pattern.is_empty() || chars.len() < pattern.len() {
        return false;
    }
    for idx in 0..=chars.len().saturating_sub(pattern.len()) {
        if idx > 0
            && let Some(prev) = chars.get(idx.saturating_sub(1))
            && prev.is_ascii_alphanumeric()
        {
            continue;
        }
        if matches_ascii_ci_at(chars, idx, pattern) {
            return true;
        }
    }
    false
}

fn contains_kv_secret_pattern(chars: &[char], key: &[char]) -> bool {
    if key.is_empty() || chars.len() <= key.len() {
        return false;
    }
    for idx in 0..=chars.len().saturating_sub(key.len()) {
        if !matches_ascii_ci_at(chars, idx, key) {
            continue;
        }
        let mut cursor = idx.saturating_add(key.len());
        while let Some(&ch) = chars.get(cursor) {
            if ch == ' ' || ch == '\t' {
                cursor = cursor.saturating_add(1);
            } else {
                break;
            }
        }
        if matches!(chars.get(cursor), Some('=' | ':' | '：')) {
            return true;
        }
    }
    false
}

fn contains_secret_marker(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    for literal in [
        "ghp_",
        "glpat-",
        "xoxb-",
        "api_key=",
        "api_key:",
        "password=",
        "password:",
        "secret=",
        "secret:",
        "token=",
        "token:",
    ] {
        if lower.contains(literal) {
            return true;
        }
    }
    let chars: Vec<char> = text.chars().collect();
    if contains_boundary_ci(&chars, &['s', 'k', '-'])
        || contains_boundary_ci(&chars, &['b', 'e', 'a', 'r', 'e', 'r', ' '])
    {
        return true;
    }
    const SECRET_KEYS: &[&[char]] = &[
        &['a', 'p', 'i', '_', 'k', 'e', 'y'],
        &['p', 'a', 's', 's', 'w', 'o', 'r', 'd'],
        &['s', 'e', 'c', 'r', 'e', 't'],
        &['t', 'o', 'k', 'e', 'n'],
    ];
    for &key in SECRET_KEYS {
        if contains_kv_secret_pattern(&chars, key) {
            return true;
        }
    }
    false
}

fn is_email_local_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-')
}

fn is_email_domain_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '-')
}

fn contains_email(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    for (at_idx, &ch) in chars.iter().enumerate() {
        if ch != '@' || at_idx == 0 {
            continue;
        }
        let mut left = at_idx;
        while left > 0 {
            let prev_idx = left.saturating_sub(1);
            if chars.get(prev_idx).is_some_and(|c| is_email_local_char(*c)) {
                left = prev_idx;
            } else {
                break;
            }
        }
        let Some(local) = chars.get(left..at_idx) else {
            continue;
        };
        if local.is_empty() || local.first() == Some(&'.') || local.last() == Some(&'.') {
            continue;
        }

        let mut right = at_idx.saturating_add(1);
        while chars.get(right).is_some_and(|c| is_email_domain_char(*c)) {
            right = right.saturating_add(1);
        }
        let Some(domain) = chars.get(at_idx.saturating_add(1)..right) else {
            continue;
        };
        if domain.len() < 3 || !domain.contains(&'.') {
            continue;
        }
        let labels: Vec<&[char]> = domain.split(|c| *c == '.').collect();
        if labels.len() < 2 {
            continue;
        }
        let all_labels_valid = labels
            .iter()
            .all(|lbl| !lbl.is_empty() && lbl.first() != Some(&'-') && lbl.last() != Some(&'-'));
        let tld_valid = labels
            .last()
            .is_some_and(|tld| tld.len() >= 2 && tld.iter().all(|c| c.is_ascii_alphabetic()));
        if all_labels_valid && tld_valid {
            return true;
        }
    }
    false
}

fn contains_cn_mobile(text: &str) -> bool {
    let mut run: Vec<char> = Vec::new();
    let check_run = |digits: &[char]| -> bool {
        digits.len() == 11
            && digits.first() == Some(&'1')
            && digits.get(1).is_some_and(|d| ('3'..='9').contains(d))
    };

    for ch in text.chars() {
        if ch.is_ascii_digit() {
            run.push(ch);
        } else {
            if check_run(&run) {
                return true;
            }
            run.clear();
        }
    }
    check_run(&run)
}

fn check_global_field(label: &str, text: &str) -> Result<(), String> {
    if contains_secret_marker(text) {
        return Err(format!("{label} contains suspected secret or credential"));
    }
    if contains_email(text) {
        return Err(format!("{label} contains suspected email address PII"));
    }
    if contains_cn_mobile(text) {
        return Err(format!("{label} contains suspected phone number PII"));
    }
    Ok(())
}

pub struct GlobalKbSanitizer;

impl KbSanitizer for GlobalKbSanitizer {
    fn check(&self, req: &KbUpsertReq, cfg: &KnowledgeConfig) -> Result<(), String> {
        let title = req.title.trim();
        if title.is_empty() {
            return Err("title cannot be empty".into());
        }
        if title.chars().count() > MAX_KB_TITLE_CHARS {
            return Err(format!(
                "title exceeds maximum {MAX_KB_TITLE_CHARS} characters"
            ));
        }

        let body = req.body.trim();
        if body.is_empty() {
            return Err("body cannot be empty".into());
        }
        if body.chars().count() > cfg.max_note_body_chars {
            return Err(format!(
                "body exceeds maximum {} characters",
                cfg.max_note_body_chars
            ));
        }

        if req.summary.trim().chars().count() > MAX_KB_SUMMARY_CHARS {
            return Err(format!(
                "summary exceeds maximum {MAX_KB_SUMMARY_CHARS} characters"
            ));
        }
        if req.tags.len() > MAX_KB_TAGS {
            return Err(format!("tags exceed maximum {MAX_KB_TAGS} items"));
        }

        check_global_field("title", title)?;
        check_global_field("summary", &req.summary)?;
        check_global_field("body", body)?;
        for tag in &req.tags {
            check_global_field("tag", tag)?;
        }
        Ok(())
    }
}

fn parse_signed_number_at(chars: &[char], idx: usize) -> Option<usize> {
    let mut cursor = idx;
    if matches!(chars.get(cursor), Some('+' | '-')) {
        cursor = cursor.saturating_add(1);
    }
    let digits_start = cursor;
    while chars.get(cursor).is_some_and(|c| c.is_ascii_digit()) {
        cursor = cursor.saturating_add(1);
    }
    if cursor == digits_start {
        return None;
    }
    if chars.get(cursor) == Some(&'.')
        && chars
            .get(cursor.saturating_add(1))
            .is_some_and(|c| c.is_ascii_digit())
    {
        cursor = cursor.saturating_add(1);
        while chars.get(cursor).is_some_and(|c| c.is_ascii_digit()) {
            cursor = cursor.saturating_add(1);
        }
    }
    Some(cursor)
}

fn skip_hws(chars: &[char], mut cursor: usize) -> usize {
    while matches!(chars.get(cursor), Some(' ' | '\t')) {
        cursor = cursor.saturating_add(1);
    }
    cursor
}

fn contains_comma_coord_triple(chars: &[char]) -> bool {
    for idx in 0..chars.len() {
        if idx > 0
            && let Some(prev) = chars.get(idx.saturating_sub(1))
            && (prev.is_ascii_alphanumeric() || *prev == '.')
        {
            continue;
        }
        let Some(p1) = parse_signed_number_at(chars, idx) else {
            continue;
        };
        let mut cursor = skip_hws(chars, p1);
        if !matches!(chars.get(cursor), Some(',' | '，')) {
            continue;
        }
        cursor = skip_hws(chars, cursor.saturating_add(1));
        let Some(p2) = parse_signed_number_at(chars, cursor) else {
            continue;
        };
        cursor = skip_hws(chars, p2);
        if !matches!(chars.get(cursor), Some(',' | '，')) {
            continue;
        }
        cursor = skip_hws(chars, cursor.saturating_add(1));
        let Some(p3) = parse_signed_number_at(chars, cursor) else {
            continue;
        };
        if chars
            .get(p3)
            .is_some_and(|next| next.is_ascii_alphanumeric() || *next == '.')
        {
            continue;
        }
        return true;
    }
    false
}

fn contains_xyz_whitespace_triple(chars: &[char]) -> bool {
    const PREFIXES: &[&[char]] = &[
        &['x', '/', 'y', '/', 'z'],
        &['x', ' ', 'y', ' ', 'z'],
        &['x', 'y', 'z'],
        &['坐', '标'],
    ];

    for idx in 0..chars.len() {
        for &prefix in PREFIXES {
            if !matches_ascii_ci_at(chars, idx, prefix) {
                continue;
            }
            let starts_ascii = prefix.first().is_some_and(|c| c.is_ascii_alphabetic());
            if starts_ascii
                && idx > 0
                && chars
                    .get(idx.saturating_sub(1))
                    .is_some_and(|c| is_ascii_word_char(*c))
            {
                continue;
            }
            let mut cursor = idx.saturating_add(prefix.len());
            while matches!(
                chars.get(cursor),
                Some(' ' | '\t' | ':' | '：' | '=' | '(' | '（')
            ) {
                cursor = cursor.saturating_add(1);
            }
            let Some(p1) = parse_signed_number_at(chars, cursor) else {
                continue;
            };
            let s1 = skip_hws(chars, p1);
            if s1 == p1 {
                continue;
            }
            let Some(p2) = parse_signed_number_at(chars, s1) else {
                continue;
            };
            let s2 = skip_hws(chars, p2);
            if s2 == p2 {
                continue;
            }
            if let Some(p3) = parse_signed_number_at(chars, s2)
                && !chars
                    .get(p3)
                    .is_some_and(|next| next.is_ascii_alphanumeric() || *next == '.')
            {
                return true;
            }
        }
    }
    false
}

fn contains_axis_assignment(chars: &[char]) -> bool {
    for (idx, &ch) in chars.iter().enumerate() {
        if !matches!(ch, 'x' | 'X' | 'y' | 'Y' | 'z' | 'Z') {
            continue;
        }
        if idx > 0
            && chars
                .get(idx.saturating_sub(1))
                .is_some_and(|prev| is_ascii_word_char(*prev))
        {
            continue;
        }
        let cursor = skip_hws(chars, idx.saturating_add(1));
        if !matches!(chars.get(cursor), Some('=' | ':' | '：')) {
            continue;
        }
        let val_start = skip_hws(chars, cursor.saturating_add(1));
        if parse_signed_number_at(chars, val_start).is_some() {
            return true;
        }
    }
    false
}

fn contains_slot_token(chars: &[char]) -> bool {
    const SLOT_ASCII: &[char] = &['s', 'l', 'o', 't'];
    for idx in 0..chars.len() {
        if matches_ascii_ci_at(chars, idx, SLOT_ASCII) {
            if idx > 0
                && chars
                    .get(idx.saturating_sub(1))
                    .is_some_and(|prev| is_ascii_word_char(*prev))
            {
                continue;
            }
            let cursor = skip_hws(chars, idx.saturating_add(SLOT_ASCII.len()));
            if matches!(chars.get(cursor), Some(':' | '=' | '：')) {
                return true;
            }
        }
        if chars.get(idx) == Some(&'槽') && chars.get(idx.saturating_add(1)) == Some(&'位') {
            let mut cursor = idx.saturating_add(2);
            while matches!(chars.get(cursor), Some(' ' | '\t' | ':' | '：' | '=' | '#')) {
                cursor = cursor.saturating_add(1);
            }
            if chars.get(cursor).is_some_and(|c| c.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

fn contains_internal_enum_token(chars: &[char]) -> bool {
    for idx in 0..chars.len() {
        if chars.get(idx) != Some(&'E') || chars.get(idx.saturating_add(1)) != Some(&'_') {
            continue;
        }
        if idx > 0
            && chars
                .get(idx.saturating_sub(1))
                .is_some_and(|prev| is_ascii_word_char(*prev))
        {
            continue;
        }
        if chars
            .get(idx.saturating_add(2))
            .is_some_and(|c| c.is_ascii_uppercase())
        {
            return true;
        }
    }
    false
}

fn check_minecraft_field(label: &str, text: &str) -> Result<(), String> {
    if text.to_ascii_lowercase().contains("minecraft:") {
        return Err(format!("{label} must not contain raw minecraft: IDs"));
    }
    let chars: Vec<char> = text.chars().collect();
    if contains_comma_coord_triple(&chars) || contains_xyz_whitespace_triple(&chars) {
        return Err(format!("{label} must not contain coordinate triples"));
    }
    if contains_axis_assignment(&chars) {
        return Err(format!(
            "{label} must not contain x=/y=/z= or x:/y:/z: coordinate values"
        ));
    }
    if contains_slot_token(&chars) {
        return Err(format!(
            "{label} must not contain raw inventory slot indices"
        ));
    }
    if contains_internal_enum_token(&chars) {
        return Err(format!("{label} must not contain internal E_* enum tokens"));
    }
    Ok(())
}

pub struct MinecraftKbSanitizer;

impl KbSanitizer for MinecraftKbSanitizer {
    fn check(&self, req: &KbUpsertReq, _cfg: &KnowledgeConfig) -> Result<(), String> {
        check_minecraft_field("title", &req.title)?;
        check_minecraft_field("summary", &req.summary)?;
        check_minecraft_field("body", &req.body)?;
        for tag in &req.tags {
            check_minecraft_field("tag", tag)?;
        }
        Ok(())
    }
}

pub struct KbSanitizerRegistry {
    global: RwLock<Vec<Arc<dyn KbSanitizer>>>,
    per_namespace: RwLock<HashMap<String, Vec<Arc<dyn KbSanitizer>>>>,
}

impl Default for KbSanitizerRegistry {
    fn default() -> Self {
        Self::with_defaults()
    }
}

impl KbSanitizerRegistry {
    pub fn new() -> Self {
        Self {
            global: RwLock::new(Vec::new()),
            per_namespace: RwLock::new(HashMap::new()),
        }
    }

    pub fn with_defaults() -> Self {
        let reg = Self::new();
        reg.register_global(Arc::new(GlobalKbSanitizer));
        reg.register("minecraft", Arc::new(MinecraftKbSanitizer));
        reg
    }

    pub fn register_global(&self, sanitizer: Arc<dyn KbSanitizer>) {
        let mut guard = self.global.write().unwrap_or_else(|e| e.into_inner());
        guard.push(sanitizer);
    }

    pub fn register(&self, namespace: &str, sanitizer: Arc<dyn KbSanitizer>) {
        let key = namespace.trim().to_ascii_lowercase();
        let mut guard = self
            .per_namespace
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.entry(key).or_default().push(sanitizer);
    }

    pub fn validate(&self, req: &KbUpsertReq, cfg: &KnowledgeConfig) -> Result<(), String> {
        let globals: Vec<Arc<dyn KbSanitizer>> = {
            let guard = self.global.read().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        for sanitizer in &globals {
            sanitizer.check(req, cfg)?;
        }

        let ns_key = req.namespace.trim().to_ascii_lowercase();
        let scoped: Vec<Arc<dyn KbSanitizer>> = {
            let guard = self.per_namespace.read().unwrap_or_else(|e| e.into_inner());
            guard.get(&ns_key).cloned().unwrap_or_default()
        };
        for sanitizer in &scoped {
            sanitizer.check(req, cfg)?;
        }
        Ok(())
    }
}

// ---------- 3. KnowledgeService ----------

pub struct KnowledgeService {
    store: Arc<Store>,
    rules: Arc<KbRulesLoader>,
    sanitizers: Arc<KbSanitizerRegistry>,
    config: KnowledgeConfig,
}

impl KnowledgeService {
    pub fn new(store: Arc<Store>, data_dir: &Path, config: KnowledgeConfig) -> Self {
        let rules_dir = config
            .rules_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("knowledge"));
        let rules = Arc::new(KbRulesLoader::new(rules_dir, config.l4_rules_max_chars));
        let sanitizers = Arc::new(KbSanitizerRegistry::with_defaults());
        Self {
            store,
            rules,
            sanitizers,
            config,
        }
    }

    pub fn config(&self) -> &KnowledgeConfig {
        &self.config
    }

    pub fn rules_loader(&self) -> &Arc<KbRulesLoader> {
        &self.rules
    }

    pub fn sanitizers(&self) -> &Arc<KbSanitizerRegistry> {
        &self.sanitizers
    }

    /// Hybrid search merging read-only `rules.md` sections (when `tag` is absent)
    /// and SQLite `kb_notes` hits, sorted descending by score (NaN-safe).
    pub fn search(
        &self,
        namespace: &str,
        query: Option<&str>,
        tag: Option<&str>,
        limit: usize,
    ) -> Result<Vec<KbSearchHit>, String> {
        let ns = validate_kb_namespace(namespace)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let lim = limit.min(KB_SEARCH_MAX_SERVICE_LIMIT);
        let tag_clean = tag.map(str::trim).filter(|s| !s.is_empty());

        let mut hits: Vec<KbSearchHit> = Vec::new();
        if tag_clean.is_none() {
            let rule_hits = self.rules.search_rules(&ns, query, lim)?;
            hits.extend(rule_hits);
        }

        let note_hits = self
            .store
            .kb_search_notes(Some(&ns), query, tag_clean, false, lim)
            .map_err(|e| format!("knowledge note search failed: {e:?}"))?;
        for (note, score) in note_hits {
            hits.push(KbSearchHit {
                kind: "note".to_owned(),
                namespace: note.namespace,
                ref_id: note.note_id,
                slug: note.slug,
                title: note.title,
                snippet: make_note_snippet(&note.summary, &note.body, KB_SNIPPET_MAX_CHARS),
                tags: note.tags,
                confidence: Some(note.confidence),
                score,
                updated_at: note.updated_at,
            });
        }

        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.ref_id.cmp(&b.ref_id))
        });
        hits.truncate(lim);
        Ok(hits)
    }

    /// Read either the full `rules.md` markdown (when `slug_or_id` is `"rules"` or `"rules.md"`)
    /// or an active SQLite knowledge note by `slug` or `note_id`.
    pub fn read(
        &self,
        namespace: &str,
        slug_or_id: &str,
    ) -> Result<(Option<KbNoteDto>, Option<String>), String> {
        let ns = validate_kb_namespace(namespace)?;
        let key = slug_or_id.trim();
        if key.is_empty() {
            return Err("slug_or_id cannot be empty".into());
        }
        if key.eq_ignore_ascii_case("rules") || key.eq_ignore_ascii_case("rules.md") {
            let doc = self.rules.load_namespace(&ns)?;
            return Ok((None, doc.map(|d| d.raw_markdown)));
        }
        let note = self
            .store
            .kb_get_note(&ns, key)
            .map_err(|e| format!("knowledge note read failed: {e:?}"))?;
        Ok((note, None))
    }

    /// Validate namespace & run global + namespace sanitizers BEFORE touching SQLite,
    /// then upsert the note with configured quota and revision retention bounds.
    pub fn upsert(
        &self,
        req: &KbUpsertReq,
        source: &str,
        updated_by: &str,
        now_ms: i64,
    ) -> Result<KbNoteDto, KbStoreError> {
        let _ns = validate_kb_namespace(&req.namespace).map_err(KbStoreError::InvalidArgs)?;
        self.sanitizers
            .validate(req, &self.config)
            .map_err(KbStoreError::InvalidArgs)?;
        self.store.kb_upsert_note(
            req,
            source,
            updated_by,
            self.config.max_notes_per_namespace,
            self.config.max_revisions_per_note,
            now_ms,
        )
    }

    /// Soft-delete an active note by optional `namespace` and `slug_or_id`.
    pub fn delete(
        &self,
        namespace: Option<&str>,
        slug_or_id: &str,
        updated_by: &str,
        now_ms: i64,
    ) -> Result<bool, Error> {
        if let Some(ns) = namespace {
            validate_kb_namespace(ns).map_err(|_| Error::Invalid)?;
        }
        self.store
            .kb_delete_note(namespace, slug_or_id, updated_by, now_ms)
    }

    /// Roll back an active note to `target_version`, creating a monotonic new version.
    pub fn rollback(
        &self,
        note_id: &str,
        target_version: i64,
        updated_by: &str,
        now_ms: i64,
    ) -> Result<KbNoteDto, KbStoreError> {
        self.store.kb_rollback_note(
            note_id,
            target_version,
            updated_by,
            self.config.max_revisions_per_note,
            now_ms,
        )
    }

    /// Lightweight L4 context recall for active plugin/domain namespaces.
    /// Strictly bounded by `l4_rules_max_chars`, `l4_recall_max_notes`, and
    /// `l4_recall_max_total_chars`; updates `use_count`/`last_used_at` for injected notes.
    pub fn recall_for_l4(
        &self,
        namespaces: &[String],
        presented_preview: &str,
        now_ms: i64,
    ) -> (Vec<String>, Vec<String>) {
        if !self.config.enabled {
            return (Vec::new(), Vec::new());
        }

        let mut seen_ns = BTreeSet::new();
        let mut ordered_ns = Vec::new();
        for raw in namespaces {
            if let Ok(ns) = validate_kb_namespace(raw)
                && seen_ns.insert(ns.clone())
            {
                ordered_ns.push(ns);
            }
        }
        if ordered_ns.is_empty() {
            return (Vec::new(), Vec::new());
        }

        let mut rule_digests: Vec<String> = Vec::new();
        let mut recalled_notes: Vec<String> = Vec::new();
        let mut used_note_ids: Vec<String> = Vec::new();
        let mut seen_note_ids: BTreeSet<String> = BTreeSet::new();
        let mut used_note_chars: usize = 0;

        let max_notes = self.config.l4_recall_max_notes;
        let max_total_chars = self.config.l4_recall_max_total_chars;
        let preview = presented_preview.trim();

        for ns in &ordered_ns {
            if let Ok(Some(doc)) = self.rules.load_namespace(ns) {
                let raw_digest = doc.digest.trim();
                if !raw_digest.is_empty() {
                    let formatted = format!("[{ns}] {raw_digest}");
                    let bounded = truncate_chars(&formatted, self.config.l4_rules_max_chars);
                    if !bounded.is_empty() {
                        rule_digests.push(bounded);
                    }
                }
            }

            if recalled_notes.len() >= max_notes || used_note_chars >= max_total_chars {
                continue;
            }
            let remaining_slots = max_notes.saturating_sub(recalled_notes.len());
            let mut candidates = if !preview.is_empty() {
                self.store
                    .kb_search_notes(Some(ns), Some(preview), None, false, remaining_slots)
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            if candidates.is_empty() {
                candidates = self
                    .store
                    .kb_search_notes(Some(ns), None, None, false, remaining_slots)
                    .unwrap_or_default();
            }

            for (note, _score) in candidates {
                if recalled_notes.len() >= max_notes || used_note_chars >= max_total_chars {
                    break;
                }
                if !seen_note_ids.insert(note.note_id.clone()) {
                    continue;
                }
                let summary_or_snippet =
                    make_note_snippet(&note.summary, &note.body, KB_L4_BODY_FALLBACK_CHARS);
                let raw_entry = format!("{} — {}", note.title.trim(), summary_or_snippet);
                let remaining_chars = max_total_chars.saturating_sub(used_note_chars);
                let entry = if raw_entry.chars().count() <= remaining_chars {
                    raw_entry
                } else if remaining_chars < KB_L4_MIN_REMAINING_CHARS {
                    break;
                } else {
                    truncate_chars_with_ellipsis(&raw_entry, remaining_chars)
                };
                used_note_chars = used_note_chars.saturating_add(entry.chars().count());
                recalled_notes.push(entry);
                used_note_ids.push(note.note_id);
            }
        }

        if !used_note_ids.is_empty() {
            let _ = self.store.kb_touch_notes_used(&used_note_ids, now_ms);
        }

        (rule_digests, recalled_notes)
    }

    // ---------- Admin JSON Helpers (matched to KnowledgeView.vue & spec §1.6) ----------

    pub fn admin_list_namespaces(&self) -> Result<Value, Error> {
        let rule_statuses = self.rules.list_rule_statuses();
        let note_counts = self.store.kb_list_namespace_counts()?;

        let mut by_ns: BTreeMap<String, (usize, Option<KbRulesNamespaceStatus>)> = BTreeMap::new();
        for (ns, cnt) in note_counts {
            by_ns.insert(ns, (cnt, None));
        }
        for st in rule_statuses {
            let entry = by_ns.entry(st.namespace.clone()).or_insert((0, None));
            entry.1 = Some(st);
        }

        let namespaces: Vec<Value> = by_ns
            .into_iter()
            .map(|(ns, (active_notes, status_opt))| match status_opt {
                Some(st) => json!({
                    "namespace": ns,
                    "active_notes": active_notes,
                    "rules_exists": st.rules_exists,
                    "rules_bytes": st.rules_bytes,
                    "loaded_at_ms": st.loaded_at_ms,
                    "digest_chars": st.digest_chars,
                    "digest": st.digest,
                    "error": st.error,
                }),
                None => json!({
                    "namespace": ns,
                    "active_notes": active_notes,
                    "rules_exists": false,
                    "rules_bytes": 0,
                    "loaded_at_ms": 0,
                    "digest_chars": 0,
                    "digest": "",
                    "error": Value::Null,
                }),
            })
            .collect();

        Ok(json!({
            "enabled": self.config.enabled,
            "rules_dir": self.rules.rules_dir().display().to_string(),
            "namespaces": namespaces,
        }))
    }

    pub fn admin_list_notes(&self, query: &AdminKbNotesQuery) -> Result<Value, Error> {
        let ns_opt = match query
            .namespace
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(ns) => Some(validate_kb_namespace(ns).map_err(|_| Error::Invalid)?),
            None => None,
        };
        let q_opt = query
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let tag_opt = query
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let limit = query.limit.unwrap_or(50).clamp(1, 200);

        let notes: Vec<KbNoteDto> = if q_opt.is_some() {
            self.store
                .kb_search_notes(ns_opt.as_deref(), q_opt, tag_opt, true, limit)?
                .into_iter()
                .map(|(note, _)| note)
                .collect()
        } else {
            self.store
                .kb_list_notes(ns_opt.as_deref(), tag_opt, limit)?
        };
        Ok(json!({ "notes": notes }))
    }

    pub fn admin_upsert_note(&self, req: &KbUpsertReq, now_ms: i64) -> Result<Value, Error> {
        let note = self
            .upsert(req, "admin", "admin", now_ms)
            .map_err(Error::from)?;
        Ok(json!({ "note": note }))
    }

    pub fn admin_delete_note(&self, note_id: &str, now_ms: i64) -> Result<Value, Error> {
        let deleted = self.delete(None, note_id, "admin", now_ms)?;
        if !deleted {
            return Err(Error::Missing);
        }
        Ok(json!({ "deleted": true }))
    }

    pub fn admin_list_revisions(&self, note_id: &str) -> Result<Value, Error> {
        let key = note_id.trim();
        if key.is_empty() {
            return Err(Error::Invalid);
        }
        let revisions = self.store.kb_list_revisions(key)?;
        Ok(json!({
            "note_id": key,
            "revisions": revisions,
        }))
    }

    pub fn admin_rollback_note(
        &self,
        note_id: &str,
        version: i64,
        now_ms: i64,
    ) -> Result<Value, Error> {
        let note = self
            .rollback(note_id, version, "admin", now_ms)
            .map_err(Error::from)?;
        Ok(json!({ "note": note }))
    }

    pub fn admin_reload_rules(&self) -> Value {
        let statuses = self.rules.reload_all();
        json!({
            "reloaded": statuses.len(),
            "namespaces": statuses,
        })
    }
}

// ---------- 4. Built-in L0 `kb_*` Tools ----------

fn kb_tool_err(status: ToolOutcomeStatus, reason: &str, detail: &str) -> ToolOutput {
    ToolOutput {
        status,
        content: json!({ "ok": false, "error": reason, "detail": detail }).to_string(),
        disclosable_facts: Vec::new(),
        availability_update: None,
        audit: ToolAuditMeta {
            provider: Some("knowledge".to_owned()),
            reason: Some(reason.to_owned()),
            ..ToolAuditMeta::default()
        },
    }
}

fn kb_tool_ok(payload: Value, facts: Vec<ToolFact>, result_count: u32) -> ToolOutput {
    ToolOutput {
        status: ToolOutcomeStatus::Ok,
        content: payload.to_string(),
        disclosable_facts: facts,
        availability_update: None,
        audit: ToolAuditMeta {
            provider: Some("knowledge".to_owned()),
            attempts: 1,
            result_count,
            ..ToolAuditMeta::default()
        },
    }
}

fn is_owner_private_ctx(store: &Store, ctx: &ToolContext<'_>) -> bool {
    ctx.audience_kind == "private" && store.is_owner_actor_public(ctx.actor).unwrap_or(false)
}

struct KbSearchTool {
    kb: Arc<KnowledgeService>,
}

impl Tool for KbSearchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "kb_search".into(),
            description:
                "Search read-only domain rules and experience notes within a knowledge namespace."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "namespace": {
                        "type": "string",
                        "description": "Knowledge domain namespace (^[a-z][a-z0-9_-]{1,31}$)"
                    },
                    "query": {
                        "type": "string",
                        "description": "Optional search keywords"
                    },
                    "tag": {
                        "type": "string",
                        "description": "Optional tag filter for experience notes"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 20,
                        "description": "Maximum results to return (default 6)"
                    }
                },
                "required": ["namespace"],
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ReadOnlyLocal,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: None,
        }
    }

    fn is_available(&self, _ctx: &ToolContext<'_>) -> bool {
        self.kb.config().enabled
    }

    fn execute(&self, _ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        if !self.kb.config().enabled {
            return kb_tool_err(
                ToolOutcomeStatus::Disabled,
                "knowledge_disabled",
                "通用知识库功能未启用",
            );
        }
        let Some(namespace) = arguments
            .get("namespace")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return kb_tool_err(
                ToolOutcomeStatus::InvalidArgs,
                "missing_namespace",
                "缺少有效的 namespace 参数",
            );
        };
        let query = arguments
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let tag = arguments
            .get("tag")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let limit = arguments
            .get("limit")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(KB_SEARCH_DEFAULT_LIMIT)
            .clamp(1, KB_SEARCH_MAX_TOOL_LIMIT);

        match self.kb.search(namespace, query, tag, limit) {
            Ok(hits) if hits.is_empty() => ToolOutput {
                status: ToolOutcomeStatus::Empty,
                content: json!({
                    "ok": true,
                    "namespace": namespace,
                    "hits": [],
                })
                .to_string(),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: ToolAuditMeta {
                    provider: Some("knowledge".to_owned()),
                    attempts: 1,
                    result_count: 0,
                    ..ToolAuditMeta::default()
                },
            },
            Ok(hits) => {
                let count = u32::try_from(hits.len()).unwrap_or(u32::MAX);
                let facts: Vec<ToolFact> = hits
                    .iter()
                    .enumerate()
                    .map(|(idx, hit)| ToolFact {
                        id: format!("kb{}", idx.saturating_add(1)),
                        text: format!(
                            "[{} {}] {} — {}",
                            hit.kind, hit.slug, hit.title, hit.snippet
                        ),
                        url: None,
                        label: Some(hit.namespace.clone()),
                    })
                    .collect();
                kb_tool_ok(
                    json!({
                        "ok": true,
                        "namespace": namespace,
                        "hits": hits,
                    }),
                    facts,
                    count,
                )
            }
            Err(err) => kb_tool_err(ToolOutcomeStatus::InvalidArgs, "invalid_search", &err),
        }
    }
}

struct KbReadTool {
    kb: Arc<KnowledgeService>,
}

impl Tool for KbReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "kb_read".into(),
            description: "Read the full body of a knowledge note by slug/note_id, or pass 'rules' to read the namespace's read-only rules.md.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "namespace": {
                        "type": "string",
                        "description": "Knowledge domain namespace (^[a-z][a-z0-9_-]{1,31}$)"
                    },
                    "slug_or_id": {
                        "type": "string",
                        "description": "Note slug, note_id, or 'rules' for full rules.md"
                    }
                },
                "required": ["namespace", "slug_or_id"],
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ReadOnlyLocal,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: None,
        }
    }

    fn is_available(&self, _ctx: &ToolContext<'_>) -> bool {
        self.kb.config().enabled
    }

    fn execute(&self, _ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        if !self.kb.config().enabled {
            return kb_tool_err(
                ToolOutcomeStatus::Disabled,
                "knowledge_disabled",
                "通用知识库功能未启用",
            );
        }
        let Some(namespace) = arguments
            .get("namespace")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return kb_tool_err(
                ToolOutcomeStatus::InvalidArgs,
                "missing_namespace",
                "缺少有效的 namespace 参数",
            );
        };
        let Some(slug_or_id) = arguments
            .get("slug_or_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return kb_tool_err(
                ToolOutcomeStatus::InvalidArgs,
                "missing_slug_or_id",
                "缺少有效的 slug_or_id 参数",
            );
        };

        match self.kb.read(namespace, slug_or_id) {
            Ok((Some(note), _)) => {
                let fact = ToolFact {
                    id: "kb1".into(),
                    text: format!(
                        "[{}/{} v{}] {}: {}",
                        note.namespace,
                        note.slug,
                        note.version,
                        note.title,
                        truncate_chars_with_ellipsis(&note.body, 400)
                    ),
                    url: None,
                    label: Some(note.namespace.clone()),
                };
                kb_tool_ok(
                    json!({
                        "ok": true,
                        "kind": "note",
                        "note": note,
                    }),
                    vec![fact],
                    1,
                )
            }
            Ok((None, Some(markdown))) => {
                let fact = ToolFact {
                    id: "kb1".into(),
                    text: format!(
                        "[{namespace}/rules.md] {}",
                        truncate_chars_with_ellipsis(&markdown, 400)
                    ),
                    url: None,
                    label: Some(namespace.to_owned()),
                };
                kb_tool_ok(
                    json!({
                        "ok": true,
                        "kind": "rules",
                        "namespace": namespace,
                        "rules_markdown": markdown,
                    }),
                    vec![fact],
                    1,
                )
            }
            Ok((None, None)) => kb_tool_err(
                ToolOutcomeStatus::NotFound,
                "not_found",
                "未找到指定知识笔记或规则文件",
            ),
            Err(err) => kb_tool_err(ToolOutcomeStatus::InvalidArgs, "invalid_read", &err),
        }
    }
}

struct KbUpsertTool {
    kb: Arc<KnowledgeService>,
    store: Arc<Store>,
}

impl Tool for KbUpsertTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "kb_upsert".into(),
            description: "Create or update an experience note in a knowledge namespace (Owner private chat only; subject to domain sanitizers).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "namespace": {
                        "type": "string",
                        "description": "Knowledge domain namespace (^[a-z][a-z0-9_-]{1,31}$)"
                    },
                    "slug": {
                        "type": "string",
                        "description": "Optional stable slug (^[a-z0-9][a-z0-9_-]{0,63}$)"
                    },
                    "title": {
                        "type": "string",
                        "description": "Concise note title (max 120 chars)"
                    },
                    "summary": {
                        "type": "string",
                        "description": "Optional short summary for L4 recall (max 300 chars)"
                    },
                    "body": {
                        "type": "string",
                        "description": "Note body text (no secrets, PII, or prohibited domain tokens)"
                    },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of tags"
                    },
                    "confidence": {
                        "type": "string",
                        "enum": ["tentative", "verified", "deprecated"],
                        "description": "Confidence level of this experience note"
                    },
                    "change_reason": {
                        "type": "string",
                        "description": "Optional short explanation for this revision"
                    },
                    "pinned": {
                        "type": "boolean",
                        "description": "Optional pin flag for higher L4 recall priority"
                    }
                },
                "required": ["namespace", "title", "body"],
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ExternalWrite,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: None,
        }
    }

    fn is_available(&self, ctx: &ToolContext<'_>) -> bool {
        self.kb.config().enabled && is_owner_private_ctx(&self.store, ctx)
    }

    fn execute(&self, ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        if !self.kb.config().enabled {
            return kb_tool_err(
                ToolOutcomeStatus::Disabled,
                "knowledge_disabled",
                "通用知识库功能未启用",
            );
        }
        // Fail-Closed write gate: strictly Owner private chat only; ZERO DB write otherwise.
        if !is_owner_private_ctx(&self.store, ctx) {
            return kb_tool_err(
                ToolOutcomeStatus::Forbidden,
                "owner_private_only",
                "仅允许在主人私聊中写入知识库笔记",
            );
        }

        let req: KbUpsertReq = match serde_json::from_value(arguments.clone()) {
            Ok(parsed) => parsed,
            Err(err) => {
                return kb_tool_err(
                    ToolOutcomeStatus::InvalidArgs,
                    "invalid_upsert_args",
                    &format!("参数解析失败: {err}"),
                );
            }
        };

        match self.kb.upsert(&req, "self", ctx.actor, ctx.now_ms) {
            Ok(note) => {
                let fact = ToolFact {
                    id: "kb1".into(),
                    text: format!(
                        "已保存知识笔记 {}/{} (v{})：{}",
                        note.namespace, note.slug, note.version, note.title
                    ),
                    url: None,
                    label: Some(note.namespace.clone()),
                };
                kb_tool_ok(json!({ "ok": true, "note": note }), vec![fact], 1)
            }
            Err(KbStoreError::QuotaExceeded) => kb_tool_err(
                ToolOutcomeStatus::InvalidArgs,
                "namespace_quota_exceeded",
                "该命名空间活跃笔记数量已达上限",
            ),
            Err(KbStoreError::InvalidArgs(msg)) => {
                kb_tool_err(ToolOutcomeStatus::InvalidArgs, "invalid_args", &msg)
            }
            Err(KbStoreError::NotFound) => {
                kb_tool_err(ToolOutcomeStatus::NotFound, "not_found", "目标笔记不存在")
            }
            Err(KbStoreError::Unavailable(msg)) => {
                kb_tool_err(ToolOutcomeStatus::ExecutionError, "store_unavailable", &msg)
            }
        }
    }
}

struct KbDeleteTool {
    kb: Arc<KnowledgeService>,
    store: Arc<Store>,
}

impl Tool for KbDeleteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "kb_delete".into(),
            description: "Soft-delete an experience note from a knowledge namespace (Owner private chat only; preserves revision history).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "namespace": {
                        "type": "string",
                        "description": "Knowledge domain namespace (^[a-z][a-z0-9_-]{1,31}$)"
                    },
                    "slug_or_id": {
                        "type": "string",
                        "description": "Note slug or note_id to soft-delete"
                    },
                    "reason": {
                        "type": "string",
                        "description": "Optional deletion reason"
                    }
                },
                "required": ["namespace", "slug_or_id"],
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ExternalWrite,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: None,
        }
    }

    fn is_available(&self, ctx: &ToolContext<'_>) -> bool {
        self.kb.config().enabled && is_owner_private_ctx(&self.store, ctx)
    }

    fn execute(&self, ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        if !self.kb.config().enabled {
            return kb_tool_err(
                ToolOutcomeStatus::Disabled,
                "knowledge_disabled",
                "通用知识库功能未启用",
            );
        }
        // Fail-Closed write gate: strictly Owner private chat only; ZERO DB write otherwise.
        if !is_owner_private_ctx(&self.store, ctx) {
            return kb_tool_err(
                ToolOutcomeStatus::Forbidden,
                "owner_private_only",
                "仅允许在主人私聊中删除知识库笔记",
            );
        }

        let Some(namespace_raw) = arguments
            .get("namespace")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return kb_tool_err(
                ToolOutcomeStatus::InvalidArgs,
                "missing_namespace",
                "缺少有效的 namespace 参数",
            );
        };
        let namespace = match validate_kb_namespace(namespace_raw) {
            Ok(ns) => ns,
            Err(err) => {
                return kb_tool_err(ToolOutcomeStatus::InvalidArgs, "invalid_namespace", &err);
            }
        };
        let Some(slug_or_id) = arguments
            .get("slug_or_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return kb_tool_err(
                ToolOutcomeStatus::InvalidArgs,
                "missing_slug_or_id",
                "缺少有效的 slug_or_id 参数",
            );
        };

        match self
            .kb
            .delete(Some(&namespace), slug_or_id, ctx.actor, ctx.now_ms)
        {
            Ok(true) => {
                let fact = ToolFact {
                    id: "kb1".into(),
                    text: format!("已软删除知识笔记 {namespace}/{slug_or_id}。"),
                    url: None,
                    label: Some(namespace.clone()),
                };
                kb_tool_ok(
                    json!({
                        "ok": true,
                        "deleted": true,
                        "namespace": namespace,
                        "slug_or_id": slug_or_id,
                    }),
                    vec![fact],
                    1,
                )
            }
            Ok(false) => kb_tool_err(
                ToolOutcomeStatus::NotFound,
                "not_found",
                "未找到待删除的知识笔记",
            ),
            Err(Error::Invalid) => kb_tool_err(
                ToolOutcomeStatus::InvalidArgs,
                "invalid_args",
                "删除参数无效",
            ),
            Err(_) => kb_tool_err(
                ToolOutcomeStatus::ExecutionError,
                "store_unavailable",
                "删除知识笔记失败",
            ),
        }
    }
}

/// Register the 4 built-in L0 knowledge base tools (`kb_search`, `kb_read`, `kb_upsert`, `kb_delete`).
pub fn register_kb_tools(reg: &mut ToolRegistry, kb: Arc<KnowledgeService>, store: Arc<Store>) {
    reg.register(Arc::new(KbSearchTool { kb: kb.clone() }));
    reg.register(Arc::new(KbReadTool { kb: kb.clone() }));
    reg.register(Arc::new(KbUpsertTool {
        kb: kb.clone(),
        store: store.clone(),
    }));
    reg.register(Arc::new(KbDeleteTool { kb, store }));
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]
mod tests {
    use super::*;
    use silian_kernel::{Calendar, ToolCallProposal, Window};
    use silian_protocol::{ChatBatchingConfig, KbConfidence, Route, ToolConfig};
    use std::sync::atomic::{AtomicU64, Ordering};

    const T0: i64 = 1_764_600_000_000;
    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct DummyCal;
    impl Calendar for DummyCal {
        fn availability(&self, _window: &Window) -> Result<bool, Error> {
            Ok(true)
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("silian-rt-kb-{label}-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn base_upsert(ns: &str, title: &str, body: &str) -> KbUpsertReq {
        KbUpsertReq {
            namespace: ns.to_owned(),
            slug: None,
            title: title.to_owned(),
            summary: String::new(),
            body: body.to_owned(),
            tags: Vec::new(),
            confidence: KbConfidence::Tentative,
            change_reason: String::new(),
            pinned: None,
        }
    }

    #[test]
    fn rules_loader_hot_reload_digest_search_and_escape_protection() {
        let root = temp_dir("rules");
        let rules_dir = root.join("knowledge");
        let mc_dir = rules_dir.join("minecraft");
        std::fs::create_dir_all(&mc_dir).unwrap();
        let rules_file = mc_dir.join("rules.md");

        std::fs::write(
            &rules_file,
            "# MC Rules\nIntro guidance.\n\n## Digest\nAlways carry torches and food before mining.\n\n## Mining Safety\nNever dig straight down into lava.\n",
        )
        .unwrap();

        let loader = KbRulesLoader::new(rules_dir.clone(), 120);
        let doc1 = loader.load_namespace("minecraft").unwrap().unwrap();
        assert_eq!(doc1.digest, "Always carry torches and food before mining.");
        assert_eq!(doc1.sections.len(), 3);

        // Cache hit on unchanged metadata preserves loaded_at_ms.
        let doc1_cached = loader.load_namespace("minecraft").unwrap().unwrap();
        assert_eq!(doc1_cached.loaded_at_ms, doc1.loaded_at_ms);

        // Update file (different byte_len) -> hot reload returns new digest immediately.
        std::fs::write(
            &rules_file,
            "# MC Rules v2\n\n## Digest\nCraft stone tools first and bring extra torches for caves.\n\n## Smelting\nUse coal or charcoal to smelt raw iron into ingots.\n",
        )
        .unwrap();
        let doc2 = loader.load_namespace("minecraft").unwrap().unwrap();
        assert!(doc2.digest.contains("Craft stone tools first"));

        // Search rules prioritizes heading match (2x weight) over body match.
        let hits = loader
            .search_rules("minecraft", Some("smelting"), 5)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].kind, "rule");
        assert_eq!(hits[0].ref_id, "rules.md#Smelting");

        // Invalid namespaces rejected.
        assert!(loader.load_namespace("../etc").is_err());
        assert!(loader.load_namespace("*").is_err());
        assert!(loader.load_namespace("Minecraft").is_err());

        // Missing namespace gracefully returns Ok(None).
        assert!(loader.load_namespace("general").unwrap().is_none());

        // Oversize rules file rejected.
        let big_dir = rules_dir.join("oversize");
        std::fs::create_dir_all(&big_dir).unwrap();
        let big_payload = "a".repeat(MAX_KB_RULES_FILE_BYTES + 16);
        std::fs::write(big_dir.join("rules.md"), big_payload).unwrap();
        assert!(loader.load_namespace("oversize").is_err());

        // Symlink escape protection on Unix.
        #[cfg(unix)]
        {
            let outside = root.join("secret.md");
            std::fs::write(&outside, "## Digest\nOUTSIDE SECRET").unwrap();
            let esc_dir = rules_dir.join("escaped");
            std::fs::create_dir_all(&esc_dir).unwrap();
            std::os::unix::fs::symlink(&outside, esc_dir.join("rules.md")).unwrap();
            let err = loader.load_namespace("escaped").unwrap_err();
            assert!(err.contains("escapes rules_dir"), "{err}");
        }

        // Multibyte CJK truncation never panics and obeys char budget.
        let cjk_dir = rules_dir.join("lore");
        std::fs::create_dir_all(&cjk_dir).unwrap();
        std::fs::write(cjk_dir.join("rules.md"), "江湖规则要点".repeat(60)).unwrap();
        let cjk_doc = loader.load_namespace("lore").unwrap().unwrap();
        assert!(cjk_doc.digest.chars().count() <= 120);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sanitizers_reject_secrets_pii_and_minecraft_prohibited_tokens() {
        let reg = KbSanitizerRegistry::with_defaults();
        let cfg = KnowledgeConfig::default();

        // Valid notes pass.
        assert!(
            reg.validate(
                &base_upsert("general", "手冲咖啡笔记", "中浅烘焙适合九十二度水温。"),
                &cfg
            )
            .is_ok()
        );
        assert!(
            reg.validate(
                &base_upsert(
                    "general",
                    "Task list note",
                    "Use task-list and max=5 retries with timestamp 1764600000000."
                ),
                &cfg
            )
            .is_ok()
        );
        assert!(
            reg.validate(
                &base_upsert(
                    "minecraft",
                    "下矿火把准备",
                    "下矿前带够煤炭、木头和食物，避免矿洞刷怪。"
                ),
                &cfg
            )
            .is_ok()
        );

        // Global sanitizer rejections: secrets, emails, mainland phone numbers.
        for bad_body in [
            "key is sk-proj-123456789",
            "github token ghp_abcdef123456",
            "gitlab glpat-xyz987",
            "slack xoxb-112233",
            "Authorization: Bearer topsecret",
            "api_key=abc123",
            "password: mypass",
            "secret=xyz",
            "token: 998877",
            "联系 demo@example.com 获取详情",
            "手机号 13812345678 不要外泄",
        ] {
            assert!(
                reg.validate(&base_upsert("general", "测试", bad_body), &cfg)
                    .is_err(),
                "expected global sanitizer to reject: {bad_body}"
            );
        }

        // Minecraft sanitizer rejections.
        for bad_mc in [
            "基地位于 (12, 64, -8) 附近",
            "矿洞位置 12, 64, -8",
            "坐标 10 64 -5 处有铁矿",
            "走到 x=12 附近",
            "高度 y: -8 容易挖到钻石",
            "z=-20 有岩浆",
            "火把放在 slot:3 顺手",
            "快捷栏 slot=0 放剑",
            "把镐放进槽位5",
            "采集 minecraft:iron_ore 熔炼",
            "遇到 E_NO_STAND 先后退一步",
        ] {
            assert!(
                reg.validate(&base_upsert("minecraft", "MC笔记", bad_mc), &cfg)
                    .is_err(),
                "expected minecraft sanitizer to reject: {bad_mc}"
            );
        }
    }

    #[test]
    fn knowledge_service_l4_recall_admin_and_tool_write_gates() {
        let dir = temp_dir("service");
        let store = Arc::new(Store::open(&dir).unwrap());
        let route = Route {
            instance: "qq-demo".into(),
            self_id: "9000".into(),
        };
        store
            .configure_onebot_route_with_access(
                route.clone(),
                &["1001".into()],
                true,
                &["1001".into(), "1002".into()],
                &["2001".into()],
                false,
                0,
                ChatBatchingConfig::default(),
            )
            .unwrap();
        let owner_actor = route.actor_id("1001").0;
        let other_actor = route.actor_id("1002").0;

        let mc_rules_dir = dir.join("knowledge").join("minecraft");
        std::fs::create_dir_all(&mc_rules_dir).unwrap();
        std::fs::write(
            mc_rules_dir.join("rules.md"),
            "# MC\n\n## Digest\nAlways keep food and torches ready.\n",
        )
        .unwrap();

        let cfg = KnowledgeConfig {
            max_notes_per_namespace: 10,
            l4_rules_max_chars: 200,
            l4_recall_max_notes: 2,
            l4_recall_max_total_chars: 240,
            ..KnowledgeConfig::default()
        };
        let kb = Arc::new(KnowledgeService::new(store.clone(), &dir, cfg));
        let mut reg = ToolRegistry::empty();
        register_kb_tools(&mut reg, kb.clone(), store.clone());

        let cal = DummyCal;
        let tool_cfg = ToolConfig::default();

        // 1. Group chat / non-owner kb_upsert is strictly Forbidden with ZERO DB write.
        let group_ctx = ToolContext {
            turn_id: "t1",
            attempt: 1,
            conversation: "conv:group:2001",
            audience_kind: "group",
            person_id: "p:other",
            actor: &other_actor,
            via: "tool",
            now_ms: T0,
            deadline_ms: T0 + 30_000,
            turn_step: 0,
            private_memories: &[],
            presented_texts: &[],
            search_feature_enabled: false,
            feature_checker: None,
            calendar: &cal,
            tool_config: &tool_cfg,
        };
        let denied = reg.execute(
            &group_ctx,
            &ToolCallProposal {
                id: Some("c1".into()),
                name: "kb_upsert".into(),
                arguments: json!({
                    "namespace": "minecraft",
                    "title": "群聊写入尝试",
                    "body": "这不应该落库"
                }),
            },
        );
        assert_eq!(denied.status, ToolOutcomeStatus::Forbidden);
        assert!(
            store
                .kb_list_notes(Some("minecraft"), None, 10)
                .unwrap()
                .is_empty()
        );

        // 2. Owner private chat with prohibited minecraft coordinate -> InvalidArgs & ZERO DB write.
        let owner_ctx = ToolContext {
            turn_id: "t2",
            attempt: 1,
            conversation: "conv:private:1001",
            audience_kind: "private",
            person_id: "p:owner",
            actor: &owner_actor,
            via: "tool",
            now_ms: T0 + 1_000,
            deadline_ms: T0 + 30_000,
            turn_step: 0,
            private_memories: &[],
            presented_texts: &[],
            search_feature_enabled: false,
            feature_checker: None,
            calendar: &cal,
            tool_config: &tool_cfg,
        };
        let sanitized = reg.execute(
            &owner_ctx,
            &ToolCallProposal {
                id: Some("c2".into()),
                name: "kb_upsert".into(),
                arguments: json!({
                    "namespace": "minecraft",
                    "title": "铁矿位置",
                    "body": "在 (12, 64, -8) 挖到 minecraft:iron_ore"
                }),
            },
        );
        assert_eq!(sanitized.status, ToolOutcomeStatus::InvalidArgs);
        assert!(
            store
                .kb_list_notes(Some("minecraft"), None, 10)
                .unwrap()
                .is_empty()
        );

        // 3. Valid Owner private chat kb_upsert succeeds, updates v1 -> v2, and admin rollback creates v3.
        let ok_v1 = reg.execute(
            &owner_ctx,
            &ToolCallProposal {
                id: Some("c3".into()),
                name: "kb_upsert".into(),
                arguments: json!({
                    "namespace": "minecraft",
                    "slug": "mining-prep",
                    "title": "采矿准备",
                    "summary": "带火把与石镐",
                    "body": "下矿前先准备充足火把与备用石镐。",
                    "tags": ["采矿"],
                    "confidence": "verified",
                    "pinned": true
                }),
            },
        );
        assert_eq!(ok_v1.status, ToolOutcomeStatus::Ok);
        let parsed_v1: Value = serde_json::from_str(&ok_v1.content).unwrap();
        let note_id = parsed_v1
            .get("note")
            .and_then(|n| n.get("note_id"))
            .and_then(Value::as_str)
            .unwrap()
            .to_owned();

        let _v2 = kb
            .admin_upsert_note(
                &KbUpsertReq {
                    namespace: "minecraft".into(),
                    slug: Some("mining-prep".into()),
                    title: "采矿准备 v2".into(),
                    summary: "临时草稿".into(),
                    body: "临时改写正文".into(),
                    tags: vec!["采矿".into()],
                    confidence: KbConfidence::Tentative,
                    change_reason: "draft".into(),
                    pinned: None,
                },
                T0 + 2_000,
            )
            .unwrap();
        let rolled = kb.admin_rollback_note(&note_id, 1, T0 + 3_000).unwrap();
        assert_eq!(
            rolled
                .get("note")
                .and_then(|n| n.get("version"))
                .and_then(Value::as_i64),
            Some(3)
        );

        // 4. L4 recall returns digest + recalled note and increments use_count.
        let (digests, notes) = kb.recall_for_l4(
            &["minecraft".into(), "minecraft".into()],
            "下矿火把",
            T0 + 4_000,
        );
        assert_eq!(digests.len(), 1);
        assert!(digests[0].contains("[minecraft]"));
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("采矿准备"));
        assert_eq!(
            store
                .kb_get_note_by_id(&note_id)
                .unwrap()
                .unwrap()
                .use_count,
            1
        );

        // 5. Admin namespace listing & rules reload shapes match KnowledgeView.vue.
        let ns_resp = kb.admin_list_namespaces().unwrap();
        assert_eq!(ns_resp.get("enabled").and_then(Value::as_bool), Some(true));
        let ns_arr = ns_resp.get("namespaces").and_then(Value::as_array).unwrap();
        assert_eq!(ns_arr.len(), 1);
        assert_eq!(
            ns_arr[0].get("active_notes").and_then(Value::as_u64),
            Some(1)
        );
        assert_eq!(
            ns_arr[0].get("rules_exists").and_then(Value::as_bool),
            Some(true)
        );

        let reload_resp = kb.admin_reload_rules();
        assert_eq!(reload_resp.get("reloaded").and_then(Value::as_u64), Some(1));

        // 6. kb_read for rules & note, kb_delete fail-closed in group vs ok in owner private.
        let read_rules = reg.execute(
            &group_ctx,
            &ToolCallProposal {
                id: Some("c4".into()),
                name: "kb_read".into(),
                arguments: json!({ "namespace": "minecraft", "slug_or_id": "rules" }),
            },
        );
        assert_eq!(read_rules.status, ToolOutcomeStatus::Ok);

        let del_denied = reg.execute(
            &group_ctx,
            &ToolCallProposal {
                id: Some("c5".into()),
                name: "kb_delete".into(),
                arguments: json!({ "namespace": "minecraft", "slug_or_id": "mining-prep" }),
            },
        );
        assert_eq!(del_denied.status, ToolOutcomeStatus::Forbidden);

        let del_ok = reg.execute(
            &owner_ctx,
            &ToolCallProposal {
                id: Some("c6".into()),
                name: "kb_delete".into(),
                arguments: json!({ "namespace": "minecraft", "slug_or_id": "mining-prep" }),
            },
        );
        assert_eq!(del_ok.status, ToolOutcomeStatus::Ok);

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
