//! Pure-Rust segmented reply planner and deterministic inter-part delay calculator.
//! Zero external regex or PRNG crate dependencies; safe against ReDoS and 100% deterministic.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitMode {
    /// Built-in punctuation & newline boundary splitter with quote absorption and URL/decimal guards.
    #[default]
    Punctuation,
    /// Custom delimiter word list splitter (`split_mode = "words"`).
    Words,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntervalMethod {
    /// Logarithmic typing delay curve based on segment word count + bounded deterministic jitter.
    #[default]
    Log,
    /// Uniform pseudo-random delay within `[min_interval_ms, max_interval_ms]`.
    Random,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyOrigin {
    LlmChat,
    Command,
    Debug,
    Summary,
    Proactive,
}

impl ReplyOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LlmChat => "llm_chat",
            Self::Command => "command",
            Self::Debug => "debug",
            Self::Summary => "summary",
            Self::Proactive => "proactive",
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_words_count_threshold() -> usize {
    150
}
fn default_max_segments() -> usize {
    5
}
fn default_split_words() -> Vec<String> {
    vec![
        "。".into(),
        "？".into(),
        "！".into(),
        "~".into(),
        "…".into(),
    ]
}
fn default_log_base() -> f64 {
    2.0
}
fn default_min_interval_ms() -> i64 {
    600
}
fn default_max_interval_ms() -> i64 {
    3_500
}
fn default_log_jitter_ms() -> i64 {
    500
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SegmentedReplyConfig {
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub only_llm_result: bool,
    #[serde(default = "default_words_count_threshold")]
    pub words_count_threshold: usize,
    #[serde(default = "default_max_segments")]
    pub max_segments: usize,
    #[serde(default)]
    pub split_mode: SplitMode,
    #[serde(default = "default_split_words")]
    pub split_words: Vec<String>,
    #[serde(default = "default_true")]
    pub strip_trailing_periods: bool,
    #[serde(default)]
    pub strip_trailing_chars: String,
    #[serde(default)]
    pub interval_method: IntervalMethod,
    #[serde(default = "default_log_base")]
    pub log_base: f64,
    #[serde(default = "default_min_interval_ms")]
    pub min_interval_ms: i64,
    #[serde(default = "default_max_interval_ms")]
    pub max_interval_ms: i64,
    #[serde(default = "default_log_jitter_ms")]
    pub log_jitter_ms: i64,
    #[serde(default = "default_true")]
    pub enable_private: bool,
    #[serde(default = "default_true")]
    pub enable_group: bool,
}

impl Default for SegmentedReplyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            only_llm_result: true,
            words_count_threshold: default_words_count_threshold(),
            max_segments: default_max_segments(),
            split_mode: SplitMode::Punctuation,
            split_words: default_split_words(),
            strip_trailing_periods: true,
            strip_trailing_chars: String::new(),
            interval_method: IntervalMethod::Log,
            log_base: default_log_base(),
            min_interval_ms: default_min_interval_ms(),
            max_interval_ms: default_max_interval_ms(),
            log_jitter_ms: default_log_jitter_ms(),
            enable_private: true,
            enable_group: true,
        }
    }
}

