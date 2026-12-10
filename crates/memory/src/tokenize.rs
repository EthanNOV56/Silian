//! Pure-Rust CJK + ASCII tokenization, stopword filtering, FTS5 query escaping,
//! and little-endian packed `f32` vector encoding/decoding.
use std::collections::BTreeSet;

const EN_STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "been", "being", "but", "by", "can", "could", "did",
    "do", "does", "doing", "done", "for", "from", "had", "has", "have", "having", "he", "her",
    "here", "hers", "him", "his", "how", "if", "in", "into", "is", "it", "its", "just", "me",
    "more", "my", "no", "not", "of", "on", "or", "our", "out", "over", "she", "should", "so",
    "some", "such", "than", "that", "the", "their", "them", "then", "there", "these", "they",
    "this", "those", "to", "too", "up", "us", "very", "was", "we", "were", "what", "when", "where",
    "which", "who", "whom", "why", "will", "with", "would", "you", "your",
];

fn is_en_stopword(word: &str) -> bool {
    EN_STOPWORDS.binary_search(&word).is_ok()
}

fn is_zh_stop_char(c: char) -> bool {
    matches!(
        c,
        '的' | '了'
            | '是'
            | '在'
            | '我'
            | '你'
            | '他'
            | '她'
            | '它'
            | '们'
            | '这'
            | '那'
            | '和'
            | '与'
            | '及'
            | '就'
            | '也'
            | '都'
            | '还'
            | '很'
            | '太'
            | '吗'
            | '呢'
            | '吧'
            | '啊'
            | '呀'
            | '哦'
            | '嗯'
            | '么'
            | '哪'
            | '里'
            | '个'
            | '着'
            | '过'
            | '把'
            | '被'
            | '让'
            | '给'
            | '对'
            | '从'
            | '向'
            | '到'
            | '得'
            | '地'
            | '之'
            | '而'
            | '或'
            | '且'
            | '但'
            | '却'
            | '只'
            | '又'
            | '再'
            | '已'
            | '正'
            | '要'
            | '会'
            | '能'
            | '可'
            | '以'
            | '有'
            | '没'
            | '不'
            | '别'
            | '什'
            | '怎'
            | '为'
            | '如'
            | '何'
            | '谁'
    )
}

fn is_zh_stop_bigram(bg: &str) -> bool {
    matches!(
        bg,
        "什么"
            | "怎么"
            | "怎样"
            | "如何"
            | "为什么"
            | "哪里"
            | "哪些"
            | "哪个"
            | "这个"
            | "那个"
            | "这些"
            | "那些"
            | "一些"
            | "可以"
            | "能够"
            | "需要"
            | "想要"
            | "已经"
            | "正在"
            | "将要"
            | "或者"
            | "还是"
            | "因为"
            | "所以"
            | "但是"
            | "如果"
            | "虽然"
            | "非常"
            | "一下"
            | "一点"
            | "我们"
            | "你们"
            | "他们"
            | "她们"
            | "它们"
            | "自己"
            | "就是"
            | "不是"
            | "没有"
            | "这里"
            | "那里"
    )
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2A6DF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
    )
}

fn collect_ordered_tokens(text: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut ascii_buf = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    let flush_ascii = |buf: &mut String, out: &mut Vec<String>| {
        if buf.is_empty() {
            return;
        }
        let lower = buf.to_ascii_lowercase();
        buf.clear();
        let keep = (lower.len() >= 2 && !is_en_stopword(&lower))
            || (lower.len() == 1 && lower.bytes().all(|b| b.is_ascii_digit()));
        if keep {
            out.push(lower);
        }
    };

    let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<String>| {
        if run.is_empty() {
            return;
        }
        // Split CJK runs on single-character stopwords so short entity tokens (e.g. "乙的..." -> "乙")
        // survive as clean standalone terms, while multi-char content words emit bigrams.
        let mut seg: Vec<char> = Vec::new();
        let emit_seg = |seg: &mut Vec<char>, out: &mut Vec<String>| {
            if seg.is_empty() {
                return;
            }
            if let [single] = seg.as_slice() {
                out.push(single.to_string());
            } else {
                let mut emitted_bg = false;
                for w in seg.windows(2) {
                    if let [c0, c1] = w {
                        let mut bg = String::with_capacity(8);
                        bg.push(*c0);
                        bg.push(*c1);
                        if !is_zh_stop_bigram(&bg) {
                            out.push(bg);
                            emitted_bg = true;
                        }
                    }
                }
                if !emitted_bg {
                    for &c in seg.iter() {
                        out.push(c.to_string());
                    }
                }
            }
            seg.clear();
        };

        for &ch in run.iter() {
            if is_zh_stop_char(ch) {
                emit_seg(&mut seg, out);
            } else {
                seg.push(ch);
            }
        }
        emit_seg(&mut seg, out);
        run.clear();
    };

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            flush_cjk(&mut cjk_run, &mut tokens);
            ascii_buf.push(ch);
        } else if is_cjk(ch) {
            flush_ascii(&mut ascii_buf, &mut tokens);
            cjk_run.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut tokens);
            flush_cjk(&mut cjk_run, &mut tokens);
        }
    }
    flush_ascii(&mut ascii_buf, &mut tokens);
    flush_cjk(&mut cjk_run, &mut tokens);

    // Fallback: if all characters were stopwords, preserve raw character bigrams / unigrams
    // so short queries containing only common words never degrade to empty tokens.
    if tokens.is_empty() {
        let chars: Vec<char> = text
            .chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect();
        if let [single] = chars.as_slice() {
            tokens.push(single.to_string());
        } else if chars.len() >= 2 {
            for w in chars.windows(2) {
                if let [c0, c1] = w {
                    let mut bg = String::with_capacity(8);
                    bg.push(*c0);
                    bg.push(*c1);
                    tokens.push(bg);
                }
            }
        }
    }

    tokens
}

