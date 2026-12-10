//! Owner private-chat `/provider` slash command for live model routing inspection,
//! hot-swapping, and sanitized connectivity probing via `ProviderHub`.

use serde_json::{Value, json};
use silian_kernel::{CheckedDecision, TurnView};
use silian_model::ProviderHub;
use silian_protocol::{
    AUX_SLOTS, CORE_ROLE_SLOTS, ModelCapability, ModelInstanceRow, ProviderSourceRow,
    ProviderStoreState, ProviderTestReq, RoutingSlotPatch, RoutingUpdateReq, SlotBindingMode,
    slot_meta,
};
use silian_store_sqlite::Store;
use std::collections::BTreeMap;
use std::sync::Mutex;

const USAGE_TEXT: &str = "\
用法：
• /provider — 查看当前槽位绑定与可用模型编号
• /provider <slot> <编号|model_id> — 切换单个槽位（如 /provider express 1）
• /provider chat <编号|model_id> — 一键切换全部 5 个核心对话角色（别名 all）
• /provider <slot> inherit|disabled — 将非核心槽位设为继承或关闭
• /provider test <slot|编号|model_id> — 测试模型连通性与耗时";

struct CandidateModel<'a> {
    model: &'a ModelInstanceRow,
    source: &'a ProviderSourceRow,
}

fn capability_rank(cap: ModelCapability) -> u8 {
    match cap {
        ModelCapability::Chat => 0,
        ModelCapability::Vision => 1,
        ModelCapability::Embedding => 2,
        ModelCapability::Rerank => 3,
        ModelCapability::WebSearch => 4,
        ModelCapability::ImageGen => 5,
        ModelCapability::Omni => 6,
        ModelCapability::Audio => 7,
        ModelCapability::Video => 8,
    }
}

fn short_slot_label(slot_key: &str) -> &str {
    match slot_key {
        "role.deliberate" => "deliberate",
        "role.express" => "express",
        "role.review" => "review",
        "role.reflect" => "reflect",
        "role.summarize" => "summarize",
        "aux.vision" => "vision",
        "aux.embedding" => "embedding",
        "aux.rerank" => "rerank",
        "aux.web_search" => "web_search",
        "plugin.image_gen" => "image_gen",
        "media.omni" => "omni",
        "media.audio" => "audio",
        "media.video" => "video",
        other => other,
    }
}

fn resolve_slot_key(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "deliberate" => Some("role.deliberate"),
        "express" => Some("role.express"),
        "review" => Some("role.review"),
        "reflect" => Some("role.reflect"),
        "summarize" | "summary" => Some("role.summarize"),
        "vision" => Some("aux.vision"),
        "embedding" | "embed" => Some("aux.embedding"),
        "rerank" => Some("aux.rerank"),
        "search" | "web_search" => Some("aux.web_search"),
        "image" | "image_gen" | "draw" => Some("plugin.image_gen"),
        "omni" => Some("media.omni"),
        "audio" => Some("media.audio"),
        "video" => Some("media.video"),
        other => slot_meta(other).map(|m| m.slot_key),
    }
}

fn is_batch_chat_target(raw: &str) -> bool {
    matches!(raw.trim().to_ascii_lowercase().as_str(), "chat" | "all")
}

fn enabled_candidates(state: &ProviderStoreState) -> Vec<CandidateModel<'_>> {
    let sources_by_id: BTreeMap<&str, &ProviderSourceRow> = state
        .sources
        .iter()
        .filter(|s| s.enabled)
        .map(|s| (s.source_id.as_str(), s))
        .collect();
    let mut list: Vec<CandidateModel<'_>> = state
        .models
        .iter()
        .filter(|m| m.enabled)
        .filter_map(|m| {
            sources_by_id
                .get(m.source_id.as_str())
                .copied()
                .map(|source| CandidateModel { model: m, source })
        })
        .collect();
    list.sort_by(|a, b| {
        capability_rank(a.model.capability)
            .cmp(&capability_rank(b.model.capability))
            .then_with(|| a.model.model_id.cmp(&b.model.model_id))
    });
    list
}

