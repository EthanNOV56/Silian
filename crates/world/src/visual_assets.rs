//! Pure domain rules for structured visual reference selection, ordered Chinese captioning,
//! and `WorldLifeState` scene grounding (`v20` · Milestone 2 Pillar 3).

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Structured visual reference asset category.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualAssetCategory {
    #[serde(rename = "body_3view")]
    Body3view,
    FaceSheet,
    Hairstyle,
    Outfit,
    Prop,
    Scene,
}

impl VisualAssetCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Body3view => "body_3view",
            Self::FaceSheet => "face_sheet",
            Self::Hairstyle => "hairstyle",
            Self::Outfit => "outfit",
            Self::Prop => "prop",
            Self::Scene => "scene",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "body_3view" => Some(Self::Body3view),
            "face_sheet" => Some(Self::FaceSheet),
            "hairstyle" => Some(Self::Hairstyle),
            "outfit" => Some(Self::Outfit),
            "prop" => Some(Self::Prop),
            "scene" => Some(Self::Scene),
            _ => None,
        }
    }
}

/// Candidate visual reference asset fed into pure selection logic.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualAssetCandidate {
    pub asset_id: String,
    pub category: VisualAssetCategory,
    pub variant: String,
    pub display_name: String,
    pub caption_template: String,
    pub tags: Vec<String>,
    pub priority: i32,
    pub enabled: bool,
}

/// Input query for smart 2–4 reference selection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VisualSelectionQuery {
    pub raw_scene: String,
    pub framing: String,
    pub place: Option<String>,
    pub indoor: Option<bool>,
    pub weather_label: Option<String>,
    pub lighting_band: Option<String>,
    pub activity_summary: Option<String>,
}

/// A single selected visual reference with its resolved Chinese caption.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedVisualReference {
    pub asset_id: String,
    pub category: VisualAssetCategory,
    pub variant: String,
    pub display_name: String,
    pub caption: String,
}

/// Output of `select_visual_references`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VisualSelectionResult {
    pub selected: Vec<SelectedVisualReference>,
    pub inferred_framing: String,
    pub inferred_hairstyle: Option<String>,
    pub ordered_caption_prompt: String,
}

/// Live `WorldLifeState` presence inputs used to ground drawing scenes automatically.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorldLifeGroundingInput {
    pub location_display_name: Option<String>,
    pub location_indoor: Option<bool>,
    pub weather_label: Option<String>,
    pub lighting_band: Option<String>,
    pub local_hour: Option<u8>,
    pub sleep_phase: Option<String>,
    pub activity_summary: Option<String>,
}

/// Deterministically infer natural Chinese lighting band from local hour, indoor/outdoor, and weather.
pub fn infer_lighting_band(
    local_hour: u8,
    indoor: Option<bool>,
    weather_label: Option<&str>,
) -> String {
    let is_indoor = indoor.unwrap_or(true);
    let overcast_or_rain = weather_label.is_some_and(|w| {
        ["雨", "阴", "雪", "雾", "雷", "多云"]
            .iter()
            .any(|k| w.contains(k))
    });
    match local_hour {
        5..=7 => {
            if is_indoor {
                "清晨室内微光".into()
            } else {
                "清晨微光".into()
            }
        }
        8..=16 => {
            if is_indoor {
                if overcast_or_rain {
                    "白天室内柔和漫射光".into()
                } else {
                    "白天室内自然窗光".into()
                }
            } else if overcast_or_rain {
                "白天阴雨柔和自然光".into()
            } else {
                "白天自然光".into()
            }
        }
        17..=19 => {
            if is_indoor {
                "傍晚室内暖光".into()
            } else {
                "黄昏暖阳".into()
            }
        }
        _ => {
            if is_indoor {
                "夜间室内暖灯".into()
            } else {
                "夜间街灯".into()
            }
        }
    }
}