impl SegmentedReplyConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(20..=2000).contains(&self.words_count_threshold) {
            return Err("segmented_reply.words_count_threshold must be in 20..=2000".into());
        }
        if !(2..=10).contains(&self.max_segments) {
            return Err("segmented_reply.max_segments must be in 2..=10".into());
        }
        if self.split_mode == SplitMode::Words {
            if self.split_words.is_empty() || self.split_words.len() > 32 {
                return Err("segmented_reply.split_words must have 1..=32 entries".into());
            }
            for w in &self.split_words {
                let len = w.chars().count();
                if len == 0 || len > 16 {
                    return Err(
                        "segmented_reply.split_words entries must be 1..=16 characters".into(),
                    );
                }
            }
        }
        if self.strip_trailing_chars.chars().count() > 16 {
            return Err("segmented_reply.strip_trailing_chars must be <= 16 characters".into());
        }
        if !self.log_base.is_finite() || !(1.2..=10.0).contains(&self.log_base) {
            return Err("segmented_reply.log_base must be finite in 1.2..=10.0".into());
        }
        if !(0..=10_000).contains(&self.min_interval_ms) {
            return Err("segmented_reply.min_interval_ms must be in 0..=10000".into());
        }
        if self.max_interval_ms < self.min_interval_ms || self.max_interval_ms > 15_000 {
            return Err(
                "segmented_reply.max_interval_ms must be in min_interval_ms..=15000".into(),
            );
        }
        if !(0..=3_000).contains(&self.log_jitter_ms) {
            return Err("segmented_reply.log_jitter_ms must be in 0..=3000".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentedPart {
    pub index: u32,
    pub text: String,
    pub delay_ms: i64,
}

fn default_private_kind() -> String {
    "private".into()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SegmentedReplyPreviewReq {
    pub text: String,
    #[serde(default = "default_private_kind")]
    pub audience_kind: String,
    #[serde(default)]
    pub config: Option<SegmentedReplyConfig>,
}

fn single_part(text: &str) -> Vec<SegmentedPart> {
    vec![SegmentedPart {
        index: 0,
        text: text.to_owned(),
        delay_ms: 0,
    }]
}

fn is_structured_list_line(line: &str) -> bool {
    let t = line.trim_start();
    if t.starts_with("- ") || t.starts_with("* ") || t.starts_with("• ") {
        return true;
    }
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=3).contains(&digits)
        && let Some(rest) = t.get(digits..)
        && (rest.starts_with(". ") || rest.starts_with("、") || rest.starts_with(") "))
    {
        return true;
    }
    false
}

fn has_protected_structure(text: &str) -> bool {
    if text.contains("```") {
        return true;
    }
    let list_lines = text
        .lines()
        .filter(|line| is_structured_list_line(line))
        .count();
    list_lines >= 3
}

/// Find `[start, end)` byte ranges of `http://` and `https://` URLs so internal punctuation
/// (such as `.`, `?`, `~`) is never treated as a split boundary.
fn find_protected_url_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut pos = 0;
    while let Some(rest) = text.get(pos..) {
        if rest.is_empty() {
            break;
        }
        let found = rest
            .find("https://")
            .into_iter()
            .chain(rest.find("http://"))
            .min();
        let Some(rel) = found else {
            break;
        };
        let start = pos + rel;
        let mut end = start;
        if let Some(tail) = text.get(start..) {
            for (off, ch) in tail.char_indices() {
                if ch.is_whitespace()
                    || matches!(
                        ch,
                        '<' | '>'
                            | '"'
                            | '\''
                            | ')'
                            | '）'
                            | '】'
                            | '」'
                            | '』'
                            | '》'
                            | '，'
                            | '。'
                    )
                {
                    break;
                }
                end = start + off + ch.len_utf8();
            }
        }
        if end > start {
            spans.push((start, end));
            pos = end;
        } else {
            pos = start + 1;
        }
    }
    spans
}

fn in_spans(spans: &[(usize, usize)], byte_idx: usize) -> bool {
    spans.iter().any(|&(s, e)| byte_idx >= s && byte_idx < e)
}

fn is_strong_boundary_punct(ch: char) -> bool {
    matches!(ch, '。' | '？' | '！' | '?' | '!' | '~' | '～' | '…')
}

fn is_closing_wrapper(ch: char) -> bool {
    matches!(
        ch,
        '”' | '’' | '"' | '\'' | '」' | '』' | '）' | ')' | '】' | '》'
    )
}

fn split_by_punctuation(text: &str, spans: &[(usize, usize)]) -> Vec<String> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut i = 0;

    while let Some(&(byte_idx, ch)) = chars.get(i) {
        if ch == '\r' {
            i += 1;
            continue;
        }
        if ch == '\n' {
            if !buf.trim().is_empty() {
                out.push(std::mem::take(&mut buf));
            } else {
                buf.clear();
            }
            while chars.get(i).is_some_and(|&(_, c)| matches!(c, '\n' | '\r')) {
                i += 1;
            }
            continue;
        }

        let protected = in_spans(spans, byte_idx);
        let is_ascii_dot_boundary = if ch == '.' && !protected {
            let prev_digit = i
                .checked_sub(1)
                .and_then(|p| chars.get(p))
                .is_some_and(|&(_, c)| c.is_ascii_digit());
            let next_char = chars.get(i + 1).map(|&(_, c)| c);
            let next_digit = next_char.is_some_and(|c| c.is_ascii_digit());
            if prev_digit && next_digit {
                false
            } else {
                // Trigger on ellipsis `..` / `...`, whitespace, newline, closing wrapper, or end of string.
                matches!(next_char, None | Some('.' | '\n' | '\r'))
                    || next_char.is_some_and(|c| c.is_whitespace() || is_closing_wrapper(c))
            }
        } else {
            false
        };

        let is_boundary = (!protected && is_strong_boundary_punct(ch)) || is_ascii_dot_boundary;
        buf.push(ch);
        i += 1;

        if is_boundary {
            // Absorb trailing cluster of boundary punctuation (e.g. `？！`, `...`, `~~~`, `……`).
            while let Some(&(nb, nc)) = chars.get(i) {
                if !in_spans(spans, nb) && (is_strong_boundary_punct(nc) || nc == '.') {
                    buf.push(nc);
                    i += 1;
                } else {
                    break;
                }
            }
            // Absorb immediately following closing quotes/brackets (e.g. `。”`, `！」`).
            while let Some(&(_, wc)) = chars.get(i) {
                if is_closing_wrapper(wc) {
                    buf.push(wc);
                    i += 1;
                } else {
                    break;
                }
            }
            if !buf.trim().is_empty() {
                out.push(std::mem::take(&mut buf));
            } else {
                buf.clear();
            }
        }
    }

    if !buf.trim().is_empty() {
        out.push(buf);
    }
    out
}

