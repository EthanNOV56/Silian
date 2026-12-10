//! Authorization, provenance scope, graded disclosure, outbound tool privacy gate, and membership ports.
use silian_protocol::{ActorId, ConversationId, DisclosureLevel, SideEffectClass};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    Private(String),
    Group(ConversationId),
    OriginalPrivate(String, ConversationId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Purpose {
    Recall,
    Deliberate,
    Express,
    Review,
    Summarize,
    Embed,
    Tool,
    Deliver,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reader {
    pub actor: ActorId,
    pub person: Option<String>,
    pub conversation: ConversationId,
    pub platform: String,
    pub purpose: Purpose,
    pub route: String,
    pub at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MembershipProof {
    pub actor: ActorId,
    pub platform: String,
    pub group: ConversationId,
    pub epoch: u64,
    pub valid_until: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MembershipError {
    Timeout,
    Unavailable,
}

pub trait Membership {
    fn verify(
        &self,
        actor: &ActorId,
        group: &ConversationId,
        now: i64,
    ) -> Result<Option<MembershipProof>, MembershipError>;
}

impl Scope {
    /// Normalize raw visibility/provenance metadata into a validated domain scope.
    /// Global, legacy group, missing owner, or malformed metadata fail closed (`None`).
    pub fn from_metadata(
        visibility: &str,
        person: Option<&str>,
        conversation: Option<&str>,
        legacy: bool,
    ) -> Option<Self> {
        let valid_person = person.filter(|p| !p.trim().is_empty());
        let valid_room = conversation.filter(|c| !c.trim().is_empty());
        match (visibility, valid_person, valid_room, legacy) {
            ("private", Some(p), Some(origin), true) => Some(Self::OriginalPrivate(
                p.to_owned(),
                ConversationId(origin.to_owned()),
            )),
            ("private", Some(p), Some(_), false) => Some(Self::Private(p.to_owned())),
            ("original_private", Some(p), Some(origin), _) => Some(Self::OriginalPrivate(
                p.to_owned(),
                ConversationId(origin.to_owned()),
            )),
            ("group", _, Some(group), false) => Some(Self::Group(ConversationId(group.to_owned()))),
            _ => None,
        }
    }

    pub fn is_private(&self) -> bool {
        matches!(self, Self::Private(_) | Self::OriginalPrivate(_, _))
    }

    /// Source-read check given pre-verified reader context and active group access list.
    pub fn allows_rooms(
        &self,
        private_reader: bool,
        person: Option<&str>,
        room: &str,
        rooms: &[String],
    ) -> bool {
        match self {
            Self::Private(owner) => private_reader && person == Some(owner.as_str()),
            Self::OriginalPrivate(owner, origin) => {
                private_reader && person == Some(owner.as_str()) && origin.0 == room
            }
            Self::Group(group) => {
                if private_reader {
                    rooms.iter().any(|r| r == &group.0)
                } else {
                    room == group.0
                }
            }
        }
    }

    /// Full authorization check against a verified `Reader` and current `MembershipProof`s.
    pub fn allows(
        &self,
        reader: &Reader,
        private_reader: bool,
        proofs: &[MembershipProof],
    ) -> bool {
        let rooms = reader.recall_rooms(private_reader, proofs);
        self.allows_rooms(
            private_reader,
            reader.person.as_deref(),
            &reader.conversation.0,
            &rooms,
        )
    }

    /// Whether a target route/endpoint is allowed to receive payloads from this scope.
    pub fn allows_route(&self, route_allows_private: bool) -> bool {
        !self.is_private() || route_allows_private
    }
}

impl Reader {
    /// Every source event within these rooms must still pass its original reader ACL.
    pub fn recall_rooms(&self, personal: bool, proofs: &[MembershipProof]) -> Vec<String> {
        let mut rooms = vec![self.conversation.0.clone()];
        if personal {
            for proof in proofs {
                if proof.actor == self.actor
                    && proof.platform == self.platform
                    && self.at < proof.valid_until
                    && !rooms.iter().any(|r| r == &proof.group.0)
                {
                    rooms.push(proof.group.0.clone());
                }
            }
        }
        rooms
    }
}

fn strip_zero_width_lower(text: &str) -> String {
    text.chars()
        .filter(|&c| !matches!(c, '\u{200B}'..='\u{200F}' | '\u{FEFF}'))
        .flat_map(char::to_lowercase)
        .collect()
}

fn has_digit_run_matching(
    text: &str,
    pred: impl Fn(&str, Option<char>, Option<char>) -> bool,
) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while let Some(&ch) = chars.get(i) {
        if ch.is_ascii_digit() {
            let start = i;
            while chars.get(i).is_some_and(char::is_ascii_digit) {
                i += 1;
            }
            let prev = start.checked_sub(1).and_then(|idx| chars.get(idx).copied());
            let next = chars.get(i).copied();
            let run: String = chars.get(start..i).unwrap_or_default().iter().collect();
            if pred(&run, prev, next) {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

fn has_cn_id_card(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    for (i, window) in chars.windows(18).enumerate() {
        let prev_ok = i == 0 || !chars.get(i - 1).is_some_and(char::is_ascii_alphanumeric);
        let next_ok = !chars.get(i + 18).is_some_and(char::is_ascii_alphanumeric);
        if prev_ok
            && next_ok
            && let Some((&last, prefix17)) = window.split_last()
            && prefix17.iter().all(char::is_ascii_digit)
            && (last.is_ascii_digit() || matches!(last, 'x' | 'X'))
        {
            return true;
        }
    }
    false
}

fn has_email_pattern(lower: &str) -> bool {
    for (idx, _) in lower.match_indices('@') {
        let Some(before) = lower.get(..idx) else {
            continue;
        };
        let Some(after) = lower.get(idx + 1..) else {
            continue;
        };
        let local_ok = before
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'))
            .count()
            >= 1;
        let domain_part: String = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
            .collect();
        if local_ok
            && let Some((host, tld)) = domain_part.rsplit_once('.')
            && !host.is_empty()
            && !host.starts_with('.')
            && tld.len() >= 2
            && tld.chars().all(|c| c.is_ascii_alphabetic())
        {
            return true;
        }
    }
    false
}

fn has_secret_token_pattern(text: &str, lower: &str) -> bool {
    for token in
        text.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | '，' | '。'))
    {
        let t = token.trim();
        if let Some(rest) = t.strip_prefix("sk-")
            && rest.len() >= 12
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            return true;
        }
    }
    for (idx, _) in lower.match_indices("bearer ") {
        let Some(rest) = lower.get(idx + 7..) else {
            continue;
        };
        let tok_len = rest
            .chars()
            .take_while(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | ',' | ';'))
            .count();
        if tok_len >= 12 {
            return true;
        }
    }
    false
}

/// Deterministic, zero-dependency, fail-closed sensitive-content detector guarding promotion to
/// `DisclosureLevel::ShareableProfile`. Rejects PII, credentials, secrecy markers, and sensitive
/// financial/medical/residential/relationship details.
pub fn is_sensitive_for_group_share(text: &str) -> bool {
    let lower = strip_zero_width_lower(text);
    if lower.trim().is_empty() {
        return true;
    }

    // 1. Explicit privacy / secrecy declarations.
    const SECRECY_MARKERS: &[&str] = &[
        "别告诉别人",
        "不要告诉",
        "别在群里",
        "不要在群里",
        "保密",
        "私下说",
        "只告诉你",
        "秘密",
        "私密",
        "secret",
        "don't tell",
        "dont tell",
        "keep it private",
    ];
    if SECRECY_MARKERS.iter().any(|m| lower.contains(m)) {
        return true;
    }

    // 2. PII & credential patterns (phone, CN ID card, bank card, email, tokens, address keywords).
    let has_cn_mobile = has_digit_run_matching(text, |run, prev, next| {
        run.len() == 11
            && run.starts_with('1')
            && matches!(run.as_bytes().get(1), Some(b'3'..=b'9'))
            && !prev.is_some_and(|c| c.is_ascii_alphanumeric())
            && !next.is_some_and(|c| c.is_ascii_alphanumeric())
    });
    if has_cn_mobile {
        return true;
    }
    if has_cn_id_card(text) {
        return true;
    }
    let has_long_card_number = has_digit_run_matching(text, |run, prev, next| {
        (13..=19).contains(&run.len())
            && !prev.is_some_and(|c| c.is_ascii_alphanumeric())
            && !next.is_some_and(|c| c.is_ascii_alphanumeric())
    });
    if has_long_card_number || has_email_pattern(&lower) || has_secret_token_pattern(text, &lower) {
        return true;
    }

    const PII_AND_SENSITIVE_KEYWORDS: &[&str] = &[
        // Credentials & identity/address
        "密码",
        "口令",
        "验证码",
        "银行卡",
        "身份证",
        "手机号",
        "电话号码",
        "微信号",
        "家庭住址",
        "住址",
        "门牌号",
        "小区",
        "楼栋",
        // Finance
        "工资",
        "月薪",
        "年薪",
        "存款",
        "负债",
        "欠债",
        "借钱",
        "贷款",
        "赔钱",
        "裁员",
        // Medical / health
        "病历",
        "确诊",
        "抑郁",
        "焦虑症",
        "住院",
        "就医",
        "体检报告",
        "吃药",
        "手术",
        // Intimate distress / private life changes
        "离婚",
        "分手",
        "出轨",
        "家暴",
        "吵架",
        "搬家",
    ];
    if PII_AND_SENSITIVE_KEYWORDS.iter().any(|k| lower.contains(k)) {
        return true;
    }

    // Room number pattern like "302室" / "1201室" (avoid false-positive on "实验室"/"卧室"/"教室").
    let chars: Vec<char> = lower.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if ch == '室'
            && idx
                .checked_sub(1)
                .and_then(|p| chars.get(p))
                .is_some_and(char::is_ascii_digit)
        {
            return true;
        }
    }

    false
}

/// Determine the effective disclosure level for a memory source (fail-closed).
/// Also serves as the domain-ownership baseline for Phase 4 media memory items.
pub fn effective_disclosure_level(
    scope: &Scope,
    source_kind: &str,
    requested: Option<DisclosureLevel>,
    text: &str,
    is_admin_override: bool,
) -> DisclosureLevel {
    match scope {
        Scope::Group(_) => DisclosureLevel::PublicRoom,
        Scope::OriginalPrivate(_, _) => DisclosureLevel::PrivateStrict,
        Scope::Private(_) => match requested {
            Some(DisclosureLevel::ShareableProfile)
                if (is_admin_override || source_kind == "atom")
                    && !is_sensitive_for_group_share(text) =>
            {
                DisclosureLevel::ShareableProfile
            }
            _ => DisclosureLevel::PrivateStrict,
        },
    }
}

/// Reason why an outbound or gated tool invocation was denied before execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolDenyReason {
    FeatureDisabled,
    SensitiveQuery,
    PrivateMemoryLeak,
}

impl ToolDenyReason {
    pub fn status_str(&self) -> &'static str {
        match self {
            Self::FeatureDisabled => "denied_feature",
            Self::SensitiveQuery => "denied_sensitive",
            Self::PrivateMemoryLeak => "denied_memory_leak",
        }
    }
}