/// Infer effective framing (`"close"`, `"full"`, or `"auto"`) from explicit flag + scene cues.
pub fn infer_framing(explicit_framing: &str, raw_scene: &str) -> String {
    let norm = explicit_framing.trim().to_ascii_lowercase();
    if matches!(norm.as_str(), "close" | "full") {
        return norm;
    }
    let lower = raw_scene.to_ascii_lowercase();
    const CLOSE_CUES: &[&str] = &[
        "特写",
        "近景",
        "大头",
        "自拍",
        "脸部",
        "面部",
        "头肩",
        "肖像",
        "半身特写",
        "close-up",
        "closeup",
        "portrait",
    ];
    if CLOSE_CUES
        .iter()
        .any(|c| raw_scene.contains(c) || lower.contains(c))
    {
        return "close".into();
    }
    const FULL_CUES: &[&str] = &[
        "全身",
        "远景",
        "全景",
        "全身照",
        "全身构图",
        "街头",
        "街道",
        "公园",
        "海边",
        "户外",
        "广场",
        "散步",
        "走路",
        "full body",
        "full-body",
        "outdoor",
    ];
    if FULL_CUES
        .iter()
        .any(|c| raw_scene.contains(c) || lower.contains(c))
    {
        return "full".into();
    }
    "auto".into()
}

/// Infer requested hairstyle variant from Chinese/English scene cues.
pub fn infer_hairstyle_variant(raw_scene: &str) -> Option<String> {
    let lower = raw_scene.to_ascii_lowercase();
    let rules: &[(&[&str], &str)] = &[
        (&["双马尾", "twin_tail", "twintail"], "twin_tail"),
        (
            &["高马尾", "马尾", "high_ponytail", "ponytail"],
            "high_ponytail",
        ),
        (&["披发", "散发", "披肩发", "长发披肩", "loose"], "loose"),
        (&["丸子头", "盘发", "发髻", "bun"], "bun"),
        (&["麻花辫", "编发", "辫子", "braid"], "braid"),
        (&["短发", "short"], "short"),
    ];
    for (keywords, variant) in rules {
        if keywords
            .iter()
            .any(|k| raw_scene.contains(k) || lower.contains(k))
        {
            return Some((*variant).to_owned());
        }
    }
    None
}

fn build_search_haystack(query: &VisualSelectionQuery) -> String {
    let mut parts = vec![query.raw_scene.clone()];
    if let Some(p) = &query.place {
        parts.push(p.clone());
    }
    if let Some(w) = &query.weather_label {
        parts.push(w.clone());
    }
    if let Some(l) = &query.lighting_band {
        parts.push(l.clone());
    }
    if let Some(a) = &query.activity_summary {
        parts.push(a.clone());
    }
    match query.indoor {
        Some(true) => parts.push("室内 居家".into()),
        Some(false) => parts.push("户外 室外".into()),
        None => {}
    }
    parts.join(" ")
}

fn score_candidate(
    cand: &VisualAssetCandidate,
    haystack: &str,
    haystack_lower: &str,
    inferred_hairstyle: Option<&str>,
) -> i64 {
    let mut score = i64::from(cand.priority);
    let var_norm = cand.variant.trim().to_ascii_lowercase();

    if cand.category == VisualAssetCategory::Hairstyle {
        if let Some(target_var) = inferred_hairstyle {
            if var_norm == target_var {
                score += 10_000;
            } else if var_norm == "default" {
                score += 100;
            }
        } else if var_norm == "default" || var_norm.is_empty() {
            score += 5_000;
        }
    } else if !var_norm.is_empty() && haystack_lower.contains(&var_norm) {
        score += 1_500;
    }

    for tag in &cand.tags {
        let t = tag.trim();
        if t.is_empty() {
            continue;
        }
        let tl = t.to_ascii_lowercase();
        if haystack.contains(t) || haystack_lower.contains(&tl) {
            score += 800;
        }
    }

    let dn = cand.display_name.trim();
    if !dn.is_empty() && haystack.contains(dn) {
        score += 600;
    }

    score
}