fn split_by_words(text: &str, split_words: &[String], spans: &[(usize, usize)]) -> Vec<String> {
    let mut words: Vec<&str> = split_words
        .iter()
        .map(String::as_str)
        .filter(|w| !w.is_empty())
        .collect();
    words.sort_by(|a, b| {
        b.chars()
            .count()
            .cmp(&a.chars().count())
            .then_with(|| a.cmp(b))
    });
    if words.is_empty() {
        return vec![text.to_owned()];
    }

    let mut out = Vec::new();
    let mut buf = String::new();
    let mut byte_idx = 0;

    while let Some(rest) = text.get(byte_idx..) {
        if rest.is_empty() {
            break;
        }
        let protected = in_spans(spans, byte_idx);
        if !protected {
            if rest.starts_with('\n') || rest.starts_with("\r\n") {
                if !buf.trim().is_empty() {
                    out.push(std::mem::take(&mut buf));
                } else {
                    buf.clear();
                }
                byte_idx += if rest.starts_with("\r\n") { 2 } else { 1 };
                continue;
            }
            if let Some(matched) = words.iter().find(|&&w| rest.starts_with(w)) {
                if !buf.trim().is_empty() {
                    out.push(std::mem::take(&mut buf));
                } else {
                    buf.clear();
                }
                byte_idx += matched.len();
                continue;
            }
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        if ch != '\r' {
            buf.push(ch);
        }
        byte_idx += ch.len_utf8();
    }

    if !buf.trim().is_empty() {
        out.push(buf);
    }
    out
}

fn cleanup_segment(raw: &str, cfg: &SegmentedReplyConfig) -> String {
    let mut s = raw.trim().to_owned();
    if s.is_empty() {
        return s;
    }
    if cfg.strip_trailing_periods {
        while let Some(prefix) = s.strip_suffix('。') {
            if prefix.trim().is_empty() {
                break;
            }
            let next_len = prefix.len();
            s.truncate(next_len);
        }
    }
    if !cfg.strip_trailing_chars.is_empty() {
        let strip_set: Vec<char> = cfg.strip_trailing_chars.chars().collect();
        while let Some(last) = s.chars().next_back() {
            if !strip_set.contains(&last) {
                break;
            }
            let Some(prefix) = s.strip_suffix(last) else {
                break;
            };
            if prefix.trim().is_empty() {
                break;
            }
            let next_len = prefix.len();
            s.truncate(next_len);
        }
    }
    s.trim().to_owned()
}

fn join_segments(a: &str, b: &str) -> String {
    if a.is_empty() {
        return b.to_owned();
    }
    if b.is_empty() {
        return a.to_owned();
    }
    let last_ascii = a
        .chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    let first_ascii = b.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
    if last_ascii && first_ascii {
        format!("{a} {b}")
    } else {
        format!("{a}{b}")
    }
}

fn is_tiny_fragment(s: &str) -> bool {
    let non_ws: Vec<char> = s.chars().filter(|c| !c.is_whitespace()).collect();
    if non_ws.is_empty() {
        return true;
    }
    if non_ws.len() <= 1 {
        return true;
    }
    non_ws.iter().all(|c| !c.is_alphanumeric())
}

fn word_count(text: &str) -> usize {
    if text.is_ascii() {
        text.split_whitespace().count()
    } else {
        text.chars().filter(|c| c.is_alphanumeric()).count()
    }
}

/// Deterministic 64-bit FNV-1a hash used to produce repeatable jitter in `[0.0, 1.0)`.
fn deterministic_unit_float(seed: &str, index: u32) -> f64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let mut h = FNV_OFFSET;
    for b in seed.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h ^= u64::from(b':');
    h = h.wrapping_mul(FNV_PRIME);
    for b in index.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    // Mix avalanche step for uniform distribution over sequential indices.
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    h ^= h >> 33;
    (h as f64) / ((u64::MAX as f64) + 1.0)
}