fn strip_control_and_zero_width(text: &str) -> String {
    text.chars()
        .filter(|&c| {
            !matches!(
                c,
                '\x00'..='\x08'
                    | '\x0b'..='\x1f'
                    | '\x7f'..='\u{009f}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2060}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{feff}'
            )
        })
        .collect()
}

fn has_non_safe_email(lower: &str) -> bool {
    const SAFE_DOMAINS: &[&str] = &[
        "example.com",
        "example.org",
        "example.net",
        "test.com",
        "localhost",
        "invalid",
    ];
    for (idx, _) in lower.match_indices('@') {
        let Some(before) = lower.get(..idx) else {
            continue;
        };
        let Some(after) = lower.get(idx + 1..) else {
            continue;
        };
        let local_ok = before
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'))
            .count()
            >= 1;
        let domain_part: String = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
            .collect();
        if local_ok
            && let Some((host, tld)) = domain_part.rsplit_once('.')
            && !host.is_empty()
            && !host.starts_with('.')
            && tld.len() >= 2
            && tld.chars().all(|c| c.is_ascii_alphabetic())
            && !SAFE_DOMAINS.contains(&domain_part.as_str())
        {
            return true;
        }
    }
    false
}

fn has_extended_secret_token(text: &str, lower: &str) -> bool {
    if text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----") {
        return true;
    }
    if has_secret_token_pattern(text, lower) {
        return true;
    }
    for token in text.split(|c: char| {
        c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | '，' | '。' | '(' | ')')
    }) {
        let t = token.trim();
        for prefix in ["sk-", "rk-", "pk-", "sk_", "rk_", "pk_"] {
            if let Some(rest) = t.strip_prefix(prefix)
                && rest.len() >= 8
                && rest
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            {
                return true;
            }
        }
        for prefix in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
            if let Some(rest) = t.strip_prefix(prefix)
                && rest.len() >= 20
                && rest.chars().all(|c| c.is_ascii_alphanumeric())
            {
                return true;
            }
        }
        for prefix in ["xoxb-", "xoxa-", "xoxp-", "xoxr-", "xoxs-"] {
            if let Some(rest) = t.strip_prefix(prefix)
                && rest.len() >= 10
                && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            {
                return true;
            }
        }
        if let Some(rest) = t.strip_prefix("AKIA")
            && rest.len() == 16
            && rest
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        {
            return true;
        }
        if let Some(rest) = t.strip_prefix("AIza")
            && rest.len() >= 20
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            return true;
        }
        // JWT eyJ... . eyJ... . ...
        if t.starts_with("eyJ") {
            let parts: Vec<&str> = t.split('.').collect();
            if parts.len() == 3
                && parts.iter().all(|p| {
                    p.len() >= 6
                        && p.chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                })
            {
                return true;
            }
        }
    }
    for (idx, _) in lower.match_indices("bearer ") {
        let Some(rest) = lower.get(idx + 7..) else {
            continue;
        };
        let tok_len = rest
            .chars()
            .take_while(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '-' | '+' | '/')
            })
            .count();
        if tok_len >= 8 {
            return true;
        }
    }
    false
}