fn pick_best<'a>(
    enabled: &[&'a VisualAssetCandidate],
    used: &BTreeSet<String>,
    categories: &[VisualAssetCategory],
    haystack: &str,
    haystack_lower: &str,
    inferred_hairstyle: Option<&str>,
    require_tag_match: bool,
) -> Option<&'a VisualAssetCandidate> {
    let mut best: Option<(i64, &'a VisualAssetCandidate)> = None;
    for cand in enabled {
        if used.contains(&cand.asset_id) || !categories.contains(&cand.category) {
            continue;
        }
        let score = score_candidate(cand, haystack, haystack_lower, inferred_hairstyle);
        if require_tag_match && score <= i64::from(cand.priority) {
            continue;
        }
        match best {
            None => best = Some((score, cand)),
            Some((best_score, best_cand)) => {
                if score > best_score || (score == best_score && cand.asset_id < best_cand.asset_id)
                {
                    best = Some((score, cand));
                }
            }
        }
    }
    best.map(|(_, c)| c)
}

fn default_caption_for_asset(cand: &VisualAssetCandidate) -> String {
    let tmpl = cand.caption_template.trim();
    if !tmpl.is_empty() {
        return tmpl.to_owned();
    }
    let dn = cand.display_name.trim();
    match cand.category {
        VisualAssetCategory::Body3view => {
            if dn.is_empty() {
                "全身三视图（体型、比例与基础设定）".into()
            } else {
                format!("{dn}（体型、比例与基础设定）")
            }
        }
        VisualAssetCategory::FaceSheet => {
            if dn.is_empty() {
                "脸部表情表（五官、瞳色与神态）".into()
            } else {
                format!("{dn}（五官、瞳色与神态）")
            }
        }
        VisualAssetCategory::Hairstyle => {
            if dn.is_empty() {
                "发型参考图（本场景发型以此为准）".into()
            } else {
                format!("{dn}（本场景发型以此为准）")
            }
        }
        VisualAssetCategory::Outfit => {
            if dn.is_empty() {
                "服装参考图（服装版型与配色以此为准）".into()
            } else {
                format!("{dn}（服装版型与配色以此为准）")
            }
        }
        VisualAssetCategory::Prop => {
            if dn.is_empty() {
                "随身道具参考图（道具外形与材质以此为准）".into()
            } else {
                format!("{dn}（道具外形与材质以此为准）")
            }
        }
        VisualAssetCategory::Scene => {
            if dn.is_empty() {
                "场景环境参考图（环境氛围与陈设以此为准）".into()
            } else {
                format!("{dn}（环境氛围与陈设以此为准）")
            }
        }
    }
}