pub fn compute_part_delay_ms(
    cfg: &SegmentedReplyConfig,
    part_text: &str,
    index: u32,
    seed: &str,
) -> i64 {
    if index == 0 {
        return 0;
    }
    let min_ms = cfg.min_interval_ms.clamp(0, 10_000);
    let max_ms = cfg.max_interval_ms.clamp(min_ms, 15_000);
    let u = deterministic_unit_float(seed, index);
    match cfg.interval_method {
        IntervalMethod::Log => {
            let wc = word_count(part_text) as f64;
            let base = cfg.log_base.clamp(1.2, 10.0);
            let base_ms = ((wc + 1.0).log(base) * 1000.0).round() as i64;
            let jitter = (u * (cfg.log_jitter_ms.clamp(0, 3_000) as f64)).round() as i64;
            (base_ms.saturating_add(jitter)).clamp(min_ms, max_ms)
        }
        IntervalMethod::Random => {
            let span = (max_ms - min_ms).max(0) as f64;
            let offset = (u * span).round() as i64;
            min_ms.saturating_add(offset).clamp(min_ms, max_ms)
        }
    }
}

/// Pure deterministic planner turning a reviewed reply text into 1..=`max_segments` outbound bubbles.
pub fn plan_segmented_reply(
    cfg: &SegmentedReplyConfig,
    origin: ReplyOrigin,
    audience_kind: &str,
    text: &str,
    seed: &str,
) -> Vec<SegmentedPart> {
    if !cfg.enabled {
        return single_part(text);
    }
    if cfg.only_llm_result && origin != ReplyOrigin::LlmChat {
        return single_part(text);
    }
    match audience_kind {
        "private" if !cfg.enable_private => return single_part(text),
        "group" if !cfg.enable_group => return single_part(text),
        _ => {}
    }
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() > cfg.words_count_threshold {
        return single_part(text);
    }
    if has_protected_structure(trimmed) {
        return single_part(text);
    }

    let spans = find_protected_url_spans(trimmed);
    let raw_parts = match cfg.split_mode {
        SplitMode::Punctuation => split_by_punctuation(trimmed, &spans),
        SplitMode::Words => split_by_words(trimmed, &cfg.split_words, &spans),
    };

    let mut cleaned: Vec<String> = raw_parts
        .into_iter()
        .map(|p| cleanup_segment(&p, cfg))
        .filter(|p| !p.is_empty())
        .collect();

    if cleaned.len() <= 1 {
        return single_part(text);
    }

    // Merge tiny orphan fragments (single char or punctuation-only) into an adjacent bubble.
    let mut merged: Vec<String> = Vec::with_capacity(cleaned.len());
    let mut pending_prefix: Option<String> = None;
    for part in cleaned.drain(..) {
        let candidate = match pending_prefix.take() {
            Some(pre) => join_segments(&pre, &part),
            None => part,
        };
        if is_tiny_fragment(&candidate) {
            if let Some(last) = merged.last_mut() {
                *last = join_segments(last, &candidate);
            } else {
                pending_prefix = Some(candidate);
            }
        } else {
            merged.push(candidate);
        }
    }
    if let Some(leftover) = pending_prefix {
        if let Some(last) = merged.last_mut() {
            *last = join_segments(last, &leftover);
        } else {
            merged.push(leftover);
        }
    }

    if merged.len() <= 1 {
        return single_part(text);
    }

    // Cap total bubble count to `max_segments` by folding tail segments into the last bubble.
    let cap = cfg.max_segments.clamp(2, 10);
    if merged.len() > cap {
        let tail = merged.split_off(cap - 1);
        let mut combined = String::new();
        for t in tail {
            combined = join_segments(&combined, &t);
        }
        if !combined.is_empty() {
            merged.push(combined);
        }
    }

    if merged.len() <= 1 {
        return single_part(text);
    }

    merged
        .into_iter()
        .enumerate()
        .map(|(idx, part_text)| {
            let index = idx as u32;
            let delay_ms = compute_part_delay_ms(cfg, &part_text, index, seed);
            SegmentedPart {
                index,
                text: part_text,
                delay_ms,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled_cfg() -> SegmentedReplyConfig {
        SegmentedReplyConfig {
            enabled: true,
            ..SegmentedReplyConfig::default()
        }
    }

    #[test]
    fn sr_01_punctuation_splitting_exemptions_words_mode_and_validation() {
        let cfg = enabled_cfg();

        // 1) Chinese multi-sentence with trailing period stripped and ?/~ preserved.
        let p1 = plan_segmented_reply(
            &cfg,
            ReplyOrigin::LlmChat,
            "private",
            "今天天气真好。你要不要出门呀？我去买杯咖啡~",
            "seed-1",
        );
        assert_eq!(p1.len(), 3);
        assert_eq!(p1[0].text, "今天天气真好");
        assert_eq!(p1[1].text, "你要不要出门呀？");
        assert_eq!(p1[2].text, "我去买杯咖啡~");
        assert_eq!(p1[0].index, 0);
        assert_eq!(p1[1].index, 1);
        assert_eq!(p1[2].index, 2);

        // 2) Closing quote absorption keeps ” attached to first segment.
        let p2 = plan_segmented_reply(
            &cfg,
            ReplyOrigin::LlmChat,
            "private",
            "她说“别忘了带伞。”好的！",
            "seed-2",
        );
        assert_eq!(p2.len(), 2);
        assert_eq!(p2[0].text, "她说“别忘了带伞。”");
        assert_eq!(p2[1].text, "好的！");

        // 3) URL and decimal protection.
        let url_only = plan_segmented_reply(
            &cfg,
            ReplyOrigin::LlmChat,
            "private",
            "看下 https://example.com/a.b?x=1 挺有用的。",
            "seed-3a",
        );
        assert_eq!(url_only.len(), 1);
        assert!(url_only[0].text.contains("https://example.com/a.b?x=1"));

        let url_two = plan_segmented_reply(
            &cfg,
            ReplyOrigin::LlmChat,
            "private",
            "看下 https://example.com/a.b?x=1 挺有用的。你觉得呢？",
            "seed-3b",
        );
        assert_eq!(url_two.len(), 2);
        assert_eq!(url_two[0].text, "看下 https://example.com/a.b?x=1 挺有用的");
        assert_eq!(url_two[1].text, "你觉得呢？");

        let decimal_two = plan_segmented_reply(
            &cfg,
            ReplyOrigin::LlmChat,
            "private",
            "版本 3.14 发布了。明天更新！",
            "seed-3c",
        );
        assert_eq!(decimal_two.len(), 2);
        assert_eq!(decimal_two[0].text, "版本 3.14 发布了");
        assert_eq!(decimal_two[1].text, "明天更新！");

        // 4) Markdown code fence & multi-line list exemption.
        let code_text = "看下这段代码。\n```rust\nfn main() {}\n```\n很清晰！";
        let p4 = plan_segmented_reply(&cfg, ReplyOrigin::LlmChat, "private", code_text, "seed-4");
        assert_eq!(p4.len(), 1);
        assert_eq!(p4[0].text, code_text);

        let list_text = "步骤如下：\n1. 打开开关。\n2. 保存配置。\n3. 重新测试。";
        let p4b = plan_segmented_reply(&cfg, ReplyOrigin::LlmChat, "private", list_text, "seed-4b");
        assert_eq!(p4b.len(), 1);

        // 5) Length exceeding words_count_threshold -> exempt.
        let long_text = "这是一句很长的说明文字。".repeat(20);
        assert!(long_text.chars().count() > cfg.words_count_threshold);
        let p5 = plan_segmented_reply(&cfg, ReplyOrigin::LlmChat, "private", &long_text, "seed-5");
        assert_eq!(p5.len(), 1);
        assert_eq!(p5[0].text, long_text);

        // 6) ReplyOrigin::Command / Debug / Summary / disabled audience exemption.
        for orig in [
            ReplyOrigin::Command,
            ReplyOrigin::Debug,
            ReplyOrigin::Summary,
            ReplyOrigin::Proactive,
        ] {
            let ex =
                plan_segmented_reply(&cfg, orig, "private", "第一句。第二句！第三句？", "seed-6");
            assert_eq!(ex.len(), 1);
        }
        let mut no_group = cfg.clone();
        no_group.enable_group = false;
        assert_eq!(
            plan_segmented_reply(
                &no_group,
                ReplyOrigin::LlmChat,
                "group",
                "第一句。第二句！",
                "s"
            )
            .len(),
            1
        );

        // 7) SplitMode::Words custom delimiter words (omits delimiter).
        let words_cfg = SegmentedReplyConfig {
            enabled: true,
            split_mode: SplitMode::Words,
            split_words: vec!["||".into(), "；".into()],
            ..SegmentedReplyConfig::default()
        };
        let p7 = plan_segmented_reply(
            &words_cfg,
            ReplyOrigin::LlmChat,
            "private",
            "第一段内容||第二段内容；第三段内容",
            "seed-7",
        );
        assert_eq!(p7.len(), 3);
        assert_eq!(p7[0].text, "第一段内容");
        assert_eq!(p7[1].text, "第二段内容");
        assert_eq!(p7[2].text, "第三段内容");

        // 8) max_segments cap & tiny fragment merge.
        let mut cap_cfg = enabled_cfg();
        cap_cfg.max_segments = 3;
        let p8 = plan_segmented_reply(
            &cap_cfg,
            ReplyOrigin::LlmChat,
            "private",
            "第一句内容。第二句内容。第三句内容。第四句内容。第五句内容。",
            "seed-8",
        );
        assert_eq!(p8.len(), 3);
        assert!(p8[2].text.contains("第三句内容"));
        assert!(p8[2].text.contains("第五句内容"));

        let p8_tiny = plan_segmented_reply(
            &cfg,
            ReplyOrigin::LlmChat,
            "private",
            "啊。今天天气不错！嗯。",
            "seed-8b",
        );
        for part in &p8_tiny {
            assert!(
                part.text.chars().filter(|c| !c.is_whitespace()).count() > 1,
                "tiny orphan bubble must be merged: {:?}",
                p8_tiny
            );
        }

        // 9) Validation rejects all out-of-bounds configs.
        assert!(SegmentedReplyConfig::default().validate().is_ok());

        let mut bad = enabled_cfg();
        bad.words_count_threshold = 10;
        assert!(bad.validate().is_err());

        let mut bad = enabled_cfg();
        bad.max_segments = 1;
        assert!(bad.validate().is_err());

        let mut bad = enabled_cfg();
        bad.max_segments = 11;
        assert!(bad.validate().is_err());

        let mut bad = enabled_cfg();
        bad.split_mode = SplitMode::Words;
        bad.split_words = vec![];
        assert!(bad.validate().is_err());

        let mut bad = enabled_cfg();
        bad.split_mode = SplitMode::Words;
        bad.split_words = vec!["".into()];
        assert!(bad.validate().is_err());

        let mut bad = enabled_cfg();
        bad.strip_trailing_chars = "a".repeat(17);
        assert!(bad.validate().is_err());

        let mut bad = enabled_cfg();
        bad.log_base = f64::NAN;
        assert!(bad.validate().is_err());

        let mut bad = enabled_cfg();
        bad.log_base = 1.1;
        assert!(bad.validate().is_err());

        let mut bad = enabled_cfg();
        bad.min_interval_ms = 2_000;
        bad.max_interval_ms = 1_500;
        assert!(bad.validate().is_err());

        let mut bad = enabled_cfg();
        bad.max_interval_ms = 16_000;
        assert!(bad.validate().is_err());

        let mut bad = enabled_cfg();
        bad.log_jitter_ms = 3_500;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn sr_02_humanized_delay_determinism_and_bounds() {
        let log_cfg = SegmentedReplyConfig {
            enabled: true,
            interval_method: IntervalMethod::Log,
            log_base: 2.0,
            min_interval_ms: 600,
            max_interval_ms: 3_500,
            log_jitter_ms: 500,
            ..SegmentedReplyConfig::default()
        };
        let text = "短句。这是一段明显更长一点的中文回复句子用来验证对数曲线停顿！好哒~";
        let a = plan_segmented_reply(&log_cfg, ReplyOrigin::LlmChat, "private", text, "act-42");
        let b = plan_segmented_reply(&log_cfg, ReplyOrigin::LlmChat, "private", text, "act-42");
        assert_eq!(a, b, "same seed must be 100% deterministic");
        assert_eq!(a.len(), 3);
        assert_eq!(a[0].delay_ms, 0);
        for p in &a[1..] {
            assert!(
                (log_cfg.min_interval_ms..=log_cfg.max_interval_ms).contains(&p.delay_ms),
                "delay out of bounds: {}",
                p.delay_ms
            );
        }

        // With jitter=0, longer segment delay >= shorter segment delay under Log mode.
        let mut no_jitter = log_cfg.clone();
        no_jitter.log_jitter_ms = 0;
        let short_d = compute_part_delay_ms(&no_jitter, "好呀", 1, "seed");
        let long_d = compute_part_delay_ms(
            &no_jitter,
            "这是一段包含很多汉字的长句子用来测试对数递增延迟",
            1,
            "seed",
        );
        assert!(
            long_d >= short_d,
            "expected long_d ({long_d}) >= short_d ({short_d})"
        );
        assert_eq!(compute_part_delay_ms(&no_jitter, "任意", 0, "seed"), 0);

        // Random interval method: deterministic per seed & strictly within [min, max].
        let rand_cfg = SegmentedReplyConfig {
            enabled: true,
            interval_method: IntervalMethod::Random,
            min_interval_ms: 800,
            max_interval_ms: 2_400,
            ..SegmentedReplyConfig::default()
        };
        let r1 = plan_segmented_reply(&rand_cfg, ReplyOrigin::LlmChat, "group", text, "act-99");
        let r2 = plan_segmented_reply(&rand_cfg, ReplyOrigin::LlmChat, "group", text, "act-99");
        assert_eq!(r1, r2);
        assert_eq!(r1[0].delay_ms, 0);
        for p in &r1[1..] {
            assert!((800..=2_400).contains(&p.delay_ms));
        }
    }
}