fn is_placeholder_value(val: &str) -> bool {
    let trimmed = val.trim().trim_matches(|c| c == '"' || c == '\'');
    let low = trimmed.to_ascii_lowercase();
    if trimmed.is_empty() {
        return true;
    }
    if (trimmed.starts_with('<') && trimmed.ends_with('>'))
        || (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with("${") && trimmed.ends_with('}'))
        || trimmed.starts_with('$')
    {
        return true;
    }
    if trimmed.chars().all(|c| c == 'x' || c == 'X') && trimmed.len() >= 3 {
        return true;
    }
    if trimmed.chars().all(|c| c == '*') && trimmed.len() >= 3 {
        return true;
    }
    if trimmed.chars().all(|c| c == '.') && trimmed.len() >= 3 {
        return true;
    }
    matches!(low.as_str(), "redacted" | "changeme")
        || low.starts_with("your")
        || low.starts_with("example")
        || low.starts_with("placeholder")
        || low.starts_with("os.environ")
        || low.starts_with("getenv")
}

fn has_credential_or_labeled_personal_assignment(lower: &str) -> bool {
    const CRED_KEYS: &[&str] = &[
        "api_key",
        "api-key",
        "api key",
        "access_token",
        "access-token",
        "auth_token",
        "auth-token",
        "client_secret",
        "client-secret",
        "private_key",
        "secret_key",
        "password",
        "passwd",
        "secret",
        "token",
        "密码",
        "口令",
        "密钥",
        "令牌",
    ];
    const PERSONAL_KEYS: &[&str] = &[
        "身份证号",
        "身份证号码",
        "身份证",
        "护照号",
        "护照号码",
        "护照",
        "证件号",
        "证件号码",
        "银行卡号",
        "银行卡",
        "手机号",
        "手机号码",
        "联系电话",
        "电话号码",
        "家庭住址",
        "收货地址",
        "住址",
    ];

    for key in CRED_KEYS.iter().chain(PERSONAL_KEYS.iter()) {
        let is_ascii_key = key.is_ascii();
        let mut search_from = 0;
        while let Some(rel) = lower.get(search_from..).and_then(|s| s.find(key)) {
            let start = search_from + rel;
            let end = start + key.len();
            search_from = end;
            if is_ascii_key && start > 0 {
                let prev = lower
                    .get(..start)
                    .and_then(|s| s.chars().next_back())
                    .unwrap_or(' ');
                if prev.is_ascii_alphanumeric() || prev == '_' {
                    continue;
                }
            }
            let after = lower.get(end..).unwrap_or("").trim_start();
            let sep_rest = if let Some(r) = after.strip_prefix('=') {
                Some(r)
            } else if let Some(r) = after.strip_prefix(':') {
                Some(r)
            } else if let Some(r) = after.strip_prefix('：') {
                Some(r)
            } else if let Some(r) = after.strip_prefix('是') {
                Some(r)
            } else if let Some(r) = after.strip_prefix('为') {
                Some(r)
            } else if let Some(r) = after.strip_prefix("is")
                && r.chars().next().is_some_and(char::is_whitespace)
            {
                Some(r)
            } else {
                None
            };
            let Some(rest) = sep_rest else {
                continue;
            };
            let val: String = rest
                .trim_start()
                .chars()
                .take_while(|c| !c.is_whitespace() && !matches!(c, ',' | '，' | ';' | '；'))
                .collect();
            let min_len = if PERSONAL_KEYS.contains(key) { 4 } else { 3 };
            if val.chars().count() >= min_len && !is_placeholder_value(&val) {
                return true;
            }
        }
    }
    false
}

