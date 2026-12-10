//! Persona-neutral pure domain rules for Phase D (`life-parity-and-group-gate` · v18):
//! - Physiological hunger curve & meal activity classification
//! - Two-stage meal planning (natural taste sentence -> strict validated dish JSON + fallback)
//! - 07:30 loose daily intentions (timetable-free validation + deterministic fallback)
//! - Yesterday ledger-grounded diary & highlights (+ deterministic fallback)
//! - Concise L4 projection helpers (strictly dynamic layer; zero persona/city/account hardcoding)

use crate::{
    local_day, local_hour,
    rhythm::{ActivityTemplate, LifeProfile, WorldLifeState},
    sleep::deterministic_u64,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

/// Minimum cooldown after a planned meal before another meal can be planned while not hungry
/// (`hunger_before_bp == 0`).
pub const MEAL_NOT_HUNGRY_COOLDOWN_MS: i64 = 2 * HOUR_MS;

/// Returns true if a meal activity block should run meal planning:
/// - Never plan the same `meal_key` (`breakfast` / `lunch` / `dinner`) twice on the same `local_date`.
/// - Never re-trigger meal planning when `hunger_before_bp == 0` and a meal was already planned
///   within `MEAL_NOT_HUNGRY_COOLDOWN_MS`.
pub fn should_plan_meal_slot(
    slot_already_planned_today: bool,
    hunger_before_bp: u16,
    last_planned_meal_at_ms: Option<i64>,
    now_ms: i64,
) -> bool {
    if slot_already_planned_today {
        return false;
    }
    if hunger_before_bp == 0
        && let Some(prev) = last_planned_meal_at_ms
    {
        let elapsed = now_ms.saturating_sub(prev);
        if (0..MEAL_NOT_HUNGRY_COOLDOWN_MS).contains(&elapsed) {
            return false;
        }
    }
    true
}

/// Returns true if an activity template represents a meal/eating block.
pub fn is_meal_affordance(affordance: &str, template_id: Option<&str>) -> bool {
    let aff = affordance.trim().to_ascii_lowercase();
    if matches!(
        aff.as_str(),
        "eat" | "meal" | "meal_out" | "dining" | "cook"
    ) {
        return true;
    }
    template_id.is_some_and(|tid| tid.to_ascii_lowercase().contains("meal"))
}

/// Local minute of day (`0..=1439`).
pub fn local_minute_of_day(now_ms: i64, tz_offset_ms: i64) -> u16 {
    let local_ms = now_ms.saturating_add(tz_offset_ms).rem_euclid(DAY_MS);
    ((local_ms / 60_000) as u16).min(1439)
}

/// Format local `HH:MM`.
pub fn format_local_hhmm(now_ms: i64, tz_offset_ms: i64) -> String {
    let mins = local_minute_of_day(now_ms, tz_offset_ms);
    format!("{:02}:{:02}", mins / 60, mins % 60)
}

/// Format yesterday's local ISO date (`YYYY-MM-DD`).
pub fn format_yesterday_iso_date(now_ms: i64, tz_offset_ms: i64) -> String {
    let yesterday_day = local_day(now_ms, tz_offset_ms) - 1;
    let (y, m, d) = crate::rhythm::civil_date_from_days(yesterday_day);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Compute physiological hunger in basis points (`0..=10000`).
/// - 3 hours grace period after a meal (`0 bp`), then linear climb `2000 bp / hour` up to `10000 bp`.
/// - When no meal has been recorded yet, estimate from awake time (`6500 + min(3000, hours_awake * 300)`).
/// - Capped at `5500 bp` while sleeping so sleep is never distorted into extreme starvation.
pub fn compute_hunger_bp(
    now_ms: i64,
    last_meal_at_ms: Option<i64>,
    last_wake_ms: Option<i64>,
    tz_offset_ms: i64,
    is_sleeping: bool,
) -> u16 {
    let raw = if let Some(last_meal) = last_meal_at_ms {
        let hours_since = (now_ms.saturating_sub(last_meal).max(0) as f64) / (HOUR_MS as f64);
        if hours_since <= 3.0 {
            0.0
        } else {
            ((hours_since - 3.0) * 2000.0).clamp(0.0, 10_000.0)
        }
    } else {
        let hours_awake = if let Some(wake) = last_wake_ms {
            (now_ms.saturating_sub(wake).max(0) as f64) / (HOUR_MS as f64)
        } else {
            let mins = local_minute_of_day(now_ms, tz_offset_ms);
            ((f64::from(mins) / 60.0) - 7.0).max(0.0)
        };
        (6500.0 + (hours_awake * 300.0).min(3000.0)).clamp(0.0, 10_000.0)
    };
    let capped = if is_sleeping { raw.min(5500.0) } else { raw };
    capped.round().clamp(0.0, 10_000.0) as u16
}

/// Format a concise natural L4 hunger/meal note only when notable.
pub fn format_hunger_label(state: &WorldLifeState, now_ms: i64) -> Option<String> {
    if let (Some(dish), Some(meal_at)) = (&state.last_meal_dish, state.last_meal_at_ms)
        && !dish.trim().is_empty()
        && now_ms.saturating_sub(meal_at) <= 2 * HOUR_MS
    {
        return Some(format!("刚吃过「{}」", dish.trim()));
    }
    if state.sleep.phase.is_sleeping_like() {
        return None;
    }
    if state.hunger_bp >= 7500 {
        Some("肚子挺饿了，该找点东西吃了".into())
    } else if state.hunger_bp >= 5500 {
        Some("有点饿了，想着待会儿吃点什么".into())
    } else {
        None
    }
}

// ---------- Two-Stage Meal Planning ----------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MealDish {
    pub name: String,
    pub description: String,
    pub kind: String, // "homemade" | "takeout" | "simple"
}

pub fn meal_key_for_hour(hour: u8) -> &'static str {
    if hour < 10 {
        "breakfast"
    } else if hour < 15 {
        "lunch"
    } else {
        "dinner"
    }
}