fn resolve_enabled_candidate<'a>(
    candidates: &[CandidateModel<'a>],
    state: &'a ProviderStoreState,
    raw: &str,
) -> Result<CandidateModel<'a>, String> {
    let trimmed = raw.trim();
    if let Ok(idx) = trimmed.parse::<usize>() {
        if idx >= 1
            && let Some(found) = candidates.get(idx - 1)
        {
            return Ok(CandidateModel {
                model: found.model,
                source: found.source,
            });
        }
        return Err(format!(
            "编号 {trimmed} 超出范围（当前可用模型共 {} 个，发送 /provider 查看列表）。",
            candidates.len()
        ));
    }
    if let Some(found) = candidates.iter().find(|c| c.model.model_id == trimmed) {
        return Ok(CandidateModel {
            model: found.model,
            source: found.source,
        });
    }
    if let Some(found) = candidates
        .iter()
        .find(|c| c.model.model_id.eq_ignore_ascii_case(trimmed))
    {
        return Ok(CandidateModel {
            model: found.model,
            source: found.source,
        });
    }
    if let Some(disabled_model) = state
        .models
        .iter()
        .find(|m| m.model_id == trimmed || m.model_id.eq_ignore_ascii_case(trimmed))
    {
        return Err(format!(
            "模型 `{}` 当前未启用或其所属来源已停用，请先在 Admin WebUI 启用。",
            disabled_model.model_id
        ));
    }
    Err(format!(
        "未找到模型 `{trimmed}`（发送 /provider 查看可用编号与 model_id）。"
    ))
}

fn format_overview(state: &ProviderStoreState, hub: &ProviderHub) -> String {
    let overview = hub.build_overview(state);
    let models_by_id: BTreeMap<&str, &ModelInstanceRow> = state
        .models
        .iter()
        .map(|m| (m.model_id.as_str(), m))
        .collect();
    let routing_by_key: BTreeMap<&str, _> = overview
        .routing
        .iter()
        .map(|r| (r.slot_key.as_str(), r))
        .collect();

    let limit_str = if overview.limits.max_calls_per_run == 0 {
        "不限".to_owned()
    } else {
        overview.limits.max_calls_per_run.to_string()
    };
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "Provider 状态：ready={} | proxy={} | calls={}/{}",
        overview.health.ready_for_chat,
        overview.network.default_proxy_mode.as_str(),
        overview.calls_used,
        limit_str
    ));
    if overview.health.degraded && !overview.health.degraded_reasons.is_empty() {
        lines.push(format!(
            "降级原因：{}",
            overview.health.degraded_reasons.join(", ")
        ));
    }

    let format_slot_line = |slot_key: &str| -> String {
        let label = short_slot_label(slot_key);
        let Some(rv) = routing_by_key.get(slot_key).copied() else {
            return format!("• {label}: 未配置");
        };
        match rv.binding_mode {
            SlotBindingMode::Disabled => format!("• {label}: disabled"),
            SlotBindingMode::Inherit => {
                if let Some(eff_id) = rv.effective_model_id.as_deref() {
                    if let Some(m) = models_by_id.get(eff_id).copied() {
                        format!("• {label}: inherit -> {} ({})", m.model_id, m.remote_model)
                    } else {
                        format!("• {label}: inherit -> {eff_id}")
                    }
                } else {
                    format!("• {label}: inherit (未绑定)")
                }
            }
            SlotBindingMode::Explicit => {
                if let Some(mid) = rv.model_id.as_deref() {
                    if let Some(m) = models_by_id.get(mid).copied() {
                        format!("• {label}: {} ({})", m.model_id, m.remote_model)
                    } else {
                        format!("• {label}: {mid}")
                    }
                } else {
                    format!("• {label}: 未绑定")
                }
            }
        }
    };

    lines.push("核心角色：".to_owned());
    for slot_key in CORE_ROLE_SLOTS {
        lines.push(format_slot_line(slot_key));
    }

    lines.push("辅助槽位：".to_owned());
    for slot_key in AUX_SLOTS {
        lines.push(format_slot_line(slot_key));
    }

    let extra_explicit: Vec<&str> = overview
        .routing
        .iter()
        .filter(|r| {
            r.binding_mode == SlotBindingMode::Explicit
                && !CORE_ROLE_SLOTS.contains(&r.slot_key.as_str())
                && !AUX_SLOTS.contains(&r.slot_key.as_str())
        })
        .map(|r| r.slot_key.as_str())
        .collect();
    if !extra_explicit.is_empty() {
        lines.push("已显式绑定的媒体/子任务槽位：".to_owned());
        for slot_key in extra_explicit {
            lines.push(format_slot_line(slot_key));
        }
    }

    let candidates = enabled_candidates(state);
    if candidates.is_empty() {
        lines.push(
            "可用模型：无（请先在 Admin WebUI 配置 Provider Source 与 Model Instance）。"
                .to_owned(),
        );
    } else {
        lines.push(format!("可用模型（共 {} 个）：", candidates.len()));
        for (i, c) in candidates.iter().enumerate() {
            lines.push(format!(
                "[{}] {} | {} | {} | {}",
                i + 1,
                c.model.model_id,
                c.model.remote_model,
                c.model.capability.as_str(),
                c.source.display_name
            ));
        }
    }
    lines.push(
        "切换：/provider <slot|chat> <编号|model_id> | 测活：/provider test <slot|编号>".to_owned(),
    );
    lines.join("\n")
}