fn has_spaced_card_number(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while let Some(&ch) = chars.get(i) {
        if ch.is_ascii_digit() {
            let prev_ok = i == 0 || !chars.get(i - 1).is_some_and(char::is_ascii_digit);
            if prev_ok {
                let mut digits = 0usize;
                let mut j = i;
                while let Some(&cj) = chars.get(j) {
                    if cj.is_ascii_digit() {
                        digits += 1;
                        j += 1;
                    } else if matches!(cj, ' ' | '-')
                        && chars.get(j + 1).is_some_and(char::is_ascii_digit)
                    {
                        j += 1;
                    } else {
                        break;
                    }
                }
                let next_ok = !chars.get(j).is_some_and(char::is_ascii_digit);
                if next_ok && (16..=19).contains(&digits) {
                    return true;
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    false
}

fn has_cn_or_en_street_address(text: &str) -> bool {
    const CN_ADMIN_MARKERS: &[&str] = &[
        "省", "市", "区", "县", "镇", "乡", "街道", "路", "街", "巷", "村", "社区",
    ];
    const CN_UNIT_SUFFIXES: &[&str] = &["号", "弄", "栋", "单元", "室", "楼"];
    for marker in CN_ADMIN_MARKERS {
        let mut from = 0;
        while let Some(rel) = text.get(from..).and_then(|s| s.find(marker)) {
            let start = from + rel;
            let end = start + marker.len();
            from = end;
            // Require >= 2 CJK chars before the administrative marker.
            let prefix_cjk = text
                .get(..start)
                .unwrap_or("")
                .chars()
                .rev()
                .take(2)
                .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
                .count();
            if prefix_cjk < 2 {
                continue;
            }
            let tail: String = text
                .get(end..)
                .unwrap_or("")
                .chars()
                .take_while(|&c| c != '\r' && c != '\n')
                .take(28)
                .collect();
            let tail_chars: Vec<char> = tail.chars().collect();
            let mut idx = 0;
            while let Some(&tc) = tail_chars.get(idx) {
                if tc.is_ascii_digit() {
                    let d_start = idx;
                    while tail_chars.get(idx).is_some_and(char::is_ascii_digit) {
                        idx += 1;
                    }
                    let d_len = idx - d_start;
                    if (1..=6).contains(&d_len) {
                        let rest: String =
                            tail_chars.get(idx..).unwrap_or_default().iter().collect();
                        if CN_UNIT_SUFFIXES.iter().any(|s| rest.starts_with(s)) {
                            return true;
                        }
                    }
                } else {
                    idx += 1;
                }
            }
        }
    }

    // English street address: `<1..6 digits> <name> (Street|St|Road|Rd|Avenue|Ave|Lane|Ln|Drive|Dr|Boulevard|Blvd)`
    const EN_SUFFIXES: &[&str] = &[
        "street",
        "st",
        "road",
        "rd",
        "avenue",
        "ave",
        "lane",
        "ln",
        "drive",
        "dr",
        "boulevard",
        "blvd",
    ];
    let tokens: Vec<&str> = text.split_whitespace().collect();
    for (i, token) in tokens.iter().enumerate() {
        let num = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if (1..=6).contains(&num.len()) && num.chars().all(|c| c.is_ascii_digit()) {
            let max_end = (i + 6).min(tokens.len());
            for tok in tokens.iter().take(max_end).skip(i + 2) {
                let clean = tok
                    .trim_matches(|c: char| !c.is_ascii_alphabetic())
                    .to_ascii_lowercase();
                if EN_SUFFIXES.contains(&clean.as_str()) {
                    return true;
                }
            }
        }
    }
    false
}

/// Deterministic outbound-query sensitivity filter (zero regex crate, fail-closed).
/// Blocks credentials/secrets, personal identifiers (phone/ID/card/email/street address), and
/// explicit secrecy declarations while avoiding false positives on ordinary public searches
/// (such as "最低工资标准" or "抑郁症科普").
pub fn is_sensitive_external_query(text: &str) -> bool {
    let cleaned = strip_control_and_zero_width(text);
    let lower: String = cleaned.chars().flat_map(char::to_lowercase).collect();
    if lower.trim().is_empty() {
        return false;
    }

    const SECRECY_MARKERS: &[&str] = &[
        "别告诉别人",
        "不要告诉",
        "别在群里",
        "不要在群里",
        "保密",
        "私下说",
        "只告诉你",
        "秘密",
        "私密",
        "keep it private",
    ];
    if SECRECY_MARKERS.iter().any(|m| lower.contains(m)) {
        return true;
    }
    if has_extended_secret_token(&cleaned, &lower)
        || has_credential_or_labeled_personal_assignment(&lower)
    {
        return true;
    }
    // CN mobile (11 digits starting 1[3-9], optional +86 / 86- handled by digit boundary).
    let has_cn_mobile = has_digit_run_matching(&cleaned, |run, prev, next| {
        let digits = run
            .strip_prefix("86")
            .filter(|r| r.len() == 11)
            .unwrap_or(run);
        digits.len() == 11
            && digits.starts_with('1')
            && matches!(digits.as_bytes().get(1), Some(b'3'..=b'9'))
            && !prev.is_some_and(|c| c.is_ascii_digit())
            && !next.is_some_and(|c| c.is_ascii_digit())
    });
    if has_cn_mobile || has_cn_id_card(&cleaned) || has_spaced_card_number(&cleaned) {
        return true;
    }
    if has_non_safe_email(&lower) || has_cn_or_en_street_address(&cleaned) {
        return true;
    }
    false
}

fn memory_norm(value: &str) -> String {
    strip_control_and_zero_width(value)
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

fn memory_search_text(value: &str) -> String {
    strip_control_and_zero_width(value)
        .chars()
        .flat_map(char::to_lowercase)
        .collect()
}

fn is_alnum_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '@' | '.' | '+' | '-')
}

fn extract_alnum_tokens_with_spans(text: &str) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        if is_alnum_token_char(ch) {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(s) = start.take()
            && let Some(tok) = text.get(s..idx)
            && tok.len() >= 6
        {
            out.push((s, idx, tok.to_owned()));
        }
    }
    if let Some(s) = start
        && let Some(tok) = text.get(s..)
        && tok.len() >= 6
    {
        out.push((s, text.len(), tok.to_owned()));
    }
    out
}

fn is_non_word_gap(gap: &str) -> bool {
    !gap.is_empty() && gap.chars().all(|c| !c.is_alphanumeric() && c != '_')
}

fn tokens_form_phrase(q_text: &str, first: &str, second: &str) -> bool {
    let mut from = 0;
    while let Some(rel) = q_text.get(from..).and_then(|s| s.find(first)) {
        let start = from + rel;
        let end = start + first.len();
        from = end;
        let left_ok = start == 0
            || !q_text
                .get(..start)
                .and_then(|s| s.chars().next_back())
                .is_some_and(is_alnum_token_char);
        if !left_ok {
            continue;
        }
        let Some(after) = q_text.get(end..) else {
            continue;
        };
        let gap_bytes: usize = after
            .chars()
            .take_while(|c| !c.is_alphanumeric() && *c != '_')
            .map(char::len_utf8)
            .sum();
        let Some(rest) = after.get(gap_bytes..) else {
            continue;
        };
        if let Some(after_second) = rest.strip_prefix(second) {
            let right_ok = after_second
                .chars()
                .next()
                .is_none_or(|c| !is_alnum_token_char(c));
            if right_ok {
                return true;
            }
        }
    }
    false
}

/// Deterministic detector preventing outbound queries from echoing private memory content.
/// Mirrors `silian_search/privacy.py::query_matches_memory` in pure Rust:
/// - Whole normalized memory (>= 6 chars) contained in normalized query;
/// - Long alphanumeric/identifier token (>= 12 chars) shared;
/// - Adjacent token pair (each >= 6 chars, combined >= 16 chars, separated only by punctuation/space)
///   forming an adjacent phrase in both memory and query;
/// - Any contiguous 8-char CJK substring of memory appearing in normalized query.
pub fn query_matches_private_memory(query: &str, private_memories: &[&str]) -> bool {
    query_matches_unmentioned_private_memory(query, private_memories, &[])
}

/// Like [`query_matches_private_memory`], but subtracts phrases/tokens explicitly written by the
/// speaker in `allowed_turn_texts` (the current turn's presented user messages) so ordinary
/// follow-up public searches in private chats do not false-positive against prior chat turns.
/// Credentials, PII, addresses, and secrecy declarations are STILL unconditionally blocked by
/// [`is_sensitive_external_query`] before this check runs.
pub fn query_matches_unmentioned_private_memory(
    query: &str,
    private_memories: &[&str],
    allowed_turn_texts: &[&str],
) -> bool {
    let q_norm = memory_norm(query);
    if q_norm.is_empty() || private_memories.is_empty() {
        return false;
    }
    let q_text = memory_search_text(query);
    let presented_norm: String = allowed_turn_texts
        .iter()
        .map(|s| memory_norm(s))
        .collect::<Vec<_>>()
        .join(" ");
    let presented_text: String = allowed_turn_texts
        .iter()
        .map(|s| memory_search_text(s))
        .collect::<Vec<_>>()
        .join(" ");

    for mem in private_memories {
        let m_norm = memory_norm(mem);
        if m_norm.chars().count() < 6 {
            continue;
        }
        if q_norm.contains(&m_norm) && !presented_norm.contains(&m_norm) {
            return true;
        }
        let m_text = memory_search_text(mem);
        let spans = extract_alnum_tokens_with_spans(&m_text);
        let matched: Vec<&str> = spans
            .iter()
            .filter(|(_, _, tok)| q_norm.contains(tok.as_str()))
            .map(|(_, _, tok)| tok.as_str())
            .collect();
        if matched
            .iter()
            .any(|tok| tok.len() >= 12 && !presented_norm.contains(tok))
        {
            return true;
        }
        for pair in spans.windows(2) {
            let [(_, end1, first), (start2, _, second)] = pair else {
                continue;
            };
            let Some(gap) = m_text.get(*end1..*start2) else {
                continue;
            };
            if is_non_word_gap(gap)
                && first.len() + second.len() >= 16
                && matched.contains(&first.as_str())
                && matched.contains(&second.as_str())
                && tokens_form_phrase(&q_text, first, second)
                && !tokens_form_phrase(&presented_text, first, second)
            {
                return true;
            }
        }
        // Contiguous CJK runs >= 8 chars.
        let mut cjk_run: Vec<char> = Vec::new();
        for ch in m_norm.chars().chain(std::iter::once(' ')) {
            if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
                cjk_run.push(ch);
            } else {
                if cjk_run.len() >= 8 {
                    for w in cjk_run.windows(8) {
                        let sub: String = w.iter().collect();
                        if q_norm.contains(&sub) && !presented_norm.contains(&sub) {
                            return true;
                        }
                    }
                }
                cjk_run.clear();
            }
        }
    }
    false
}

/// Uniform tool invocation privacy gate executed by `ToolRegistry` before any `Tool::execute`.
pub fn check_tool_privacy_gate(
    side_effect: SideEffectClass,
    allow_private_input: bool,
    feature_enabled: bool,
    arg_texts: &[&str],
    private_memories: &[&str],
) -> Result<(), ToolDenyReason> {
    check_tool_privacy_gate_with_presented(
        side_effect,
        allow_private_input,
        feature_enabled,
        arg_texts,
        private_memories,
        &[],
    )
}

/// Privacy gate with current-turn `presented_texts` subtraction for non-sensitive public follow-ups.
pub fn check_tool_privacy_gate_with_presented(
    side_effect: SideEffectClass,
    allow_private_input: bool,
    feature_enabled: bool,
    arg_texts: &[&str],
    private_memories: &[&str],
    presented_texts: &[&str],
) -> Result<(), ToolDenyReason> {
    if !feature_enabled {
        return Err(ToolDenyReason::FeatureDisabled);
    }
    match side_effect {
        SideEffectClass::ReadOnlyLocal => Ok(()),
        SideEffectClass::ReadOnlyExternal | SideEffectClass::ExternalWrite => {
            if allow_private_input {
                return Ok(());
            }
            for s in arg_texts {
                if is_sensitive_external_query(s) {
                    return Err(ToolDenyReason::SensitiveQuery);
                }
                if query_matches_unmentioned_private_memory(s, private_memories, presented_texts) {
                    return Err(ToolDenyReason::PrivateMemoryLeak);
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_filter_blocks_pii_secrecy_and_sensitive_life_items() {
        assert!(!is_sensitive_for_group_share("希望被叫小北"));
        assert!(!is_sensitive_for_group_share("平时喜欢喝冰美式"));
        assert!(!is_sensitive_for_group_share(
            "周末喜欢打羽毛球和看科幻电影"
        ));
        assert!(!is_sensitive_for_group_share("在实验室写 Rust 代码"));

        for sensitive in [
            "手机号 13800138000",
            "联系我 13912345678 吧",
            "身份证 11010119900101123X",
            "银行卡 6222021234567890123",
            "邮箱 alice@example.com",
            "token sk-abcdefghij1234567890",
            "月薪 3 万",
            "最近确诊抑郁在吃药",
            "这周要搬家，原委 A17，先别在群里说",
            "住在翠湖小区3号楼402室",
            "这是秘密不要告诉别人",
        ] {
            assert!(
                is_sensitive_for_group_share(sensitive),
                "expected sensitive: {sensitive}"
            );
        }
    }

    #[test]
    fn effective_disclosure_fail_closed_rules() {
        let priv_scope = Scope::Private("person:a".into());
        let orig_priv = Scope::OriginalPrivate("person:a".into(), ConversationId("dm-a".into()));
        let group_scope = Scope::Group(ConversationId("g1".into()));

        // Default private is PrivateStrict
        assert_eq!(
            effective_disclosure_level(&priv_scope, "atom", None, "喜欢喝冰美式", false),
            DisclosureLevel::PrivateStrict
        );
        // Safe atom requested ShareableProfile -> allowed
        assert_eq!(
            effective_disclosure_level(
                &priv_scope,
                "atom",
                Some(DisclosureLevel::ShareableProfile),
                "喜欢喝冰美式",
                false
            ),
            DisclosureLevel::ShareableProfile
        );
        // Raw message cannot auto-promote without admin override
        assert_eq!(
            effective_disclosure_level(
                &priv_scope,
                "message",
                Some(DisclosureLevel::ShareableProfile),
                "喜欢喝冰美式",
                false
            ),
            DisclosureLevel::PrivateStrict
        );
        // Admin override on safe message -> allowed
        assert_eq!(
            effective_disclosure_level(
                &priv_scope,
                "message",
                Some(DisclosureLevel::ShareableProfile),
                "喜欢喝冰美式",
                true
            ),
            DisclosureLevel::ShareableProfile
        );
        // Sensitive text -> ALWAYS PrivateStrict even with admin override
        assert_eq!(
            effective_disclosure_level(
                &priv_scope,
                "atom",
                Some(DisclosureLevel::ShareableProfile),
                "手机 13800138000",
                true
            ),
            DisclosureLevel::PrivateStrict
        );
        // OriginalPrivate -> NEVER ShareableProfile
        assert_eq!(
            effective_disclosure_level(
                &orig_priv,
                "atom",
                Some(DisclosureLevel::ShareableProfile),
                "喜欢喝冰美式",
                true
            ),
            DisclosureLevel::PrivateStrict
        );
        // Group -> PublicRoom
        assert_eq!(
            effective_disclosure_level(&group_scope, "message", None, "大家好", false),
            DisclosureLevel::PublicRoom
        );
    }

    #[test]
    fn external_query_privacy_gate_blocks_secrets_pii_memory_and_allows_public() {
        // Ordinary public queries (even containing words like 工资/抑郁/搬家) MUST NOT false-positive.
        for public_q in [
            "2026北京最低工资标准",
            "抑郁症科普 正规三甲医院",
            "Rust 1.85 release notes",
            "联系客服 example@example.com 怎么写",
            "api_key=<YOUR_API_KEY> 配置示例",
        ] {
            assert!(
                !is_sensitive_external_query(public_q),
                "unexpected false positive: {public_q}"
            );
        }

        // Credentials, PII, addresses, and secrecy markers MUST be blocked.
        for bad_q in [
            "手机号 13800138000",
            "+86 13912345678 归属地",
            "11010119900101123X",
            "6222 0212 3456 7890 123",
            "alice@realcompany.cn",
            "sk-abcdefgh12345678",
            "Bearer abcdef1234567890",
            "password=hunter2",
            "北京市海淀区中关村大街18号",
            "123 Main Street",
            "别告诉别人这件事怎么查",
        ] {
            assert!(
                is_sensitive_external_query(bad_q),
                "expected sensitive block: {bad_q}"
            );
        }

        // Private memory echo detection.
        let mems = [
            "家里有急事代号 K902 回老家处理一周",
            "内部项目代号 project-alpha-998120 进度",
            "custom-server staging-alpha-9 凭证",
        ];
        assert!(query_matches_private_memory(
            "帮我查一下这两天要回老家处理一周要注意什么",
            &["家里有急事代号 K902 这两天要回老家处理一周"]
        ));
        assert!(query_matches_private_memory(
            "搜索 project-alpha-998120 资料",
            &mems
        ));
        assert!(query_matches_private_memory(
            "custom-server staging-alpha-9 文档",
            &mems
        ));
        assert!(!query_matches_private_memory("2026北京最低工资标准", &mems));

        // Uniform check_tool_privacy_gate.
        assert_eq!(
            check_tool_privacy_gate(
                SideEffectClass::ReadOnlyExternal,
                false,
                false,
                &["Rust 1.85"],
                &mems
            ),
            Err(ToolDenyReason::FeatureDisabled)
        );
        assert_eq!(
            check_tool_privacy_gate(
                SideEffectClass::ReadOnlyExternal,
                false,
                true,
                &["13800138000"],
                &mems
            ),
            Err(ToolDenyReason::SensitiveQuery)
        );
        assert_eq!(
            check_tool_privacy_gate(
                SideEffectClass::ReadOnlyExternal,
                false,
                true,
                &["project-alpha-998120"],
                &mems
            ),
            Err(ToolDenyReason::PrivateMemoryLeak)
        );
        assert_eq!(
            check_tool_privacy_gate(
                SideEffectClass::ReadOnlyExternal,
                false,
                true,
                &["2026北京最低工资标准"],
                &mems
            ),
            Ok(())
        );
    }
}