pub fn meal_label_for_key(key: &str) -> &'static str {
    match key {
        "breakfast" => "早饭",
        "lunch" => "午饭",
        _ => "晚饭",
    }
}

fn clean_single_line(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

pub fn normalize_dish_name(raw: &str) -> String {
    let cleaned = clean_single_line(raw, 64).to_lowercase();
    let stripped = cleaned
        .split_once('：')
        .or_else(|| cleaned.split_once(':'))
        .map(|(prefix, rest)| {
            if prefix.chars().count() <= 4 && !rest.trim().is_empty() {
                rest
            } else {
                cleaned.as_str()
            }
        })
        .unwrap_or(cleaned.as_str());
    stripped
        .chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '，' | '。'
                        | '！'
                        | '？'
                        | '、'
                        | '“'
                        | '”'
                        | '‘'
                        | '’'
                        | '《'
                        | '》'
                        | '"'
                        | '\''
                )
        })
        .collect()
}

/// Strip inline `<think>`/`<thought>`/`<reasoning>` blocks (closed or unclosed, case-insensitive)
/// without bare slicing or panicking.
fn strip_think_blocks(raw: &str) -> String {
    const TAGS: [(&str, &str); 3] = [
        ("<think>", "</think>"),
        ("<thought>", "</thought>"),
        ("<reasoning>", "</reasoning>"),
    ];
    let lower = raw.to_ascii_lowercase();
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;
    while let Some(rest_lower) = lower.get(cursor..) {
        let mut next_match: Option<(usize, &str, &str)> = None;
        for &(open, close) in &TAGS {
            if let Some(rel_pos) = rest_lower.find(open) {
                let abs_pos = cursor.saturating_add(rel_pos);
                if next_match.is_none_or(|(best, _, _)| abs_pos < best) {
                    next_match = Some((abs_pos, open, close));
                }
            }
        }
        let Some((open_pos, open, close)) = next_match else {
            if let Some(tail) = raw.get(cursor..) {
                out.push_str(tail);
            }
            break;
        };
        if let Some(before) = raw.get(cursor..open_pos) {
            out.push_str(before);
        }
        let after_open = open_pos.saturating_add(open.len());
        let Some(after_lower) = lower.get(after_open..) else {
            break;
        };
        if let Some(rel_close) = after_lower.find(close) {
            cursor = after_open
                .saturating_add(rel_close)
                .saturating_add(close.len());
        } else {
            // Unclosed reasoning block (e.g. truncated mid-reasoning): drop the unfinished thought.
            break;
        }
    }
    out.trim().to_owned()
}

pub fn clean_taste_text(raw: &str) -> Option<String> {
    let stripped = strip_think_blocks(raw);
    let text = clean_single_line(&stripped, 240);
    if text.is_empty() {
        return None;
    }
    let lower = text.to_lowercase();
    for forbidden in ["主人", "owner", "用户"] {
        if lower.contains(forbidden) {
            return None;
        }
    }
    Some(text)
}