/// Select 2–4 best matching enabled visual reference assets (or 1 if only 1 exists; 0 if empty)
/// and build the ordered Chinese caption + hand/occlusion constraint block.
pub fn select_visual_references(
    candidates: &[VisualAssetCandidate],
    query: &VisualSelectionQuery,
) -> VisualSelectionResult {
    let enabled: Vec<&VisualAssetCandidate> = candidates.iter().filter(|c| c.enabled).collect();
    let inferred_framing = infer_framing(&query.framing, &query.raw_scene);
    let inferred_hairstyle = infer_hairstyle_variant(&query.raw_scene);

    if enabled.is_empty() {
        return VisualSelectionResult {
            selected: Vec::new(),
            inferred_framing,
            inferred_hairstyle,
            ordered_caption_prompt: String::new(),
        };
    }

    let haystack = build_search_haystack(query);
    let haystack_lower = haystack.to_ascii_lowercase();
    let mut used = BTreeSet::new();
    let mut picked: Vec<&VisualAssetCandidate> = Vec::with_capacity(4);

    fn push_pick<'a>(
        cand: Option<&'a VisualAssetCandidate>,
        used: &mut BTreeSet<String>,
        picked: &mut Vec<&'a VisualAssetCandidate>,
    ) {
        if picked.len() >= 4 {
            return;
        }
        if let Some(c) = cand
            && used.insert(c.asset_id.clone())
        {
            picked.push(c);
        }
    }

    match inferred_framing.as_str() {
        "close" => {
            // #1 face_sheet -> #2 hairstyle -> #3 outfit or body_3view -> #4 optional prop/scene/body_3view
            push_pick(
                pick_best(
                    &enabled,
                    &used,
                    &[VisualAssetCategory::FaceSheet],
                    &haystack,
                    &haystack_lower,
                    inferred_hairstyle.as_deref(),
                    false,
                ),
                &mut used,
                &mut picked,
            );
            push_pick(
                pick_best(
                    &enabled,
                    &used,
                    &[VisualAssetCategory::Hairstyle],
                    &haystack,
                    &haystack_lower,
                    inferred_hairstyle.as_deref(),
                    false,
                ),
                &mut used,
                &mut picked,
            );
            let slot3 = pick_best(
                &enabled,
                &used,
                &[VisualAssetCategory::Outfit],
                &haystack,
                &haystack_lower,
                inferred_hairstyle.as_deref(),
                false,
            )
            .or_else(|| {
                pick_best(
                    &enabled,
                    &used,
                    &[VisualAssetCategory::Body3view],
                    &haystack,
                    &haystack_lower,
                    inferred_hairstyle.as_deref(),
                    false,
                )
            });
            push_pick(slot3, &mut used, &mut picked);
            let slot4 = pick_best(
                &enabled,
                &used,
                &[VisualAssetCategory::Prop, VisualAssetCategory::Scene],
                &haystack,
                &haystack_lower,
                inferred_hairstyle.as_deref(),
                true,
            )
            .or_else(|| {
                pick_best(
                    &enabled,
                    &used,
                    &[VisualAssetCategory::Body3view],
                    &haystack,
                    &haystack_lower,
                    inferred_hairstyle.as_deref(),
                    false,
                )
            });
            push_pick(slot4, &mut used, &mut picked);
        }
        "full" => {
            // #1 body_3view -> #2 hairstyle -> #3 face_sheet -> #4 outfit or scene
            push_pick(
                pick_best(
                    &enabled,
                    &used,
                    &[VisualAssetCategory::Body3view],
                    &haystack,
                    &haystack_lower,
                    inferred_hairstyle.as_deref(),
                    false,
                ),
                &mut used,
                &mut picked,
            );
            push_pick(
                pick_best(
                    &enabled,
                    &used,
                    &[VisualAssetCategory::Hairstyle],
                    &haystack,
                    &haystack_lower,
                    inferred_hairstyle.as_deref(),
                    false,
                ),
                &mut used,
                &mut picked,
            );
            push_pick(
                pick_best(
                    &enabled,
                    &used,
                    &[VisualAssetCategory::FaceSheet],
                    &haystack,
                    &haystack_lower,
                    inferred_hairstyle.as_deref(),
                    false,
                ),
                &mut used,
                &mut picked,
            );
            let slot4 = pick_best(
                &enabled,
                &used,
                &[VisualAssetCategory::Outfit, VisualAssetCategory::Scene],
                &haystack,
                &haystack_lower,
                inferred_hairstyle.as_deref(),
                false,
            )
            .or_else(|| {
                pick_best(
                    &enabled,
                    &used,
                    &[VisualAssetCategory::Prop],
                    &haystack,
                    &haystack_lower,
                    inferred_hairstyle.as_deref(),
                    true,
                )
            });
            push_pick(slot4, &mut used, &mut picked);
        }
        _ => {
            // Default auto: #1 body_3view -> #2 face_sheet -> #3 hairstyle -> #4 outfit
            push_pick(
                pick_best(
                    &enabled,
                    &used,
                    &[VisualAssetCategory::Body3view],
                    &haystack,
                    &haystack_lower,
                    inferred_hairstyle.as_deref(),
                    false,
                ),
                &mut used,
                &mut picked,
            );
            push_pick(
                pick_best(
                    &enabled,
                    &used,
                    &[VisualAssetCategory::FaceSheet],
                    &haystack,
                    &haystack_lower,
                    inferred_hairstyle.as_deref(),
                    false,
                ),
                &mut used,
                &mut picked,
            );
            push_pick(
                pick_best(
                    &enabled,
                    &used,
                    &[VisualAssetCategory::Hairstyle],
                    &haystack,
                    &haystack_lower,
                    inferred_hairstyle.as_deref(),
                    false,
                ),
                &mut used,
                &mut picked,
            );
            push_pick(
                pick_best(
                    &enabled,
                    &used,
                    &[VisualAssetCategory::Outfit],
                    &haystack,
                    &haystack_lower,
                    inferred_hairstyle.as_deref(),
                    false,
                ),
                &mut used,
                &mut picked,
            );
        }
    }

    // Guarantee at least 2 references whenever >= 2 enabled assets exist (capped at 4).
    let target_min = enabled.len().min(2);
    while picked.len() < target_min {
        let fallback = pick_best(
            &enabled,
            &used,
            &[
                VisualAssetCategory::Body3view,
                VisualAssetCategory::FaceSheet,
                VisualAssetCategory::Hairstyle,
                VisualAssetCategory::Outfit,
                VisualAssetCategory::Scene,
                VisualAssetCategory::Prop,
            ],
            &haystack,
            &haystack_lower,
            inferred_hairstyle.as_deref(),
            false,
        );
        let Some(c) = fallback else {
            break;
        };
        if used.insert(c.asset_id.clone()) {
            picked.push(c);
        } else {
            break;
        }
    }

    let selected: Vec<SelectedVisualReference> = picked
        .into_iter()
        .take(4)
        .map(|c| SelectedVisualReference {
            asset_id: c.asset_id.clone(),
            category: c.category,
            variant: c.variant.clone(),
            display_name: c.display_name.clone(),
            caption: default_caption_for_asset(c),
        })
        .collect();

    let ordered_caption_prompt = if selected.is_empty() {
        String::new()
    } else {
        let mappings = selected
            .iter()
            .enumerate()
            .map(|(i, item)| format!("图{}是{}", i + 1, item.caption))
            .collect::<Vec<_>>()
            .join("；");
        format!(
            "参考图对应关系：{mappings}。严格保持各图人物特征一致，明确每只手的位置、五指自然且与衣物/道具无穿模，明确前景与背景遮挡关系。"
        )
    };

    VisualSelectionResult {
        selected,
        inferred_framing,
        inferred_hairstyle,
        ordered_caption_prompt,
    }
}