fn existing_slot_overrides(state: &ProviderStoreState, slot_key: &str) -> Value {
    state
        .routing
        .iter()
        .find(|r| r.slot_key == slot_key)
        .and_then(|r| serde_json::from_str::<Value>(&r.overrides_json).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn describe_binding(state: &ProviderStoreState, slot_key: &str) -> String {
    let Some(row) = state.routing.iter().find(|r| r.slot_key == slot_key) else {
        return "未配置".to_owned();
    };
    match row.binding_mode {
        SlotBindingMode::Disabled => "disabled".to_owned(),
        SlotBindingMode::Inherit => "inherit".to_owned(),
        SlotBindingMode::Explicit => match row.model_id.as_deref() {
            Some(mid) => {
                if let Some(m) = state.models.iter().find(|m| m.model_id == mid) {
                    format!("{} ({})", m.model_id, m.remote_model)
                } else {
                    mid.to_owned()
                }
            }
            None => "未绑定".to_owned(),
        },
    }
}

fn handle_switch(
    store: &Store,
    hub: &ProviderHub,
    mutation_lock: &Mutex<()>,
    slot_arg: &str,
    target_arg: &str,
    now_ms: i64,
) -> String {
    let _guard = mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut candidate = match store.load_provider_store_state() {
        Ok(s) => s,
        Err(_) => return "读取 Provider 配置失败，请稍后重试。".to_owned(),
    };
    let candidates = enabled_candidates(&candidate);
    let target_lower = target_arg.trim().to_ascii_lowercase();

    let (target_slots, binding_mode, chosen_model_id, chosen_desc): (
        Vec<&'static str>,
        SlotBindingMode,
        Option<String>,
        String,
    ) = if is_batch_chat_target(slot_arg) {
        if matches!(
            target_lower.as_str(),
            "inherit" | "继承" | "disabled" | "disable" | "off" | "关闭"
        ) {
            return "核心对话角色不支持 inherit 或 disabled，请指定一个 chat 能力的模型编号或 model_id。".to_owned();
        }
        match resolve_enabled_candidate(&candidates, &candidate, target_arg) {
            Ok(c) => (
                CORE_ROLE_SLOTS.to_vec(),
                SlotBindingMode::Explicit,
                Some(c.model.model_id.clone()),
                format!("{} ({})", c.model.model_id, c.model.remote_model),
            ),
            Err(msg) => return msg,
        }
    } else {
        let Some(slot_key) = resolve_slot_key(slot_arg) else {
            return format!(
                "未知槽位 `{slot_arg}`。可用槽位：deliberate/express/review/reflect/summarize/chat/vision/embedding/rerank/web_search/image_gen/omni/audio/video 或完整 slot_key。"
            );
        };
        if matches!(target_lower.as_str(), "inherit" | "继承") {
            (
                vec![slot_key],
                SlotBindingMode::Inherit,
                None,
                "inherit".to_owned(),
            )
        } else if matches!(
            target_lower.as_str(),
            "disabled" | "disable" | "off" | "关闭"
        ) {
            (
                vec![slot_key],
                SlotBindingMode::Disabled,
                None,
                "disabled".to_owned(),
            )
        } else {
            match resolve_enabled_candidate(&candidates, &candidate, target_arg) {
                Ok(c) => (
                    vec![slot_key],
                    SlotBindingMode::Explicit,
                    Some(c.model.model_id.clone()),
                    format!("{} ({})", c.model.model_id, c.model.remote_model),
                ),
                Err(msg) => return msg,
            }
        }
    };

    let prev_summary: Vec<(String, String)> = target_slots
        .iter()
        .map(|sk| {
            (
                short_slot_label(sk).to_owned(),
                describe_binding(&candidate, sk),
            )
        })
        .collect();

    let patches: Vec<RoutingSlotPatch> = target_slots
        .iter()
        .map(|sk| RoutingSlotPatch {
            slot_key: (*sk).to_owned(),
            binding_mode,
            model_id: chosen_model_id.clone(),
            overrides: Some(existing_slot_overrides(&candidate, sk)),
        })
        .collect();

    let req = RoutingUpdateReq {
        slots: patches,
        limits: None,
    };

    let mut rows = match hub.prepare_routing_rows(&req, &candidate, now_ms) {
        Ok(r) => r,
        Err(e) => return format!("切换失败：{e}"),
    };
    for r in &mut rows {
        r.updated_by = "owner_cmd".to_owned();
    }
    for r in &rows {
        if let Some(existing) = candidate
            .routing
            .iter_mut()
            .find(|s| s.slot_key == r.slot_key)
        {
            *existing = r.clone();
        } else {
            candidate.routing.push(r.clone());
        }
    }

    let next_snap = match hub.build_candidate_snapshot(&candidate) {
        Ok(s) => s,
        Err(e) => return format!("切换校验失败（已保持原配置）：{e}"),
    };

    if store.save_routing_slots_batch(&rows).is_err() {
        return "持久化 Provider 路由失败（已保持原配置），请稍后重试。".to_owned();
    }
    let ready = next_snap.health.ready_for_chat;
    let degraded = next_snap.health.degraded;
    let degraded_reasons = next_snap.health.degraded_reasons.clone();
    hub.swap_snapshot(next_snap);

    tracing::info!(
        operator = "owner_cmd",
        action = "switch_model_routing",
        updated_slots = rows.len(),
        target = %chosen_desc,
        ready_for_chat = ready,
        "owner switched model routing via /provider command"
    );

    let mut out = if target_slots.len() == 1 {
        let (slot_name, prev_desc) = prev_summary
            .first()
            .map(|(s, p)| (s.as_str(), p.as_str()))
            .unwrap_or(("slot", "未知"));
        format!("已热切换 {slot_name}：{prev_desc} -> {chosen_desc}（已持久化，ready={ready}）。")
    } else {
        format!(
            "已一键热切换全部 {} 个核心对话角色 -> {chosen_desc}（已持久化，ready={ready}）。",
            target_slots.len()
        )
    };
    if degraded && !degraded_reasons.is_empty() {
        out.push_str(&format!(
            "\n注意：当前存在降级项：{}",
            degraded_reasons.join(", ")
        ));
    }
    out
}

fn handle_test(store: &Store, hub: &ProviderHub, target_arg: &str) -> String {
    let state = match store.load_provider_store_state() {
        Ok(s) => s,
        Err(_) => return "读取 Provider 配置失败，请稍后重试。".to_owned(),
    };
    let overview = hub.build_overview(&state);
    let candidates = enabled_candidates(&state);

    let (label, model_id, source_id) = if let Some(slot_key) = resolve_slot_key(target_arg) {
        let Some(rv) = overview.routing.iter().find(|r| r.slot_key == slot_key) else {
            return format!("槽位 {} 当前未配置。", short_slot_label(slot_key));
        };
        let eff_id = rv.effective_model_id.as_deref().or(rv.model_id.as_deref());
        let Some(mid) = eff_id else {
            return format!(
                "槽位 {} 当前未绑定可用模型（mode={}）。",
                short_slot_label(slot_key),
                rv.binding_mode.as_str()
            );
        };
        let Some(m) = state.models.iter().find(|m| m.model_id == mid) else {
            return format!(
                "槽位 {} 绑定的模型 `{mid}` 不存在。",
                short_slot_label(slot_key)
            );
        };
        (
            format!("{} -> {}", short_slot_label(slot_key), m.model_id),
            m.model_id.clone(),
            m.source_id.clone(),
        )
    } else {
        match resolve_enabled_candidate(&candidates, &state, target_arg) {
            Ok(c) => (
                c.model.model_id.clone(),
                c.model.model_id.clone(),
                c.model.source_id.clone(),
            ),
            Err(_) => {
                // Fallback: allow probing an existing disabled model by exact model_id
                let trimmed = target_arg.trim();
                let Some(m) = state
                    .models
                    .iter()
                    .find(|m| m.model_id == trimmed || m.model_id.eq_ignore_ascii_case(trimmed))
                else {
                    return format!(
                        "未找到槽位或模型 `{trimmed}`（发送 /provider 查看可用槽位、编号与 model_id）。"
                    );
                };
                (m.model_id.clone(), m.model_id.clone(), m.source_id.clone())
            }
        }
    };

    let resp = hub.test_connection(
        &state,
        &ProviderTestReq {
            source_id: Some(source_id),
            model_id: Some(model_id),
            draft_source: None,
            draft_model: None,
            allow_paid_probe: false,
        },
    );
    let model_name = resp.resolved_model.as_deref().unwrap_or("-");
    let status_text = resp
        .status_code
        .map(|s| s.to_string())
        .unwrap_or_else(|| "none".to_owned());
    if resp.ok {
        format!(
            "连通性测试通过：{label} ({model_name}) | HTTP {status_text} | {}ms | proxy={}",
            resp.latency_ms, resp.proxy_used
        )
    } else {
        let code = resp.error_code.as_deref().unwrap_or("error");
        let summary = resp.error_summary.as_deref().unwrap_or("request failed");
        format!(
            "连通性测试失败：{label} ({model_name}) | code={code} | HTTP {status_text} | {}ms | proxy={}\n原因：{summary}",
            resp.latency_ms, resp.proxy_used
        )
    }
}

/// Handle Owner private-chat `/provider` commands out-of-transaction before plugins and LLM.
/// Returns `Some(CheckedDecision)` when the input matches `/provider` (or `/provider ...`),
/// and `None` otherwise.
pub fn try_handle_provider_command(
    store: &Store,
    hub: &ProviderHub,
    mutation_lock: &Mutex<()>,
    view: &TurnView,
    now_ms: i64,
) -> Option<CheckedDecision> {
    let raw = view.presented.first()?.trim();
    let rest = raw.strip_prefix("/provider")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }

    let is_owner = store
        .is_owner_actor_public(&view.primary_actor)
        .unwrap_or(false)
        || (!view.audience.starts_with("onebot:") && view.primary_actor == "a");
    if !is_owner || view.kind != "private" {
        return Some(CheckedDecision::silent());
    }

    let tokens: Vec<&str> = rest.split_whitespace().collect();
    let reply = match tokens.as_slice() {
        [] | ["status" | "STATUS" | "list" | "LIST" | "ls" | "LS" | "状态" | "列表"] => {
            match store.load_provider_store_state() {
                Ok(state) => format_overview(&state, hub),
                Err(_) => "读取 Provider 配置失败，请稍后重试。".to_owned(),
            }
        }
        ["help" | "HELP" | "帮助" | "?"] => USAGE_TEXT.to_owned(),
        ["test" | "TEST" | "测试" | "测活"] => {
            "用法：/provider test <slot|编号|model_id>".to_owned()
        }
        ["test" | "TEST" | "测试" | "测活", target] => handle_test(store, hub, target),
        ["set" | "SET" | "切换", slot_arg, target_arg] => {
            handle_switch(store, hub, mutation_lock, slot_arg, target_arg, now_ms)
        }
        [slot_arg, target_arg] => {
            handle_switch(store, hub, mutation_lock, slot_arg, target_arg, now_ms)
        }
        _ => USAGE_TEXT.to_owned(),
    };
    Some(CheckedDecision::command_reply(reply))
}