pub fn build_meal_taste_prompts(
    display_name: &str,
    meal_label: &str,
    local_hhmm: &str,
    weather: &str,
    hunger_bp: u16,
    recent_meals: &[String],
) -> (String, String) {
    let name = if display_name.trim().is_empty() {
        "你"
    } else {
        display_name.trim()
    };
    let sys = format!(
        "你是{name}。用一两句自然语言说说这一顿想吃什么口味、哪一类饮食，结合时间、天气、饿不饿和最近几顿。\
不要输出 JSON，不要列字段，不要解释规则。不要默认把剩菜热一热，也不要连续重复最近吃过的。"
    );
    let recent = if recent_meals.is_empty() {
        "没有记录".to_owned()
    } else {
        recent_meals
            .iter()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .join("、")
    };
    let hunger_pct = hunger_bp / 100;
    let w = if weather.trim().is_empty() {
        "未知"
    } else {
        weather.trim()
    };
    let usr = format!(
        "这一顿：{meal_label}（{local_hhmm}）。\n\
天气：{w}；饥饿感：{hunger_pct}/100。\n\
最近吃过：{recent}。\n\
用你自己的话直接说这顿想吃什么口味/哪一类，像跟人讲话；不要列清单。最近如果有重复，就换个方向。"
    );
    (sys, usr)
}

pub fn build_meal_dish_prompts(
    display_name: &str,
    taste_text: &str,
    meal_label: &str,
    local_hhmm: &str,
    weather: &str,
    hunger_bp: u16,
    recent_meals: &[String],
) -> (String, String) {
    let name = if display_name.trim().is_empty() {
        "她"
    } else {
        display_name.trim()
    };
    let sys = format!(
        "你是严格的饮食执行 subLLM。先理解{name}那句自然语言里的口味和饮食种类，再生成这一顿具体吃什么。\
输出必须是 JSON，不要解释：\
{{\"dish\":\"具体菜名/一餐名，2-24字\",\"description\":\"一句做法或口感，最多60字\",\"kind\":\"homemade/takeout/simple 之一\"}}。\
不要重复最近吃过的菜；不要生成“剩菜”“剩饭”；不要编造稀有食材、具体餐厅或外卖库存；用普通家庭或普通外食能做到的。"
    );
    let recent = if recent_meals.is_empty() {
        "没有记录".to_owned()
    } else {
        recent_meals
            .iter()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .join("、")
    };
    let hunger_pct = hunger_bp / 100;
    let w = if weather.trim().is_empty() {
        "未知"
    } else {
        weather.trim()
    };
    let usr = format!(
        "这一顿：{meal_label}（{local_hhmm}）。\n\
天气：{w}；饥饿感：{hunger_pct}/100。\n\
{name}刚刚说：\"{taste_text}\"\n\
最近吃过：{recent}。\n\
先理解这句话里的口味/种类，再给出一个具体的一餐名。不要重复最近吃过的；不要生成剩菜/剩饭。"
    );
    (sys, usr)
}

fn extract_json_slice(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .unwrap_or(trimmed);
    let stripped = stripped.strip_suffix("```").unwrap_or(stripped).trim();
    let start = stripped.find(['{', '['])?;
    let end = stripped.rfind(['}', ']'])?;
    if end < start {
        return None;
    }
    stripped.get(start..=end)
}

fn extract_json_object_slice(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .unwrap_or(trimmed);
    let stripped = stripped.strip_suffix("```").unwrap_or(stripped).trim();
    let start = stripped.find('{')?;
    let end = stripped.rfind('}')?;
    if end < start {
        return None;
    }
    stripped.get(start..=end)
}