/// Convert text into a space-separated token string suitable for SQLite FTS5 (`unicode61`).
pub fn tokenize_for_fts(text: &str) -> String {
    collect_ordered_tokens(text).join(" ")
}

/// Extract a deduplicated set of normalized terms for in-domain IDF and Jaccard scoring.
pub fn extract_terms(text: &str) -> BTreeSet<String> {
    collect_ordered_tokens(text).into_iter().collect()
}

/// Convert a user query into a safe FTS5 `MATCH` expression (escapes quotes and FTS5 operators,
/// caps at 16 unique effective terms joined by `OR`).
pub fn build_fts_match_query(query: &str) -> Option<String> {
    let mut seen = BTreeSet::new();
    let mut parts = Vec::new();
    for tok in collect_ordered_tokens(query) {
        if tok.trim().is_empty() {
            continue;
        }
        if seen.insert(tok.clone()) {
            let escaped = tok.replace('"', "\"\"");
            parts.push(format!("\"{escaped}\""));
            if parts.len() >= 16 {
                break;
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" OR "))
    }
}

/// Encode an `f32` vector into packed little-endian bytes (`4 * vec.len()` bytes).
pub fn encode_vector_f32_le(vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vec.len() * 4);
    for &x in vec {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

/// Decode a packed little-endian `f32` BLOB and verify dimension and finiteness.
pub fn decode_vector_f32_le(blob: &[u8], expected_dim: usize) -> Option<Vec<f32>> {
    if expected_dim == 0 || blob.len() != expected_dim.checked_mul(4)? {
        return None;
    }
    let mut out = Vec::with_capacity(expected_dim);
    for chunk in blob.as_chunks::<4>().0 {
        let v = f32::from_le_bytes(*chunk);
        if !v.is_finite() {
            return None;
        }
        out.push(v);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_cjk_ascii_and_fts_escape() {
        let fts = tokenize_for_fts("甲喜欢手冲埃塞俄比亚耶加雪菲 Coffee!");
        assert!(fts.contains("耶加"), "{fts}");
        assert!(fts.contains("雪菲"), "{fts}");
        assert!(fts.contains("coffee"), "{fts}");

        // Single-char entity separated by stopword "的" stays searchable.
        let q = tokenize_for_fts("乙的朋友住在哪？");
        assert!(q.split_whitespace().any(|t| t == "乙"), "{q}");
        assert!(q.contains("朋友"), "{q}");

        // FTS5 special syntax is safely quoted.
        let m = build_fts_match_query("rust \"AND\" OR NOT* (test):foo-bar").unwrap();
        assert!(!m.contains("NOT*"));
        assert!(m.contains("\"rust\""));
        assert!(m.contains("\"test\""));

        // Packed f32 roundtrip
        let v = vec![0.25f32, -0.5, 0.75, 0.0];
        let bytes = encode_vector_f32_le(&v);
        assert_eq!(bytes.len(), 16);
        assert_eq!(
            decode_vector_f32_le(&bytes, 4).as_deref(),
            Some(v.as_slice())
        );
        assert_eq!(decode_vector_f32_le(&bytes, 3), None);
        let nan_bytes = encode_vector_f32_le(&[f32::NAN]);
        assert_eq!(decode_vector_f32_le(&nan_bytes, 1), None);
    }
}