/// Build non-overriding Chinese scene grounding from live `WorldLifeState` presence fields.
pub fn build_world_life_scene_grounding(
    presence: &WorldLifeGroundingInput,
    raw_scene: &str,
    explicit_place: Option<&str>,
) -> Option<String> {
    let mut pieces = Vec::new();
    let has_explicit_place = explicit_place.is_some_and(|p| !p.trim().is_empty())
        || [
            "在",
            "海边",
            "公园",
            "书店",
            "咖啡",
            "街头",
            "教室",
            "卧室",
            "客厅",
            "床上",
            "厨房",
            "办公室",
            "山顶",
            "车站",
            "商场",
            "窗边",
        ]
        .iter()
        .any(|k| raw_scene.contains(k));

    if !has_explicit_place
        && let Some(loc) = presence
            .location_display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let env_tag = match presence.location_indoor {
            Some(true) => "（室内）",
            Some(false) => "（户外）",
            None => "",
        };
        pieces.push(format!("当前地点：{loc}{env_tag}"));
    }

    let has_weather_cue = ["晴", "雨", "雪", "阴天", "多云", "起风", "雷雨", "雾"]
        .iter()
        .any(|k| raw_scene.contains(k));
    if !has_weather_cue
        && let Some(w) = presence
            .weather_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        pieces.push(format!("当前天气：{w}"));
    }

    let has_lighting_cue = [
        "清晨", "上午", "中午", "下午", "黄昏", "傍晚", "深夜", "夜间", "晚上", "日光", "台灯",
        "街灯", "霓虹",
    ]
    .iter()
    .any(|k| raw_scene.contains(k));
    if !has_lighting_cue
        && let Some(light) = presence
            .lighting_band
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        pieces.push(format!("当前光线：{light}"));
    }

    if let Some(act) = presence
        .activity_summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && !raw_scene.contains(act)
    {
        pieces.push(format!("当前状态参考：{act}"));
    }

    if pieces.is_empty() {
        None
    } else {
        Some(pieces.join("；"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_library() -> Vec<VisualAssetCandidate> {
        vec![
            VisualAssetCandidate {
                asset_id: "body_main".into(),
                category: VisualAssetCategory::Body3view,
                variant: "default".into(),
                display_name: "全身三视图".into(),
                caption_template: "全身三视图（体型、比例与基础设定）".into(),
                tags: vec!["全身".into(), "基础".into()],
                priority: 100,
                enabled: true,
            },
            VisualAssetCandidate {
                asset_id: "face_main".into(),
                category: VisualAssetCategory::FaceSheet,
                variant: "default".into(),
                display_name: "脸部表情表".into(),
                caption_template: "脸部表情表（五官、瞳色与神态）".into(),
                tags: vec!["特写".into(), "表情".into()],
                priority: 100,
                enabled: true,
            },
            VisualAssetCandidate {
                asset_id: "hair_loose".into(),
                category: VisualAssetCategory::Hairstyle,
                variant: "loose".into(),
                display_name: "居家披发三视图".into(),
                caption_template: "居家披发发型三视图（本场景发型以此为准）".into(),
                tags: vec!["披发".into(), "居家".into(), "室内".into()],
                priority: 90,
                enabled: true,
            },
            VisualAssetCandidate {
                asset_id: "hair_ponytail".into(),
                category: VisualAssetCategory::Hairstyle,
                variant: "high_ponytail".into(),
                display_name: "高马尾三视图".into(),
                caption_template: "高马尾发型三视图（本场景发型以此为准）".into(),
                tags: vec!["高马尾".into(), "户外".into()],
                priority: 90,
                enabled: true,
            },
            VisualAssetCandidate {
                asset_id: "hair_default".into(),
                category: VisualAssetCategory::Hairstyle,
                variant: "default".into(),
                display_name: "日常默认发型".into(),
                caption_template: "日常默认发型图（本场景发型以此为准）".into(),
                tags: vec!["日常".into()],
                priority: 80,
                enabled: true,
            },
            VisualAssetCandidate {
                asset_id: "outfit_home".into(),
                category: VisualAssetCategory::Outfit,
                variant: "home".into(),
                display_name: "浅色居家服".into(),
                caption_template: "".into(),
                tags: vec!["居家".into(), "室内".into(), "睡衣".into()],
                priority: 80,
                enabled: true,
            },
            VisualAssetCandidate {
                asset_id: "outfit_outdoor".into(),
                category: VisualAssetCategory::Outfit,
                variant: "outdoor".into(),
                display_name: "轻便风衣外出服".into(),
                caption_template: "".into(),
                tags: vec!["户外".into(), "街道".into(), "散步".into()],
                priority: 80,
                enabled: true,
            },
        ]
    }

    #[test]
    fn smart_selection_picks_2_to_4_assets_with_ordered_captions_for_three_modes() {
        let lib = sample_library();

        // 1. Close-up + loose hair + indoor
        let close_res = select_visual_references(
            &lib,
            &VisualSelectionQuery {
                raw_scene: "特写镜头，居家披发喝热茶".into(),
                framing: "auto".into(),
                indoor: Some(true),
                ..Default::default()
            },
        );
        assert_eq!(close_res.inferred_framing, "close");
        assert_eq!(close_res.inferred_hairstyle.as_deref(), Some("loose"));
        assert!((2..=4).contains(&close_res.selected.len()));
        assert_eq!(
            close_res.selected.first().map(|s| s.asset_id.as_str()),
            Some("face_main")
        );
        assert_eq!(
            close_res.selected.get(1).map(|s| s.asset_id.as_str()),
            Some("hair_loose")
        );
        assert_eq!(
            close_res.selected.get(2).map(|s| s.asset_id.as_str()),
            Some("outfit_home")
        );
        assert!(close_res.ordered_caption_prompt.contains("图1是脸部表情表"));
        assert!(close_res.ordered_caption_prompt.contains("图2是居家披发"));

        // 2. Full-body + outdoor + high ponytail
        let full_res = select_visual_references(
            &lib,
            &VisualSelectionQuery {
                raw_scene: "全身构图，在户外街道散步，扎着高马尾".into(),
                framing: "auto".into(),
                indoor: Some(false),
                ..Default::default()
            },
        );
        assert_eq!(full_res.inferred_framing, "full");
        assert_eq!(
            full_res.inferred_hairstyle.as_deref(),
            Some("high_ponytail")
        );
        assert_eq!(full_res.selected.len(), 4);
        assert_eq!(
            full_res.selected.first().map(|s| s.asset_id.as_str()),
            Some("body_main")
        );
        assert_eq!(
            full_res.selected.get(1).map(|s| s.asset_id.as_str()),
            Some("hair_ponytail")
        );
        assert_eq!(
            full_res.selected.get(2).map(|s| s.asset_id.as_str()),
            Some("face_main")
        );
        assert_eq!(
            full_res.selected.get(3).map(|s| s.asset_id.as_str()),
            Some("outfit_outdoor")
        );
        assert!(full_res.ordered_caption_prompt.contains("图1是全身三视图"));
        assert!(full_res.ordered_caption_prompt.contains("图2是高马尾"));

        // 3. Daily default
        let auto_res = select_visual_references(
            &lib,
            &VisualSelectionQuery {
                raw_scene: "在书桌前翻笔记".into(),
                framing: "auto".into(),
                ..Default::default()
            },
        );
        assert_eq!(auto_res.inferred_framing, "auto");
        assert_eq!(
            auto_res.selected.first().map(|s| s.asset_id.as_str()),
            Some("body_main")
        );
        assert_eq!(
            auto_res.selected.get(1).map(|s| s.asset_id.as_str()),
            Some("face_main")
        );
        assert_eq!(
            auto_res.selected.get(2).map(|s| s.asset_id.as_str()),
            Some("hair_default")
        );
    }

    #[test]
    fn world_life_grounding_injects_missing_location_weather_and_lighting() {
        let presence = WorldLifeGroundingInput {
            location_display_name: Some("城东书屋".into()),
            location_indoor: Some(true),
            weather_label: Some("小雨 16°C".into()),
            lighting_band: Some(infer_lighting_band(21, Some(true), Some("小雨 16°C"))),
            local_hour: Some(21),
            sleep_phase: Some("awake".into()),
            activity_summary: Some("整理书单".into()),
        };
        let grounded = build_world_life_scene_grounding(&presence, "捧着热杯子发呆", None).unwrap();
        assert!(grounded.contains("城东书屋（室内）"));
        assert!(grounded.contains("小雨 16°C"));
        assert!(grounded.contains("夜间室内暖灯"));
        assert!(grounded.contains("整理书单"));

        // Explicit place in scene suppresses default location injection.
        let custom =
            build_world_life_scene_grounding(&presence, "在海边看夕阳，晴天黄昏", None).unwrap();
        assert!(!custom.contains("城东书屋"));
        assert!(!custom.contains("小雨"));
        assert!(!custom.contains("夜间室内暖灯"));
    }
}