pub fn parse_meal_dish(raw: &str, recent_meals: &[String]) -> Option<MealDish> {
    let cleaned_raw = strip_think_blocks(raw);
    let json_str = extract_json_object_slice(&cleaned_raw)?;
    let val: Value = serde_json::from_str(json_str).ok()?;
    let obj = val.as_object()?;
    let raw_name = obj
        .get("dish")
        .or_else(|| obj.get("name"))
        .or_else(|| obj.get("dish_name"))
        .and_then(Value::as_str)?;
    let raw_desc = obj
        .get("description")
        .or_else(|| obj.get("desc"))
        .and_then(Value::as_str)?;
    let raw_kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("homemade");

    let name = clean_single_line(raw_name, 30);
    let description = clean_single_line(raw_desc, 80);
    if name.chars().count() < 2 || description.is_empty() {
        return None;
    }
    for vague in ["随便", "看情况", "不知道", "吃什么", "剩菜", "剩饭"] {
        if name.contains(vague) || description.contains("剩菜") || description.contains("剩饭")
        {
            return None;
        }
    }
    let norm = normalize_dish_name(&name);
    if recent_meals.iter().any(|r| normalize_dish_name(r) == norm) {
        return None;
    }
    let kind_norm = raw_kind.trim().to_ascii_lowercase();
    let kind = match kind_norm.as_str() {
        "homemade" | "takeout" | "simple" => kind_norm,
        "home" | "cook" => "homemade".into(),
        "delivery" | "dine_out" | "eat_out" => "takeout".into(),
        "light" => "simple".into(),
        _ => "homemade".into(),
    };
    Some(MealDish {
        name,
        description,
        kind,
    })
}

pub fn fallback_taste_text(meal_key: &str, weather: &str, hunger_bp: u16) -> String {
    let cold = ["雨", "雪", "冷", "降温"]
        .iter()
        .any(|w| weather.contains(w));
    let hot = ["热", "闷", "高温"].iter().any(|w| weather.contains(w));
    let mut text = if cold {
        "天有点凉，想吃点热乎带汤的。".to_owned()
    } else if hot {
        "天有点热，想吃清淡点、不油腻的。".to_owned()
    } else {
        match meal_key {
            "breakfast" => "想喝点热的，清淡一点，简单吃一口就好。".to_owned(),
            "lunch" => "想吃点咸鲜的家常饭，正常分量。".to_owned(),
            _ => "想喝口热汤，配点家常菜。".to_owned(),
        }
    };
    if hunger_bp >= 7500 {
        text.push_str("肚子挺饿了，分量要够。");
    } else if hunger_bp < 3500 {
        text.push_str("还不太饿，简单一点。");
    }
    text
}

pub fn fallback_meal_dish(meal_key: &str, recent_meals: &[String], seed: &str) -> MealDish {
    const BREAKFAST: &[(&str, &str, &str)] = &[
        (
            "小米粥配煎蛋",
            "小米粥熬得稠一点，配一个边缘焦脆的煎蛋。",
            "homemade",
        ),
        (
            "豆浆和热包子",
            "豆浆配刚蒸好的包子，简单但热乎。",
            "takeout",
        ),
        ("鸡蛋面", "清汤面卧一个蛋，撒点葱花。", "homemade"),
        ("热牛奶和燕麦", "牛奶煮燕麦，放一点蜂蜜。", "simple"),
        ("清汤小馄饨", "一碗清汤小馄饨，撒紫菜和虾皮。", "takeout"),
    ];
    const LUNCH: &[(&str, &str, &str)] = &[
        ("番茄鸡蛋盖饭", "番茄炒出汁，浇在热米饭上。", "homemade"),
        ("清汤牛肉面", "清汤牛肉面，加一份烫青菜。", "takeout"),
        ("青菜肉丝面", "肉丝和青菜一起炒，拌进面里。", "homemade"),
        ("葱花蛋炒饭", "米饭炒散，加鸡蛋和葱花。", "homemade"),
        ("照烧鸡肉饭", "煎鸡腿肉切条，配米饭和生菜。", "takeout"),
        ("雪菜肉丝面", "雪菜和肉丝做浇头，汤面一碗。", "homemade"),
    ];
    const DINNER: &[(&str, &str, &str)] = &[
        (
            "冬瓜排骨汤配米饭",
            "排骨焯水后和冬瓜慢炖，配一小碗饭。",
            "homemade",
        ),
        ("香菇炒鸡丁", "鸡丁和香菇一起炒，配热米饭。", "homemade"),
        (
            "番茄豆腐汤配主食",
            "番茄和嫩豆腐煮汤，清爽热乎。",
            "homemade",
        ),
        ("清炒时蔬和米饭", "两样当季蔬菜清炒，配米饭。", "homemade"),
        ("土豆炖牛肉", "土豆和牛肉炖到软烂，配米饭。", "homemade"),
        ("荠菜馄饨", "一碗热馄饨，汤里放点紫菜。", "takeout"),
    ];
    let pool = match meal_key {
        "breakfast" => BREAKFAST,
        "dinner" => DINNER,
        _ => LUNCH,
    };
    let recent_norm: Vec<String> = recent_meals
        .iter()
        .map(|s| normalize_dish_name(s))
        .collect();
    let avail: Vec<&(&str, &str, &str)> = pool
        .iter()
        .filter(|(n, _, _)| !recent_norm.contains(&normalize_dish_name(n)))
        .collect();
    let chosen_pool: Vec<&(&str, &str, &str)> = if avail.is_empty() {
        pool.iter().collect()
    } else {
        avail
    };
    let idx = (deterministic_u64(seed, "fallback_meal", chosen_pool.len() as i64) as usize)
        % chosen_pool.len();
    let (name, desc, kind) = chosen_pool
        .get(idx)
        .copied()
        .or_else(|| chosen_pool.first().copied())
        .copied()
        .unwrap_or(("家常面", "热乎的一碗面", "noodle"));
    MealDish {
        name: name.to_owned(),
        description: desc.to_owned(),
        kind: kind.to_owned(),
    }
}

// ---------- 07:30 Loose Daily Intentions ----------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyIntention {
    pub intention_id: String,
    pub local_date: String,
    pub text: String,
    pub window: String, // "morning" | "afternoon" | "evening" | "any"
    pub affordance_hint: String,
    pub status: String, // "open" | "done" | "skipped"
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

pub fn window_matches_hour(window: &str, hour: u8) -> bool {
    match window {
        "morning" => hour < 12,
        "afternoon" => (12..18).contains(&hour),
        "evening" => hour >= 18,
        _ => true,
    }
}

/// Rejects explicit clock times (`8:00`, `08：30`, `9点`, `下午三点`) so daily intentions remain loose.
pub fn contains_clock_time(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        // HH:MM or HH：MM
        if matches!(c, ':' | '：')
            && i.checked_sub(1)
                .and_then(|p| chars.get(p))
                .is_some_and(char::is_ascii_digit)
            && chars.get(i + 1).is_some_and(char::is_ascii_digit)
            && chars.get(i + 2).is_some_and(char::is_ascii_digit)
        {
            return true;
        }
        // N点 or [一二两三四五六七八九十]点
        if c == '点' && i > 0 {
            let mut prev_idx = i - 1;
            while prev_idx > 0 && chars.get(prev_idx).is_some_and(|ch| ch.is_whitespace()) {
                prev_idx -= 1;
            }
            if let Some(&p) = chars.get(prev_idx)
                && (p.is_ascii_digit()
                    || matches!(
                        p,
                        '一' | '二' | '两' | '三' | '四' | '五' | '六' | '七' | '八' | '九' | '十'
                    ))
            {
                return true;
            }
        }
    }
    false
}

pub fn build_intention_prompts(
    display_name: &str,
    local_date: &str,
    weather: &str,
    activities: &[ActivityTemplate],
    yesterday_diary: &str,
) -> (String, String) {
    let name = if display_name.trim().is_empty() {
        "角色"
    } else {
        display_name.trim()
    };
    let sys = format!(
        "你在为{name}写“今天想做”的几条松散念头，不是日程表。\n\
规则：\n\
- 写 3–5 条，每条一句话，不超过 40 字。\n\
- 不要写钟点、不要写“几点到几点”、不要写时间表；“上午/下午/晚上”只能作为模糊时段。\n\
- 像普通人刚起床时脑子里的念头：做一会儿手上的事、出门办点小事、给自己留一段安静。\n\
- 允许“什么都不做”；不要为了让聊天有话题而安排活动。\n\
- 不要新增具名人物、亲属、戏剧性事件；不要安排必须和别人一起做的事。\n\
- 只输出 JSON，不要解释。\n\
输出格式：\n\
{{\"intentions\":[{{\"text\":\"<一句松散的念头>\",\"window\":\"morning\",\"affordance\":\"<可选活动标签或空>\"}}]}}\n\
window 只能是 morning|afternoon|evening|any。"
    );
    let act_lines: String = activities
        .iter()
        .take(10)
        .map(|a| format!("- {}（{}）", a.title, a.affordance))
        .collect::<Vec<_>>()
        .join("\n");
    let w = if weather.trim().is_empty() {
        "（无天气记录）"
    } else {
        weather.trim()
    };
    let yd = if yesterday_diary.trim().is_empty() {
        "（没有）"
    } else {
        yesterday_diary.trim()
    };
    let usr = format!(
        "今天是 {local_date}。\n\
天气：{w}\n\
日常可能做的事：\n{}\n\
昨天的日记：{yd}\n\n\
请写今天想做的 3–5 条松散念头。",
        if act_lines.is_empty() {
            "（无）"
        } else {
            act_lines.as_str()
        }
    );
    (sys, usr)
}

pub fn parse_intentions(
    raw: &str,
    local_date: &str,
    count: usize,
    now_ms: i64,
) -> Vec<DailyIntention> {
    let cleaned_raw = strip_think_blocks(raw);
    let Some(json_str) = extract_json_slice(&cleaned_raw) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(json_str) else {
        return Vec::new();
    };
    let items = match &val {
        Value::Object(map) => map.get("intentions").and_then(Value::as_array),
        Value::Array(arr) => Some(arr),
        _ => None,
    };
    let Some(items) = items else {
        return Vec::new();
    };
    let limit = count.clamp(3, 5);
    let mut out = Vec::new();
    for item in items {
        if out.len() >= limit {
            break;
        }
        let (raw_text, raw_win, raw_aff) = match item {
            Value::String(s) => (s.as_str(), "any", ""),
            Value::Object(m) => (
                m.get("text").and_then(Value::as_str).unwrap_or(""),
                m.get("window").and_then(Value::as_str).unwrap_or("any"),
                m.get("affordance")
                    .or_else(|| m.get("activity"))
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            ),
            _ => continue,
        };
        if raw_text.contains('\n') || raw_text.contains('\r') {
            continue;
        }
        let text = clean_single_line(raw_text, 40);
        if text.is_empty() || text.chars().count() > 40 || contains_clock_time(&text) {
            continue;
        }
        let win_low = raw_win.trim().to_ascii_lowercase();
        let window = match win_low.as_str() {
            "morning" | "afternoon" | "evening" | "any" => win_low,
            _ => "any".into(),
        };
        let affordance_hint = clean_single_line(raw_aff, 32).to_ascii_lowercase();
        let idx = out.len() + 1;
        out.push(DailyIntention {
            intention_id: format!("int_{local_date}_{idx}"),
            local_date: local_date.to_owned(),
            text,
            window,
            affordance_hint,
            status: "open".into(),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        });
    }
    out
}

pub fn fallback_intentions(
    local_date: &str,
    profile: &LifeProfile,
    count: usize,
    seed: &str,
    now_ms: i64,
) -> Vec<DailyIntention> {
    let target = count.clamp(3, 5);
    let mut candidates: Vec<(String, &'static str, String)> = Vec::new();
    let non_meals: Vec<&ActivityTemplate> = profile
        .activities
        .iter()
        .filter(|a| !is_meal_affordance(&a.affordance, Some(&a.id)))
        .collect();
    if !non_meals.is_empty() {
        let start =
            (deterministic_u64(seed, "fb_int", local_date.len() as i64) as usize) % non_meals.len();
        for offset in 0..non_meals.len().min(2) {
            let Some(&tpl) = non_meals.get((start + offset) % non_meals.len()) else {
                continue;
            };
            let win = if tpl.preferred_hours.iter().any(|&h| h < 12) {
                "morning"
            } else if tpl.preferred_hours.iter().any(|&h| (12..18).contains(&h)) {
                "afternoon"
            } else if tpl.preferred_hours.iter().any(|&h| h >= 18) {
                "evening"
            } else {
                "any"
            };
            let text = clean_single_line(&format!("抽空{}", tpl.title), 40);
            if !text.is_empty() && !contains_clock_time(&text) {
                candidates.push((text, win, tpl.affordance.clone()));
            }
        }
    }
    candidates.extend([
        ("出门随便走一圈透透气".into(), "afternoon", "walk".into()),
        ("顺手把桌面和房间收拾一下".into(), "any", String::new()),
        (
            "给自己留一段什么都不做的安静时间".into(),
            "evening",
            String::new(),
        ),
    ]);
    candidates
        .into_iter()
        .take(target)
        .enumerate()
        .map(|(i, (text, win, aff))| DailyIntention {
            intention_id: format!("int_{local_date}_{}", i + 1),
            local_date: local_date.to_owned(),
            text,
            window: win.to_owned(),
            affordance_hint: aff,
            status: "open".into(),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        })
        .collect()
}

// ---------- Yesterday Ledger Diary & Highlights ----------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiaryEntry {
    pub local_date: String,
    pub diary_text: String,
    pub highlights: Vec<String>,
    pub used_fallback: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

pub fn build_diary_prompts(
    display_name: &str,
    local_date: &str,
    weather: &str,
    event_lines: &[String],
    meal_lines: &[String],
    intention_lines: &[String],
) -> (String, String) {
    let name = if display_name.trim().is_empty() {
        "角色"
    } else {
        display_name.trim()
    };
    let sys = format!(
        "你在为{name}写昨天的日记，只能使用给定的账本记录。\n\
规则：\n\
- 第一人称，80–200 字，一个自然段；不要分点、不要写标题。\n\
- 只写记录里出现过的活动、餐食、地点、天气、意图状态；不要补写没记录的时段。\n\
- 可以写没做成的事，也可以写很小的日常事。\n\
- 不要新增具名人物、亲属、戏剧性事件；不要引用未提供的对话。\n\
- 另外给 2–3 条高光，每条不超过 30 字，供日常分享取材。\n\
- 只输出 JSON，不要解释。\n\
输出格式：\n\
{{\"diary\":\"……\",\"highlights\":[\"……\",\"……\"]}}"
    );
    let w = if weather.trim().is_empty() {
        "（无）"
    } else {
        weather.trim()
    };
    let ev_block = if event_lines.is_empty() {
        "（无）".to_owned()
    } else {
        event_lines
            .iter()
            .take(16)
            .map(|l| format!("- {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let meal_block = if meal_lines.is_empty() {
        "（无）".to_owned()
    } else {
        meal_lines
            .iter()
            .take(6)
            .map(|l| format!("- {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let int_block = if intention_lines.is_empty() {
        "（无）".to_owned()
    } else {
        intention_lines
            .iter()
            .take(8)
            .map(|l| format!("- {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let usr = format!(
        "日期：{local_date}\n\
天气：{w}\n\
做过的日常与事件：\n{ev_block}\n\
吃过的饭：\n{meal_block}\n\
昨天的意图：\n{int_block}\n\n\
请写昨天的日记和高光。"
    );
    (sys, usr)
}

pub fn parse_diary(raw: &str) -> Option<(String, Vec<String>)> {
    let cleaned_raw = strip_think_blocks(raw);
    let json_str = extract_json_object_slice(&cleaned_raw)?;
    let val: Value = serde_json::from_str(json_str).ok()?;
    let obj = val.as_object()?;
    let diary = clean_single_line(obj.get("diary").and_then(Value::as_str)?, 300);
    if diary.chars().count() < 20 {
        return None;
    }
    let highlights: Vec<String> = obj
        .get("highlights")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| clean_single_line(s, 30))
                .filter(|s| !s.is_empty())
                .take(3)
                .collect()
        })
        .unwrap_or_default();
    Some((diary, highlights))
}

pub fn fallback_diary(
    _local_date: &str,
    event_lines: &[String],
    meal_lines: &[String],
    skipped_intentions: &[String],
) -> (String, Vec<String>) {
    let mut parts: Vec<String> = Vec::new();
    let mut highlights: Vec<String> = Vec::new();
    if !event_lines.is_empty() {
        let joined = event_lines
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join("、");
        parts.push(format!("昨天主要{joined}。"));
        for ev in event_lines.iter().take(2) {
            highlights.push(clean_single_line(ev, 30));
        }
    }
    if !meal_lines.is_empty() {
        let joined = meal_lines
            .iter()
            .take(2)
            .cloned()
            .collect::<Vec<_>>()
            .join("、");
        parts.push(format!("吃饭方面吃了{joined}。"));
        if highlights.len() < 3
            && let Some(first_meal) = meal_lines.first()
        {
            highlights.push(clean_single_line(first_meal, 30));
        }
    }
    if parts.is_empty() {
        parts.push("昨天过得挺安静，没留下太多特别记录。".into());
    }
    if let Some(skip) = skipped_intentions.first() {
        parts.push(format!("本来想着{skip}，后来没顾上。"));
    }
    parts.push("一天就这样平平淡淡过去了。".into());
    let diary = clean_single_line(&parts.join(""), 300);
    highlights.truncate(3);
    (diary, highlights)
}

/// Format a concise single-line L4 daily rhythm summary combining today's open intentions
/// and yesterday's diary highlight (if available).
pub fn format_daily_life_context(
    intentions: &[DailyIntention],
    yesterday_diary: Option<&DiaryEntry>,
    now_ms: i64,
    tz_offset_ms: i64,
) -> Option<String> {
    let hour = local_hour(now_ms, tz_offset_ms);
    let mut parts: Vec<String> = Vec::new();
    let open: Vec<&DailyIntention> = intentions.iter().filter(|i| i.status == "open").collect();
    if !open.is_empty() {
        let mut prioritized: Vec<&str> = open
            .iter()
            .filter(|i| window_matches_hour(&i.window, hour))
            .map(|i| i.text.as_str())
            .collect();
        for i in &open {
            if !prioritized.contains(&i.text.as_str()) {
                prioritized.push(i.text.as_str());
            }
        }
        let summary = prioritized
            .into_iter()
            .take(3)
            .collect::<Vec<_>>()
            .join("；");
        if !summary.is_empty() {
            parts.push(format!("今日念头：{summary}"));
        }
    }
    if let Some(d) = yesterday_diary {
        let snippet: String = d.diary_text.chars().take(80).collect();
        if !snippet.trim().is_empty() {
            parts.push(format!("昨日印象：{snippet}"));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" | "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_json_slice_never_panics_on_reversed_brackets_or_utf8() {
        // Previously panicked via eager `(end >= start).then_some(&stripped[start..=end])`.
        assert!(extract_json_slice("}oops{").is_none());
        assert!(extract_json_slice("]bad[").is_none());
        assert!(extract_json_slice("} 中文干扰 {").is_none());
        assert!(parse_meal_dish("}oops{", &[]).is_none());
        assert!(parse_diary("]bad[").is_none());
        assert_eq!(
            extract_json_slice("```json\n{\"a\":1}\n```"),
            Some("{\"a\":1}")
        );
    }

    #[test]
    fn should_plan_meal_slot_blocks_same_day_duplicate_and_not_hungry_cooldown() {
        let t0 = 1_763_771_400_000_i64; // 08:30
        // Fresh slot, hungry -> allow.
        assert!(should_plan_meal_slot(false, 9500, None, t0));
        // Duplicate meal_key on the same local_date -> reject regardless of hunger or elapsed time.
        assert!(!should_plan_meal_slot(true, 0, Some(t0), t0 + 78 * 60_000));
        assert!(!should_plan_meal_slot(
            true,
            8000,
            Some(t0),
            t0 + 4 * HOUR_MS
        ));
        // Different meal_key, but hunger == 0 and < 2h since last planned meal -> reject.
        assert!(!should_plan_meal_slot(false, 0, Some(t0), t0 + 60 * 60_000));
        // Different meal_key, hunger == 0, >= 2h since last planned meal -> allow.
        assert!(should_plan_meal_slot(false, 0, Some(t0), t0 + 2 * HOUR_MS));
        // Different meal_key, hungry (> 0) -> allow even within 2h.
        assert!(should_plan_meal_slot(
            false,
            3500,
            Some(t0),
            t0 + 90 * 60_000
        ));
    }

    #[test]
    fn parsers_strip_think_blocks_and_handle_prose_brackets_and_aliases() {
        assert_eq!(
            clean_taste_text("<think>先想想今天天气和最近吃过的</think>\n天有点凉，想喝碗热汤面。"),
            Some("天有点凉，想喝碗热汤面。".into())
        );
        assert_eq!(clean_taste_text("<think>只有未闭合的思考内容"), None);

        let dish = parse_meal_dish(
            "<think>避开最近的清汤小馄饨</think>[早饭]\n```json\n{\"dish_name\":\"葱油拌面配荷包蛋\",\"desc\":\"葱油煎香拌面，配溏心蛋\",\"kind\":\"home\"}\n```",
            &["清汤小馄饨".into()],
        );
        assert_eq!(
            dish,
            Some(MealDish {
                name: "葱油拌面配荷包蛋".into(),
                description: "葱油煎香拌面，配溏心蛋".into(),
                kind: "homemade".into(),
            })
        );

        let diary = parse_diary(
            "<think>整理昨天记录</think>[日记] {\"diary\":\"昨天按着自己的节奏看书散步，中午做了番茄鸡蛋面，晚上安静听会儿歌就早点休息了。\",\"highlights\":[\"中午做了番茄鸡蛋面\"]}",
        );
        assert!(diary.is_some());
    }
}
