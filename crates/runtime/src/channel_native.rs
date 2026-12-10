//! Native channel group-administration & social feed runtime tools, out-of-tx command handlers,
//! L4 self-post context injection, and persona-voiced social feed draft/preview/publish orchestration.
//!
//! Hard invariants:
//! - 100% persona-neutral and account-neutral (zero hardcoded names, locations, or user IDs).
//! - Zero channel / social feed network I/O inside SQLite transactions.
//! - Zero cookies (`skey`/`p_skey`/`Cookie`) ever enter Rust storage, SQLite, or model prompts.
//! - Group-admin tools require per-group `feature_gates(scope, "qqadmin")` and real role checks.
//! - Social feed comment details are strictly confined to Owner private chats; delete/reply are Owner-private only.

use serde_json::{Value, json};
use silian_kernel::{
    CheckedDecision, RoleGateway, SideEffectClass, SocialFeedDraftRequest, Tool, ToolAuditMeta,
    ToolContext, ToolFact, ToolOutcomeStatus, ToolOutput, ToolRegistry, ToolSpec, TurnView,
    draft_and_review_social_feed_post,
};
use silian_protocol::{
    ChannelAdminConfig, ChannelControl, Error, GroupRole, SocialFeedConfig, SocialFeedPostView,
};
use silian_store_sqlite::{ChannelAdminAuditEntry, SocialFeedAuditEntry, Store};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

type CtrlSlot = Arc<Mutex<Option<Arc<dyn ChannelControl>>>>;

const DEFAULT_ADMIN_ACTION_TIMEOUT_MS: u64 = 8_000;
static RECORD_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_record_id(prefix: &str, now_ms: i64) -> String {
    let seq = RECORD_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{now_ms}-{seq}")
}

fn extract_channel_user_id(actor: &str) -> Option<&str> {
    actor
        .rsplit_once(":user:")
        .map(|(_, u)| u)
        .filter(|s| !s.is_empty())
}

fn validate_positive_numeric_id(raw: &str) -> Option<String> {
    let s = raw.trim().trim_start_matches('@');
    if s.is_empty() || s.starts_with('0') || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>()
        .ok()
        .filter(|&v| v > 0)
        .map(|v| v.to_string())
}

fn get_ctrl(slot: &CtrlSlot) -> Option<Arc<dyn ChannelControl>> {
    slot.lock().ok().and_then(|g| g.clone())
}

fn tool_err(provider: &str, status: ToolOutcomeStatus, reason: &str, detail: &str) -> ToolOutput {
    ToolOutput {
        status,
        content: json!({ "ok": false, "error": reason, "detail": detail }).to_string(),
        disclosable_facts: Vec::new(),
        availability_update: None,
        audit: ToolAuditMeta {
            provider: Some(provider.to_owned()),
            reason: Some(reason.to_owned()),
            ..ToolAuditMeta::default()
        },
    }
}

fn tool_ok(provider: &str, payload: Value, fact_text: Option<String>) -> ToolOutput {
    let facts = fact_text
        .into_iter()
        .map(|text| ToolFact {
            id: "t1".into(),
            text,
            url: None,
            label: Some(provider.to_owned()),
        })
        .collect();
    ToolOutput {
        status: ToolOutcomeStatus::Ok,
        content: payload.to_string(),
        disclosable_facts: facts,
        availability_update: None,
        audit: ToolAuditMeta {
            provider: Some(provider.to_owned()),
            attempts: 1,
            result_count: 1,
            ..ToolAuditMeta::default()
        },
    }
}

fn preview_text(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let mut out: String = trimmed.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

// ---------- 1. Channel Group-Admin Tools ----------

struct ChannelGetMyGroupPermissionsTool {
    store: Arc<Store>,
}

impl Tool for ChannelGetMyGroupPermissionsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "channel_get_my_group_permissions".into(),
            description:
                "Inspect the bot's actual role and moderation permission in the current group."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ReadOnlyLocal,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: None,
        }
    }

    fn is_available(&self, ctx: &ToolContext<'_>) -> bool {
        ctx.audience_kind == "group"
    }

    fn execute(&self, ctx: &ToolContext<'_>, _arguments: &Value) -> ToolOutput {
        if ctx.audience_kind != "group" {
            return tool_err(
                "channel_admin",
                ToolOutcomeStatus::Forbidden,
                "group_only",
                "仅群聊可用",
            );
        }
        let Ok((ck, _inst, self_id, peer_kind, peer_id)) = self
            .store
            .lookup_conversation_route_public(ctx.conversation)
        else {
            return tool_err(
                "channel_admin",
                ToolOutcomeStatus::ExecutionError,
                "route_lookup_failed",
                "查询群路由失败",
            );
        };
        if ck != "onebot" || peer_kind.as_deref() != Some("group") {
            return tool_err(
                "channel_admin",
                ToolOutcomeStatus::Forbidden,
                "not_channel_group",
                "非通道群会话",
            );
        }
        let group_id = peer_id.unwrap_or_default();
        let bot_role = self
            .store
            .get_group_member_role(ctx.conversation, &self_id)
            .ok()
            .flatten()
            .map(|m| m.role);
        let moderation_enabled = self
            .store
            .is_feature_enabled_for_conv(ctx.conversation, "qqadmin")
            .unwrap_or(false);
        let (cfg, _, _) = self
            .store
            .load_channel_admin_config()
            .unwrap_or_else(|_| (ChannelAdminConfig::default(), 0, "default".into()));
        let can_mod = bot_role.is_some_and(|r| r.can_moderate()) && moderation_enabled;
        tool_ok(
            "channel_admin",
            json!({
                "group_id": group_id,
                "bot_role": bot_role.map(|r| r.as_str()).unwrap_or("unknown"),
                "can_moderate": can_mod,
                "moderation_enabled": moderation_enabled,
                "proactive_moderation_enabled": cfg.proactive_moderation_enabled,
            }),
            Some(format!(
                "群 {group_id} 中你的真实身份是{}，本群群管开关={}。",
                bot_role.map(|r| r.zh_label()).unwrap_or("未知"),
                if moderation_enabled { "开" } else { "关" }
            )),
        )
    }
}

struct ChannelGetGroupMemberRoleTool {
    store: Arc<Store>,
}

impl Tool for ChannelGetGroupMemberRoleTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "channel_get_group_member_role".into(),
            description: "Look up a member's real role (owner/admin/member) in the current group."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "user_id": { "type": "string", "description": "Target channel member user ID" }
                },
                "required": ["user_id"],
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ReadOnlyLocal,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: None,
        }
    }

    fn is_available(&self, ctx: &ToolContext<'_>) -> bool {
        ctx.audience_kind == "group"
    }

    fn execute(&self, ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        if ctx.audience_kind != "group" {
            return tool_err(
                "channel_admin",
                ToolOutcomeStatus::Forbidden,
                "group_only",
                "仅群聊可用",
            );
        }
        let Some(uid) = arguments
            .get("user_id")
            .and_then(Value::as_str)
            .and_then(validate_positive_numeric_id)
        else {
            return tool_err(
                "channel_admin",
                ToolOutcomeStatus::InvalidArgs,
                "invalid_user_id",
                "无效用户 ID",
            );
        };
        match self.store.get_group_member_role(ctx.conversation, &uid) {
            Ok(Some(info)) => tool_ok(
                "channel_admin",
                json!({
                    "user_id": info.user_id,
                    "role": info.role.as_str(),
                    "nick": info.nick,
                    "card": info.card,
                }),
                Some(format!("成员 {uid} 的群内身份是{}。", info.role.zh_label())),
            ),
            Ok(None) => tool_err(
                "channel_admin",
                ToolOutcomeStatus::NotFound,
                "member_not_found",
                "未在群成员列表中找到该用户",
            ),
            Err(_) => tool_err(
                "channel_admin",
                ToolOutcomeStatus::ExecutionError,
                "db_error",
                "查询成员失败",
            ),
        }
    }
}

struct ChannelMuteMemberTool {
    store: Arc<Store>,
    ctrl: CtrlSlot,
}

impl Tool for ChannelMuteMemberTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "channel_mute_member".into(),
            description: "Proactively mute a regular group member for a bounded duration when moderation is enabled and the bot is a group admin/owner.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "user_id": { "type": "string", "description": "Target member user_id (member only)" },
                    "duration_sec": { "type": "integer", "minimum": 1, "maximum": 86400, "description": "Mute duration in seconds" },
                    "reason": { "type": "string", "description": "Short moderation reason" }
                },
                "required": ["user_id", "reason"],
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ExternalWrite,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: None,
        }
    }

    fn is_available(&self, ctx: &ToolContext<'_>) -> bool {
        if ctx.audience_kind != "group" {
            return false;
        }
        let (cfg, _, _) = self
            .store
            .load_channel_admin_config()
            .unwrap_or_else(|_| (ChannelAdminConfig::default(), 0, "default".into()));
        cfg.proactive_moderation_enabled
            && self
                .store
                .is_feature_enabled_for_conv(ctx.conversation, "qqadmin")
                .unwrap_or(false)
    }

    fn execute(&self, ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        execute_group_ban_checked(&self.store, &self.ctrl, ctx, arguments, true)
    }
}

struct ChannelSetGroupBanTool {
    store: Arc<Store>,
    ctrl: CtrlSlot,
}

impl Tool for ChannelSetGroupBanTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "channel_set_group_ban".into(),
            description: "Mute or unmute a regular group member when explicitly requested by a verified bot owner or group admin/owner.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "user_id": { "type": "string", "description": "Target member user_id (member only)" },
                    "duration_sec": { "type": "integer", "minimum": 0, "maximum": 2592000, "description": "Mute duration in seconds (0 to unmute)" },
                    "reason": { "type": "string", "description": "Short reason" }
                },
                "required": ["user_id", "duration_sec"],
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ExternalWrite,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: None,
        }
    }

    fn is_available(&self, ctx: &ToolContext<'_>) -> bool {
        ctx.audience_kind == "group"
            && self
                .store
                .is_feature_enabled_for_conv(ctx.conversation, "qqadmin")
                .unwrap_or(false)
    }

    fn execute(&self, ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        execute_group_ban_checked(&self.store, &self.ctrl, ctx, arguments, false)
    }
}

fn execute_group_ban_checked(
    store: &Store,
    ctrl_slot: &CtrlSlot,
    ctx: &ToolContext<'_>,
    arguments: &Value,
    proactive: bool,
) -> ToolOutput {
    let via = if proactive {
        "ai_proactive"
    } else {
        "ai_requested"
    };
    let requester_uid = extract_channel_user_id(ctx.actor).unwrap_or(ctx.actor);
    let reason = arguments
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let Some(target_uid) = arguments
        .get("user_id")
        .and_then(Value::as_str)
        .and_then(validate_positive_numeric_id)
    else {
        return tool_err(
            "channel_admin",
            ToolOutcomeStatus::InvalidArgs,
            "invalid_user_id",
            "无效目标用户 ID",
        );
    };
    let (cfg, _, _) = store
        .load_channel_admin_config()
        .unwrap_or_else(|_| (ChannelAdminConfig::default(), 0, "default".into()));
    let duration_sec: u32 = if proactive {
        let raw = arguments
            .get("duration_sec")
            .and_then(Value::as_u64)
            .unwrap_or(u64::from(cfg.default_mute_seconds));
        let capped = raw.min(u64::from(cfg.max_mute_seconds)).max(1);
        u32::try_from(capped).unwrap_or(cfg.default_mute_seconds)
    } else {
        let raw = arguments
            .get("duration_sec")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        u32::try_from(raw.min(2_592_000)).unwrap_or(0)
    };
    let action_kind = if duration_sec == 0 { "unmute" } else { "mute" };

    let Ok((ck, _inst, self_id, peer_kind, peer_id)) =
        store.lookup_conversation_route_public(ctx.conversation)
    else {
        return tool_err(
            "channel_admin",
            ToolOutcomeStatus::ExecutionError,
            "route_lookup_failed",
            "群路由查询失败",
        );
    };
    let group_id = peer_id.unwrap_or_default();
    let record = |status: &str, audit_reason: &str| {
        let _ = store.record_channel_admin_audit(&ChannelAdminAuditEntry {
            conversation: ctx.conversation.to_owned(),
            group_id: group_id.clone(),
            action_kind: action_kind.into(),
            via: via.into(),
            requester_id: requester_uid.to_owned(),
            target_id: target_uid.clone(),
            duration_sec: Some(i64::from(duration_sec)),
            reason: if audit_reason.is_empty() {
                reason.clone()
            } else {
                audit_reason.to_owned()
            },
            status: status.into(),
            created_at: ctx.now_ms,
        });
    };

    if ctx.audience_kind != "group"
        || ck != "onebot"
        || peer_kind.as_deref() != Some("group")
        || group_id.is_empty()
    {
        record("denied_scope", "not_channel_group");
        return tool_err(
            "channel_admin",
            ToolOutcomeStatus::Forbidden,
            "group_only",
            "仅限通道群聊执行",
        );
    }
    if !store
        .is_feature_enabled_for_conv(ctx.conversation, "qqadmin")
        .unwrap_or(false)
    {
        record("denied_feature", "moderation_disabled");
        return tool_err(
            "channel_admin",
            ToolOutcomeStatus::DeniedFeature,
            "moderation_disabled",
            "本群未开启群管功能",
        );
    }
    if proactive && !cfg.proactive_moderation_enabled {
        record("denied_feature", "proactive_moderation_disabled");
        return tool_err(
            "channel_admin",
            ToolOutcomeStatus::DeniedFeature,
            "proactive_moderation_disabled",
            "未开启自主禁言",
        );
    }
    if target_uid == self_id {
        record("denied_target", "cannot_target_self");
        return tool_err(
            "channel_admin",
            ToolOutcomeStatus::Forbidden,
            "cannot_target_self",
            "不能对自己执行禁言",
        );
    }
    let bot_role = store
        .get_group_member_role(ctx.conversation, &self_id)
        .ok()
        .flatten()
        .map(|m| m.role);
    if !bot_role.is_some_and(|r| r.can_moderate()) {
        record("denied_bot_role", "bot_not_admin");
        return tool_err(
            "channel_admin",
            ToolOutcomeStatus::Forbidden,
            "bot_not_admin",
            "机器人不是本群管理员或群主",
        );
    }

    // For requester-triggered bans, strictly require verified Owner or group admin/owner (ZERO bypass!).
    if !proactive {
        let is_owner = store.is_owner_actor_public(ctx.actor).unwrap_or(false);
        let req_role = store
            .get_group_member_role(ctx.conversation, requester_uid)
            .ok()
            .flatten()
            .map(|m| m.role);
        if !is_owner && !req_role.is_some_and(|r| r.can_moderate()) {
            record("denied_requester_role", "requester_not_authorized");
            return tool_err(
                "channel_admin",
                ToolOutcomeStatus::Forbidden,
                "requester_not_authorized",
                "仅机器人主人或本群管理员可请求执行群禁言",
            );
        }
    }

    // Target MUST be a verified regular member (never admin, owner, or unknown).
    let target_role = store
        .get_group_member_role(ctx.conversation, &target_uid)
        .ok()
        .flatten()
        .map(|m| m.role);
    if target_role != Some(GroupRole::Member) {
        record("denied_target_role", "target_not_regular_member");
        return tool_err(
            "channel_admin",
            ToolOutcomeStatus::Forbidden,
            "target_not_regular_member",
            "只能对普通群成员执行禁言，不能对群主、管理员或未知成员操作",
        );
    }

    // Anti-runaway sliding window gate for AI proactive mutes.
    if proactive {
        let since_ms = ctx.now_ms.saturating_sub(cfg.mute_window_ms);
        let recent = store
            .count_recent_proactive_mutes(&group_id, since_ms)
            .unwrap_or(u32::MAX);
        if recent >= cfg.max_mutes_per_window {
            record("rate_limited", "proactive_mute_window_exhausted");
            return tool_err(
                "channel_admin",
                ToolOutcomeStatus::RateLimited,
                "proactive_mute_window_exhausted",
                "本群近期自动禁言次数已达上限，已触发防失控保护",
            );
        }
    }

    let Some(ctrl) = get_ctrl(ctrl_slot) else {
        record("unavailable", "channel_offline");
        return tool_err(
            "channel_admin",
            ToolOutcomeStatus::NetworkError,
            "channel_offline",
            "通道连接未就绪",
        );
    };
    match ctrl.set_group_ban(
        &group_id,
        &target_uid,
        duration_sec,
        DEFAULT_ADMIN_ACTION_TIMEOUT_MS,
    ) {
        Ok(()) => {
            record("ok", "");
            let desc = if duration_sec == 0 {
                format!("已解除群 {group_id} 成员 {target_uid} 的禁言。")
            } else {
                format!("已将群 {group_id} 成员 {target_uid} 禁言 {duration_sec} 秒。")
            };
            tool_ok(
                "channel_admin",
                json!({
                    "ok": true,
                    "group_id": group_id,
                    "user_id": target_uid,
                    "duration_sec": duration_sec,
                }),
                Some(desc),
            )
        }
        Err(e) => {
            record("failed", &format!("{e:?}"));
            tool_err(
                "channel_admin",
                ToolOutcomeStatus::ExecutionError,
                "channel_call_failed",
                "执行禁言失败",
            )
        }
    }
}

struct ChannelRecallMsgTool {
    store: Arc<Store>,
    ctrl: CtrlSlot,
}

impl Tool for ChannelRecallMsgTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "channel_recall_msg".into(),
            description: "Recall a channel message by platform message_id when requested by an authorized owner/group admin.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "message_id": { "type": "string", "description": "Platform message_id to recall" }
                },
                "required": ["message_id"],
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ExternalWrite,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: None,
        }
    }

    fn is_available(&self, ctx: &ToolContext<'_>) -> bool {
        ctx.audience_kind == "group"
            && self
                .store
                .is_feature_enabled_for_conv(ctx.conversation, "qqadmin")
                .unwrap_or(false)
    }

    fn execute(&self, ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        let requester_uid = extract_channel_user_id(ctx.actor).unwrap_or(ctx.actor);
        let Some(mid) = arguments
            .get("message_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return tool_err(
                "channel_admin",
                ToolOutcomeStatus::InvalidArgs,
                "invalid_message_id",
                "缺少 message_id",
            );
        };
        let Ok((ck, _inst, _self_id, peer_kind, peer_id)) = self
            .store
            .lookup_conversation_route_public(ctx.conversation)
        else {
            return tool_err(
                "channel_admin",
                ToolOutcomeStatus::ExecutionError,
                "route_lookup_failed",
                "路由查询失败",
            );
        };
        let group_id = peer_id.unwrap_or_default();
        if ctx.audience_kind != "group" || ck != "onebot" || peer_kind.as_deref() != Some("group") {
            return tool_err(
                "channel_admin",
                ToolOutcomeStatus::Forbidden,
                "group_only",
                "仅群聊可用",
            );
        }
        let is_owner = self.store.is_owner_actor_public(ctx.actor).unwrap_or(false);
        let req_role = self
            .store
            .get_group_member_role(ctx.conversation, requester_uid)
            .ok()
            .flatten()
            .map(|m| m.role);
        if !is_owner && !req_role.is_some_and(|r| r.can_moderate()) {
            let _ = self
                .store
                .record_channel_admin_audit(&ChannelAdminAuditEntry {
                    conversation: ctx.conversation.to_owned(),
                    group_id,
                    action_kind: "recall".into(),
                    via: "ai_requested".into(),
                    requester_id: requester_uid.to_owned(),
                    target_id: mid.to_owned(),
                    duration_sec: None,
                    reason: "requester_not_authorized".into(),
                    status: "denied_requester_role".into(),
                    created_at: ctx.now_ms,
                });
            return tool_err(
                "channel_admin",
                ToolOutcomeStatus::Forbidden,
                "requester_not_authorized",
                "无撤回权限",
            );
        }
        let Some(ctrl) = get_ctrl(&self.ctrl) else {
            return tool_err(
                "channel_admin",
                ToolOutcomeStatus::NetworkError,
                "channel_offline",
                "通道未就绪",
            );
        };
        match ctrl.delete_msg(mid, DEFAULT_ADMIN_ACTION_TIMEOUT_MS) {
            Ok(()) => {
                let _ = self
                    .store
                    .record_channel_admin_audit(&ChannelAdminAuditEntry {
                        conversation: ctx.conversation.to_owned(),
                        group_id,
                        action_kind: "recall".into(),
                        via: "ai_requested".into(),
                        requester_id: requester_uid.to_owned(),
                        target_id: mid.to_owned(),
                        duration_sec: None,
                        reason: String::new(),
                        status: "ok".into(),
                        created_at: ctx.now_ms,
                    });
                tool_ok(
                    "channel_admin",
                    json!({ "ok": true, "message_id": mid }),
                    Some("已撤回指定消息。".into()),
                )
            }
            Err(_) => tool_err(
                "channel_admin",
                ToolOutcomeStatus::ExecutionError,
                "channel_call_failed",
                "撤回失败",
            ),
        }
    }
}

// ---------- 2. Social Feed Tools ----------

struct SocialFeedViewMyPostsTool {
    store: Arc<Store>,
    ctrl: CtrlSlot,
}

impl Tool for SocialFeedViewMyPostsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "social_feed_view_my_posts".into(),
            description: "View the bot's own recent social feed posts. Comment details are only included in Owner private chats.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 10 }
                },
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ReadOnlyExternal,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: None,
        }
    }

    fn is_available(&self, _ctx: &ToolContext<'_>) -> bool {
        self.store
            .load_social_feed_config()
            .map(|(c, _, _)| c.enabled && c.llm_manage_enabled)
            .unwrap_or(false)
    }

    fn execute(&self, ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        let (cfg, _, _) = self
            .store
            .load_social_feed_config()
            .unwrap_or_else(|_| (SocialFeedConfig::default(), 0, "default".into()));
        if !cfg.enabled {
            return tool_err(
                "social_feed",
                ToolOutcomeStatus::Disabled,
                "social_feed_disabled",
                "动态空间功能未开启",
            );
        }
        let Some(ctrl) = get_ctrl(&self.ctrl) else {
            return tool_err(
                "social_feed",
                ToolOutcomeStatus::NetworkError,
                "channel_offline",
                "通道未就绪",
            );
        };
        let limit = arguments
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(5)
            .clamp(1, 10) as usize;
        let is_owner_private = ctx.audience_kind == "private"
            && self.store.is_owner_actor_public(ctx.actor).unwrap_or(false);
        match ctrl.social_feed_list_self(limit, false, cfg.action_timeout_ms) {
            Ok(mut posts) => {
                // Hard privacy invariant: NEVER expose comment details outside Owner private chat!
                if !is_owner_private {
                    for p in &mut posts {
                        p.comments.clear();
                    }
                }
                let summary = format_posts_for_context(&posts, is_owner_private);
                tool_ok(
                    "social_feed",
                    json!({ "posts": posts, "comments_included": is_owner_private }),
                    Some(summary),
                )
            }
            Err(_) => tool_err(
                "social_feed",
                ToolOutcomeStatus::NetworkError,
                "social_feed_fetch_failed",
                "获取个人动态失败",
            ),
        }
    }
}

struct SocialFeedDeleteMyPostTool {
    store: Arc<Store>,
    ctrl: CtrlSlot,
}

impl Tool for SocialFeedDeleteMyPostTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "social_feed_delete_my_post".into(),
            description:
                "Delete one of the bot's own social feed posts by tid (strictly Owner private chat only)."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "tid": { "type": "string", "description": "Social feed post tid" }
                },
                "required": ["tid"],
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ExternalWrite,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: None,
        }
    }

    fn is_available(&self, ctx: &ToolContext<'_>) -> bool {
        ctx.audience_kind == "private"
            && self.store.is_owner_actor_public(ctx.actor).unwrap_or(false)
            && self
                .store
                .load_social_feed_config()
                .map(|(c, _, _)| c.enabled && c.llm_manage_enabled)
                .unwrap_or(false)
    }

    fn execute(&self, ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        if ctx.audience_kind != "private"
            || !self.store.is_owner_actor_public(ctx.actor).unwrap_or(false)
        {
            return tool_err(
                "social_feed",
                ToolOutcomeStatus::Forbidden,
                "owner_private_only",
                "仅主人私聊可删动态",
            );
        }
        let (cfg, _, _) = self
            .store
            .load_social_feed_config()
            .unwrap_or_else(|_| (SocialFeedConfig::default(), 0, "default".into()));
        if !cfg.enabled {
            return tool_err(
                "social_feed",
                ToolOutcomeStatus::Disabled,
                "social_feed_disabled",
                "动态空间功能未开启",
            );
        }
        let Some(tid) = arguments
            .get("tid")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return tool_err(
                "social_feed",
                ToolOutcomeStatus::InvalidArgs,
                "missing_tid",
                "缺少 tid",
            );
        };
        let Some(ctrl) = get_ctrl(&self.ctrl) else {
            return tool_err(
                "social_feed",
                ToolOutcomeStatus::NetworkError,
                "channel_offline",
                "通道未就绪",
            );
        };
        match ctrl.social_feed_delete_post(tid, cfg.action_timeout_ms) {
            Ok(()) => {
                let _ = self.store.record_social_feed_audit(&SocialFeedAuditEntry {
                    record_id: next_record_id("sf-del", ctx.now_ms),
                    tid: Some(tid.to_owned()),
                    trigger_kind: "delete".into(),
                    status: "deleted".into(),
                    content_preview: format!("delete tid={tid}"),
                    review_reason: None,
                    created_at: ctx.now_ms,
                    updated_at: ctx.now_ms,
                });
                tool_ok(
                    "social_feed",
                    json!({ "ok": true, "tid": tid }),
                    Some(format!("已删除动态 {tid}。")),
                )
            }
            Err(_) => tool_err(
                "social_feed",
                ToolOutcomeStatus::ExecutionError,
                "delete_failed",
                "删除动态失败",
            ),
        }
    }
}

struct SocialFeedReplyCommentTool {
    store: Arc<Store>,
    ctrl: CtrlSlot,
}

impl Tool for SocialFeedReplyCommentTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "social_feed_reply_comment".into(),
            description:
                "Reply to a comment on the bot's own social feed post (strictly Owner private chat only)."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "tid": { "type": "string" },
                    "target_id": { "type": "string" },
                    "comment_id": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["tid", "target_id", "content"],
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ExternalWrite,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: None,
        }
    }

    fn is_available(&self, ctx: &ToolContext<'_>) -> bool {
        ctx.audience_kind == "private"
            && self.store.is_owner_actor_public(ctx.actor).unwrap_or(false)
            && self
                .store
                .load_social_feed_config()
                .map(|(c, _, _)| c.enabled && c.llm_manage_enabled)
                .unwrap_or(false)
    }

    fn execute(&self, ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        if ctx.audience_kind != "private"
            || !self.store.is_owner_actor_public(ctx.actor).unwrap_or(false)
        {
            return tool_err(
                "social_feed",
                ToolOutcomeStatus::Forbidden,
                "owner_private_only",
                "仅主人私聊可回复动态评论",
            );
        }
        let (cfg, _, _) = self
            .store
            .load_social_feed_config()
            .unwrap_or_else(|_| (SocialFeedConfig::default(), 0, "default".into()));
        if !cfg.enabled {
            return tool_err(
                "social_feed",
                ToolOutcomeStatus::Disabled,
                "social_feed_disabled",
                "动态空间功能未开启",
            );
        }
        let Some(tid) = arguments
            .get("tid")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return tool_err(
                "social_feed",
                ToolOutcomeStatus::InvalidArgs,
                "missing_tid",
                "缺少 tid",
            );
        };
        let Some(target_id) = arguments
            .get("target_id")
            .or_else(|| arguments.get("target_uin"))
            .and_then(Value::as_str)
            .and_then(validate_positive_numeric_id)
        else {
            return tool_err(
                "social_feed",
                ToolOutcomeStatus::InvalidArgs,
                "invalid_target_id",
                "无效目标用户 ID",
            );
        };
        let Some(content) = arguments
            .get("content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return tool_err(
                "social_feed",
                ToolOutcomeStatus::InvalidArgs,
                "missing_content",
                "缺少回复内容",
            );
        };
        let comment_id = arguments.get("comment_id").and_then(Value::as_str);
        let Some(ctrl) = get_ctrl(&self.ctrl) else {
            return tool_err(
                "social_feed",
                ToolOutcomeStatus::NetworkError,
                "channel_offline",
                "通道未就绪",
            );
        };
        match ctrl.social_feed_reply_comment(
            tid,
            &target_id,
            comment_id,
            content,
            cfg.action_timeout_ms,
        ) {
            Ok(()) => {
                let _ = self.store.record_social_feed_audit(&SocialFeedAuditEntry {
                    record_id: next_record_id("sf-rep", ctx.now_ms),
                    tid: Some(tid.to_owned()),
                    trigger_kind: "reply_comment".into(),
                    status: "published".into(),
                    content_preview: preview_text(content, 120),
                    review_reason: None,
                    created_at: ctx.now_ms,
                    updated_at: ctx.now_ms,
                });
                tool_ok(
                    "social_feed",
                    json!({ "ok": true, "tid": tid }),
                    Some("已回复该条动态评论。".into()),
                )
            }
            Err(_) => tool_err(
                "social_feed",
                ToolOutcomeStatus::ExecutionError,
                "reply_failed",
                "回复评论失败",
            ),
        }
    }
}

struct SocialFeedViewFeedTool {
    store: Arc<Store>,
    ctrl: CtrlSlot,
}

impl Tool for SocialFeedViewFeedTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "social_feed_view_feed".into(),
            description: "Read-only lookup of a target user's public social feed posts.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "target_id": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 10 }
                },
                "required": ["target_id"],
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ReadOnlyExternal,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: None,
        }
    }

    fn is_available(&self, _ctx: &ToolContext<'_>) -> bool {
        self.store
            .load_social_feed_config()
            .map(|(c, _, _)| c.enabled && c.llm_manage_enabled)
            .unwrap_or(false)
    }

    fn execute(&self, _ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        let (cfg, _, _) = self
            .store
            .load_social_feed_config()
            .unwrap_or_else(|_| (SocialFeedConfig::default(), 0, "default".into()));
        if !cfg.enabled {
            return tool_err(
                "social_feed",
                ToolOutcomeStatus::Disabled,
                "social_feed_disabled",
                "动态空间功能未开启",
            );
        }
        let Some(target_id) = arguments
            .get("target_id")
            .or_else(|| arguments.get("target_uin"))
            .and_then(Value::as_str)
            .and_then(validate_positive_numeric_id)
        else {
            return tool_err(
                "social_feed",
                ToolOutcomeStatus::InvalidArgs,
                "invalid_target_id",
                "无效目标用户 ID",
            );
        };
        let limit = arguments
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(5)
            .clamp(1, 10) as usize;
        let Some(ctrl) = get_ctrl(&self.ctrl) else {
            return tool_err(
                "social_feed",
                ToolOutcomeStatus::NetworkError,
                "channel_offline",
                "通道未就绪",
            );
        };
        match ctrl.social_feed_view_feed(Some(&target_id), limit, cfg.action_timeout_ms) {
            Ok(mut posts) => {
                for p in &mut posts {
                    p.comments.clear();
                }
                let summary = format_posts_for_context(&posts, false);
                tool_ok(
                    "social_feed",
                    json!({ "target_id": target_id, "posts": posts }),
                    Some(summary),
                )
            }
            Err(_) => tool_err(
                "social_feed",
                ToolOutcomeStatus::NetworkError,
                "feed_fetch_failed",
                "查看对方动态失败",
            ),
        }
    }
}

pub fn register_channel_native_tools(reg: &mut ToolRegistry, store: Arc<Store>, ctrl: CtrlSlot) {
    reg.register(Arc::new(ChannelGetMyGroupPermissionsTool {
        store: store.clone(),
    }));
    reg.register(Arc::new(ChannelGetGroupMemberRoleTool {
        store: store.clone(),
    }));
    reg.register(Arc::new(ChannelMuteMemberTool {
        store: store.clone(),
        ctrl: ctrl.clone(),
    }));
    reg.register(Arc::new(ChannelSetGroupBanTool {
        store: store.clone(),
        ctrl: ctrl.clone(),
    }));
    reg.register(Arc::new(ChannelRecallMsgTool {
        store: store.clone(),
        ctrl: ctrl.clone(),
    }));
    reg.register(Arc::new(SocialFeedViewMyPostsTool {
        store: store.clone(),
        ctrl: ctrl.clone(),
    }));
    reg.register(Arc::new(SocialFeedDeleteMyPostTool {
        store: store.clone(),
        ctrl: ctrl.clone(),
    }));
    reg.register(Arc::new(SocialFeedReplyCommentTool {
        store: store.clone(),
        ctrl: ctrl.clone(),
    }));
    reg.register(Arc::new(SocialFeedViewFeedTool { store, ctrl }));
}

// ---------- 3. Social Feed L4 Context Injection & Persona Drafting ----------

pub fn format_posts_for_context(posts: &[SocialFeedPostView], include_comments: bool) -> String {
    if posts.is_empty() {
        return "暂无最近动态。".into();
    }
    let mut lines: Vec<String> = Vec::new();
    for (idx, p) in posts.iter().take(5).enumerate() {
        let mut line = format!(
            "{}. [tid={}] {} (图:{}, 评:{})",
            idx + 1,
            p.tid,
            preview_text(&p.content, 80),
            p.image_count,
            p.comments.len()
        );
        if include_comments && !p.comments.is_empty() {
            let cs: Vec<String> = p
                .comments
                .iter()
                .take(3)
                .map(|c| format!("{}: {}", c.author_name, preview_text(&c.content, 40)))
                .collect();
            line.push_str(&format!(" | 评论: {}", cs.join("；")));
        }
        lines.push(line);
    }
    lines.join("\n")
}

/// Out-of-tx L4 `social_feed_self_context` injection when the user mentions social feed / posts.
/// Comments are STRICTLY included only in Owner private chats.
pub fn maybe_inject_social_feed_self_context(
    store: &Store,
    ctrl_slot: &CtrlSlot,
    view: &mut TurnView,
) {
    let Some(ref mut persona) = view.persona else {
        return;
    };
    let (cfg, _, _) = match store.load_social_feed_config() {
        Ok(v) => v,
        Err(_) => return,
    };
    if !cfg.enabled || !cfg.inject_recent_posts {
        return;
    }
    let mentions_feed = view.presented.iter().any(|m| {
        m.contains("说说") || m.contains("空间") || m.contains("动态") || m.contains("评论")
    });
    if !mentions_feed {
        return;
    }
    let Some(ctrl) = get_ctrl(ctrl_slot) else {
        return;
    };
    let is_owner_private = view.kind == "private"
        && store
            .is_owner_actor_public(&view.primary_actor)
            .unwrap_or(false);
    let limit = cfg.inject_recent_posts_limit.clamp(1, 5);
    if let Ok(mut posts) = ctrl.social_feed_list_self(limit, false, cfg.action_timeout_ms)
        && !posts.is_empty()
    {
        if !is_owner_private {
            for p in &mut posts {
                p.comments.clear();
            }
        }
        persona.social_feed_self_context = Some(format_posts_for_context(&posts, is_owner_private));
    }
}

/// Draft (and optionally publish when `!force_dry_run && cfg.enabled && !cfg.dry_run`) a persona-voiced
/// social feed post via `Role::Express` + `check_output_guards` + `Role::Review`.
pub fn run_social_feed_draft_or_publish(
    store: &Store,
    ctrl_slot: &CtrlSlot,
    gateway: &dyn RoleGateway,
    topic_hint: &str,
    trigger_kind: &str,
    force_dry_run: bool,
    now_ms: i64,
) -> Result<Value, Error> {
    let (cfg, _, _) = store.load_social_feed_config()?;
    let effective_dry_run = force_dry_run || cfg.dry_run || !cfg.enabled;
    let record_id = next_record_id("sf", now_ms);

    if !effective_dry_run {
        let day_start = silian_world::local_day_start_ms(now_ms, store.world_tz_offset_ms());
        let (today_count, last_at) = store.count_social_feed_published_since(day_start)?;
        if today_count >= cfg.daily_publish_limit {
            store.record_social_feed_audit(&SocialFeedAuditEntry {
                record_id: record_id.clone(),
                tid: None,
                trigger_kind: trigger_kind.into(),
                status: "failed".into(),
                content_preview: preview_text(topic_hint, 80),
                review_reason: Some("daily_budget_reached".into()),
                created_at: now_ms,
                updated_at: now_ms,
            })?;
            return Ok(json!({
                "ok": false,
                "status": "budget_exhausted",
                "record_id": record_id,
                "reason": "daily_budget_reached",
            }));
        }
        if let Some(prev) = last_at
            && now_ms.saturating_sub(prev) < cfg.min_publish_interval_ms
        {
            store.record_social_feed_audit(&SocialFeedAuditEntry {
                record_id: record_id.clone(),
                tid: None,
                trigger_kind: trigger_kind.into(),
                status: "failed".into(),
                content_preview: preview_text(topic_hint, 80),
                review_reason: Some("min_interval_not_elapsed".into()),
                created_at: now_ms,
                updated_at: now_ms,
            })?;
            return Ok(json!({
                "ok": false,
                "status": "cooldown",
                "record_id": record_id,
                "reason": "min_interval_not_elapsed",
            }));
        }
    }

    let (persona, guards, facts) = store.load_social_feed_draft_context(now_ms)?;
    let hint = if topic_hint.trim().is_empty() {
        "记录此刻的一点日常感受".to_owned()
    } else {
        topic_hint.trim().to_owned()
    };
    let req = SocialFeedDraftRequest {
        request_id: record_id.clone(),
        topic_hint: hint,
        permitted_claims: facts,
        persona,
        persona_guard_snippets: guards,
    };
    let outcome = draft_and_review_social_feed_post(gateway, &req, || now_ms);
    for audit in &outcome.audits {
        let _ = silian_kernel::DecisionStore::record_call_audit(store, audit);
    }
    let draft_text = match outcome.draft {
        Ok(t) => t,
        Err(reason) => {
            store.record_social_feed_audit(&SocialFeedAuditEntry {
                record_id: record_id.clone(),
                tid: None,
                trigger_kind: trigger_kind.into(),
                status: "blocked_review".into(),
                content_preview: String::new(),
                review_reason: Some(reason.into()),
                created_at: now_ms,
                updated_at: now_ms,
            })?;
            return Ok(json!({
                "ok": false,
                "status": "blocked_review",
                "record_id": record_id,
                "reason": reason,
            }));
        }
    };

    if effective_dry_run {
        store.record_social_feed_audit(&SocialFeedAuditEntry {
            record_id: record_id.clone(),
            tid: None,
            trigger_kind: trigger_kind.into(),
            status: "dry_run".into(),
            content_preview: preview_text(&draft_text, 160),
            review_reason: None,
            created_at: now_ms,
            updated_at: now_ms,
        })?;
        return Ok(json!({
            "ok": true,
            "status": "dry_run",
            "record_id": record_id,
            "draft": draft_text,
            "published": false,
        }));
    }

    let Some(ctrl) = get_ctrl(ctrl_slot) else {
        store.record_social_feed_audit(&SocialFeedAuditEntry {
            record_id: record_id.clone(),
            tid: None,
            trigger_kind: trigger_kind.into(),
            status: "failed".into(),
            content_preview: preview_text(&draft_text, 160),
            review_reason: Some("channel_offline".into()),
            created_at: now_ms,
            updated_at: now_ms,
        })?;
        return Ok(json!({
            "ok": false,
            "status": "failed",
            "record_id": record_id,
            "draft": draft_text,
            "reason": "channel_offline",
        }));
    };

    match ctrl.social_feed_publish(&draft_text, &[], cfg.action_timeout_ms) {
        Ok(tid) => {
            store.record_social_feed_audit(&SocialFeedAuditEntry {
                record_id: record_id.clone(),
                tid: Some(tid.clone()),
                trigger_kind: trigger_kind.into(),
                status: "published".into(),
                content_preview: preview_text(&draft_text, 160),
                review_reason: None,
                created_at: now_ms,
                updated_at: now_ms,
            })?;
            let _ = store.record_external_life_event(
                "social_feed_post",
                &format!("发了一条动态：{}", preview_text(&draft_text, 80)),
                now_ms,
            );
            Ok(json!({
                "ok": true,
                "status": "published",
                "record_id": record_id,
                "tid": tid,
                "draft": draft_text,
                "published": true,
            }))
        }
        Err(e) => {
            store.record_social_feed_audit(&SocialFeedAuditEntry {
                record_id: record_id.clone(),
                tid: None,
                trigger_kind: trigger_kind.into(),
                status: "failed".into(),
                content_preview: preview_text(&draft_text, 160),
                review_reason: Some(format!("{e:?}")),
                created_at: now_ms,
                updated_at: now_ms,
            })?;
            Ok(json!({
                "ok": false,
                "status": "failed",
                "record_id": record_id,
                "draft": draft_text,
                "reason": format!("{e:?}"),
            }))
        }
    }
}

// ---------- 4. Out-of-Tx Command Dispatcher (Group Admin & Social Feed) ----------

/// Check whether `view` is an out-of-transaction channel-native command (`/禁言`, `/解禁`, `/全禁`,
/// `/踢人`, `/撤回`, `/改名片`, `/我的说说`, `/预演说说`, `/写说说`, `/发说说`, `/删说说`, `/说说`).
/// Returns `Some(CheckedDecision)` if handled, or `None` if normal turn pipeline should run.
pub fn try_handle_channel_native_command(
    store: &Store,
    ctrl_slot: &CtrlSlot,
    gateway: &dyn RoleGateway,
    view: &TurnView,
    now_ms: i64,
) -> Option<CheckedDecision> {
    let raw = view.presented.first()?.trim();
    let is_group_cmd = raw.starts_with("/禁言")
        || raw.starts_with("/解禁")
        || raw.starts_with("/全禁")
        || raw.starts_with("/踢人")
        || raw.starts_with("/撤回")
        || raw.starts_with("/改名片");
    let is_feed_cmd = raw.starts_with("/我的说说")
        || raw.starts_with("/预演说说")
        || raw.starts_with("/写说说")
        || raw.starts_with("/发说说")
        || raw.starts_with("/删说说")
        || raw.starts_with("/说说");
    if !is_group_cmd && !is_feed_cmd {
        return None;
    }

    let is_owner = store
        .is_owner_actor_public(&view.primary_actor)
        .unwrap_or(false);
    let requester_uid = extract_channel_user_id(&view.primary_actor).unwrap_or(&view.primary_actor);

    // ----- Social feed commands (Owner private ONLY; silent otherwise) -----
    if is_feed_cmd {
        if !is_owner || view.kind != "private" {
            return Some(CheckedDecision::silent());
        }
        let (cfg, _, _) = store
            .load_social_feed_config()
            .unwrap_or_else(|_| (SocialFeedConfig::default(), 0, "default".into()));
        if raw.starts_with("/说说") {
            let arg = raw.strip_prefix("/说说").unwrap_or("").trim();
            if arg.is_empty() || arg == "状态" {
                let day_start =
                    silian_world::local_day_start_ms(now_ms, store.world_tz_offset_ms());
                let (today_cnt, _) = store
                    .count_social_feed_published_since(day_start)
                    .unwrap_or((0, None));
                return Some(CheckedDecision::command_reply(format!(
                    "动态空间状态：enabled={}，dry_run={}，auto_publish={}，今日已发 {}/{} 条。",
                    cfg.enabled,
                    cfg.dry_run,
                    cfg.auto_publish_enabled,
                    today_cnt,
                    cfg.daily_publish_limit
                )));
            }
            return Some(CheckedDecision::command_reply(
                "用法：/说说 状态 | /我的说说 [条数] | /预演说说 [主题] | /写说说 [主题] | /发说说 <正文> | /删说说 <tid>".into(),
            ));
        }
        if let Some(rest) = raw.strip_prefix("/我的说说") {
            if !cfg.enabled {
                return Some(CheckedDecision::command_reply(
                    "动态空间功能尚未开启。".into(),
                ));
            }
            let Some(ctrl) = get_ctrl(ctrl_slot) else {
                return Some(CheckedDecision::command_reply("通道连接未就绪。".into()));
            };
            let lim = rest.trim().parse::<usize>().unwrap_or(5).clamp(1, 10);
            return match ctrl.social_feed_list_self(lim, true, cfg.action_timeout_ms) {
                Ok(posts) => Some(CheckedDecision::command_reply(format_posts_for_context(
                    &posts, true,
                ))),
                Err(_) => Some(CheckedDecision::command_reply(
                    "获取动态列表失败，请检查通道连接与登录状态。".into(),
                )),
            };
        }
        if let Some(rest) = raw.strip_prefix("/预演说说") {
            return match run_social_feed_draft_or_publish(
                store,
                ctrl_slot,
                gateway,
                rest.trim(),
                "command_preview",
                true,
                now_ms,
            ) {
                Ok(val) => {
                    let status = val
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    if let Some(draft) = val.get("draft").and_then(Value::as_str) {
                        Some(CheckedDecision::command_reply(format!(
                            "[预演动态/{status}]\n{draft}"
                        )))
                    } else {
                        let reason = val
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        Some(CheckedDecision::command_reply(format!(
                            "预演未通过（{status}: {reason}）。"
                        )))
                    }
                }
                Err(_) => Some(CheckedDecision::command_reply("预演动态失败。".into())),
            };
        }
        if let Some(rest) = raw.strip_prefix("/写说说") {
            return match run_social_feed_draft_or_publish(
                store,
                ctrl_slot,
                gateway,
                rest.trim(),
                "command_draft",
                false,
                now_ms,
            ) {
                Ok(val) => {
                    let status = val
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let draft = val.get("draft").and_then(Value::as_str).unwrap_or("");
                    if status == "published" {
                        let tid = val.get("tid").and_then(Value::as_str).unwrap_or("");
                        Some(CheckedDecision::command_reply(format!(
                            "已发布动态（tid={tid}）：\n{draft}"
                        )))
                    } else if status == "dry_run" {
                        Some(CheckedDecision::command_reply(format!(
                            "当前处于 dry_run（或动态空间未开启），未实际发布。草稿如下：\n{draft}"
                        )))
                    } else {
                        let reason = val
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        Some(CheckedDecision::command_reply(format!(
                            "动态发布未执行（{status}: {reason}）。"
                        )))
                    }
                }
                Err(_) => Some(CheckedDecision::command_reply("生成动态失败。".into())),
            };
        }
        if let Some(rest) = raw.strip_prefix("/发说说") {
            let content = rest.trim();
            if content.is_empty() {
                return Some(CheckedDecision::command_reply(
                    "用法：/发说说 <动态正文>".into(),
                ));
            }
            if !cfg.enabled || cfg.dry_run {
                let _ = store.record_social_feed_audit(&SocialFeedAuditEntry {
                    record_id: next_record_id("sf-dir", now_ms),
                    tid: None,
                    trigger_kind: "command_direct".into(),
                    status: "dry_run".into(),
                    content_preview: preview_text(content, 160),
                    review_reason: None,
                    created_at: now_ms,
                    updated_at: now_ms,
                });
                return Some(CheckedDecision::command_reply(format!(
                    "当前处于 dry_run（或动态空间未开启），已演练但未发布：\n{content}"
                )));
            }
            let Some(ctrl) = get_ctrl(ctrl_slot) else {
                return Some(CheckedDecision::command_reply("通道连接未就绪。".into()));
            };
            return match ctrl.social_feed_publish(content, &[], cfg.action_timeout_ms) {
                Ok(tid) => {
                    let _ = store.record_social_feed_audit(&SocialFeedAuditEntry {
                        record_id: next_record_id("sf-dir", now_ms),
                        tid: Some(tid.clone()),
                        trigger_kind: "command_direct".into(),
                        status: "published".into(),
                        content_preview: preview_text(content, 160),
                        review_reason: None,
                        created_at: now_ms,
                        updated_at: now_ms,
                    });
                    let _ = store.record_external_life_event(
                        "social_feed_post",
                        &format!("发了一条动态：{}", preview_text(content, 80)),
                        now_ms,
                    );
                    Some(CheckedDecision::command_reply(format!(
                        "动态已发布，tid={tid}。"
                    )))
                }
                Err(_) => Some(CheckedDecision::command_reply("发布动态失败。".into())),
            };
        }
        if let Some(rest) = raw.strip_prefix("/删说说") {
            let tid = rest.trim();
            if tid.is_empty() {
                return Some(CheckedDecision::command_reply("用法：/删说说 <tid>".into()));
            }
            if !cfg.enabled {
                return Some(CheckedDecision::command_reply(
                    "动态空间功能尚未开启。".into(),
                ));
            }
            let Some(ctrl) = get_ctrl(ctrl_slot) else {
                return Some(CheckedDecision::command_reply("通道连接未就绪。".into()));
            };
            return match ctrl.social_feed_delete_post(tid, cfg.action_timeout_ms) {
                Ok(()) => {
                    let _ = store.record_social_feed_audit(&SocialFeedAuditEntry {
                        record_id: next_record_id("sf-del", now_ms),
                        tid: Some(tid.to_owned()),
                        trigger_kind: "delete".into(),
                        status: "deleted".into(),
                        content_preview: format!("delete tid={tid}"),
                        review_reason: None,
                        created_at: now_ms,
                        updated_at: now_ms,
                    });
                    Some(CheckedDecision::command_reply(format!(
                        "已删除动态 {tid}。"
                    )))
                }
                Err(_) => Some(CheckedDecision::command_reply("删除动态失败。".into())),
            };
        }
        return Some(CheckedDecision::silent());
    }

    // ----- Group-admin commands (Group ONLY; Owner or group admin/owner; feature_gates('qqadmin') required) -----
    if view.kind != "group" {
        return Some(CheckedDecision::silent());
    }
    let Ok((ck, _inst, self_id, peer_kind, peer_id)) =
        store.lookup_conversation_route_public(&view.audience)
    else {
        return Some(CheckedDecision::silent());
    };
    let Some(group_id) =
        peer_id.filter(|_| ck == "onebot" && peer_kind.as_deref() == Some("group"))
    else {
        return Some(CheckedDecision::silent());
    };
    let req_role = store
        .get_group_member_role(&view.audience, requester_uid)
        .ok()
        .flatten()
        .map(|m| m.role);
    if !is_owner && !req_role.is_some_and(|r| r.can_moderate()) {
        let action_kind = if raw.starts_with("/解禁") {
            "unmute"
        } else if raw.starts_with("/全禁") {
            "whole_ban"
        } else if raw.starts_with("/踢人") {
            "kick"
        } else if raw.starts_with("/撤回") {
            "recall"
        } else if raw.starts_with("/改名片") {
            "set_card"
        } else {
            "mute"
        };
        let _ = store.record_channel_admin_audit(&ChannelAdminAuditEntry {
            conversation: view.audience.clone(),
            group_id,
            action_kind: action_kind.into(),
            via: "command".into(),
            requester_id: requester_uid.to_owned(),
            target_id: String::new(),
            duration_sec: None,
            reason: "requester_not_authorized".into(),
            status: "denied_requester_role".into(),
            created_at: now_ms,
        });
        return Some(CheckedDecision::silent());
    }
    let (cfg, _, _) = store
        .load_channel_admin_config()
        .unwrap_or_else(|_| (ChannelAdminConfig::default(), 0, "default".into()));
    if !store
        .is_feature_enabled_for_conv(&view.audience, "qqadmin")
        .unwrap_or(false)
    {
        return Some(CheckedDecision::command_reply(
            "本群尚未开启群管功能，请先由主人发送 /群管 开。".into(),
        ));
    }
    let bot_role = store
        .get_group_member_role(&view.audience, &self_id)
        .ok()
        .flatten()
        .map(|m| m.role);
    if !bot_role.is_some_and(|r| r.can_moderate()) {
        return Some(CheckedDecision::command_reply(
            "我没有本群管理员权限，无法执行群管操作。".into(),
        ));
    }
    let Some(ctrl) = get_ctrl(ctrl_slot) else {
        return Some(CheckedDecision::command_reply("通道连接未就绪。".into()));
    };

    let tokens: Vec<&str> = raw.split_whitespace().collect();
    match tokens.as_slice() {
        ["/禁言", target_raw, dur_raw @ ..] => {
            let Some(target) = validate_positive_numeric_id(target_raw) else {
                return Some(CheckedDecision::command_reply(
                    "用法：/禁言 <用户ID> [秒数]".into(),
                ));
            };
            let dur = dur_raw
                .first()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(cfg.default_mute_seconds)
                .clamp(1, 2_592_000);
            if target == self_id {
                return Some(CheckedDecision::command_reply(
                    "不能禁言机器人自身。".into(),
                ));
            }
            let target_role = store
                .get_group_member_role(&view.audience, &target)
                .ok()
                .flatten()
                .map(|m| m.role);
            if target_role != Some(GroupRole::Member) {
                return Some(CheckedDecision::command_reply(
                    "只能禁言普通群成员。".into(),
                ));
            }
            let res = ctrl.set_group_ban(&group_id, &target, dur, DEFAULT_ADMIN_ACTION_TIMEOUT_MS);
            let _ = store.record_channel_admin_audit(&ChannelAdminAuditEntry {
                conversation: view.audience.clone(),
                group_id,
                action_kind: "mute".into(),
                via: "command".into(),
                requester_id: requester_uid.to_owned(),
                target_id: target.clone(),
                duration_sec: Some(i64::from(dur)),
                reason: String::new(),
                status: if res.is_ok() { "ok" } else { "failed" }.into(),
                created_at: now_ms,
            });
            Some(CheckedDecision::command_reply(if res.is_ok() {
                format!("已将 {target} 禁言 {dur} 秒。")
            } else {
                "禁言执行失败。".into()
            }))
        }
        ["/解禁", target_raw] => {
            let Some(target) = validate_positive_numeric_id(target_raw) else {
                return Some(CheckedDecision::command_reply(
                    "用法：/解禁 <用户ID>".into(),
                ));
            };
            let res = ctrl.set_group_ban(&group_id, &target, 0, DEFAULT_ADMIN_ACTION_TIMEOUT_MS);
            let _ = store.record_channel_admin_audit(&ChannelAdminAuditEntry {
                conversation: view.audience.clone(),
                group_id,
                action_kind: "unmute".into(),
                via: "command".into(),
                requester_id: requester_uid.to_owned(),
                target_id: target.clone(),
                duration_sec: Some(0),
                reason: String::new(),
                status: if res.is_ok() { "ok" } else { "failed" }.into(),
                created_at: now_ms,
            });
            Some(CheckedDecision::command_reply(if res.is_ok() {
                format!("已解除 {target} 的禁言。")
            } else {
                "解禁执行失败。".into()
            }))
        }
        ["/全禁", arg] if matches!(*arg, "开" | "关") => {
            let en = *arg == "开";
            let res = ctrl.set_group_whole_ban(&group_id, en, DEFAULT_ADMIN_ACTION_TIMEOUT_MS);
            let _ = store.record_channel_admin_audit(&ChannelAdminAuditEntry {
                conversation: view.audience.clone(),
                group_id,
                action_kind: "whole_ban".into(),
                via: "command".into(),
                requester_id: requester_uid.to_owned(),
                target_id: "*".into(),
                duration_sec: None,
                reason: if en { "on" } else { "off" }.into(),
                status: if res.is_ok() { "ok" } else { "failed" }.into(),
                created_at: now_ms,
            });
            Some(CheckedDecision::command_reply(if res.is_ok() {
                format!("已{}全员禁言。", if en { "开启" } else { "关闭" })
            } else {
                "全员禁言操作失败。".into()
            }))
        }
        ["/踢人", target_raw] => {
            let Some(target) = validate_positive_numeric_id(target_raw) else {
                return Some(CheckedDecision::command_reply(
                    "用法：/踢人 <用户ID>".into(),
                ));
            };
            if target == self_id {
                return Some(CheckedDecision::command_reply(
                    "不能移出机器人自身。".into(),
                ));
            }
            let target_role = store
                .get_group_member_role(&view.audience, &target)
                .ok()
                .flatten()
                .map(|m| m.role);
            if target_role != Some(GroupRole::Member) {
                return Some(CheckedDecision::command_reply(
                    "只能移出普通群成员。".into(),
                ));
            }
            let res =
                ctrl.set_group_kick(&group_id, &target, false, DEFAULT_ADMIN_ACTION_TIMEOUT_MS);
            let _ = store.record_channel_admin_audit(&ChannelAdminAuditEntry {
                conversation: view.audience.clone(),
                group_id,
                action_kind: "kick".into(),
                via: "command".into(),
                requester_id: requester_uid.to_owned(),
                target_id: target.clone(),
                duration_sec: None,
                reason: String::new(),
                status: if res.is_ok() { "ok" } else { "failed" }.into(),
                created_at: now_ms,
            });
            Some(CheckedDecision::command_reply(if res.is_ok() {
                format!("已将 {target} 移出本群。")
            } else {
                "踢人操作失败。".into()
            }))
        }
        ["/撤回", mid] => {
            let res = ctrl.delete_msg(mid, DEFAULT_ADMIN_ACTION_TIMEOUT_MS);
            let _ = store.record_channel_admin_audit(&ChannelAdminAuditEntry {
                conversation: view.audience.clone(),
                group_id,
                action_kind: "recall".into(),
                via: "command".into(),
                requester_id: requester_uid.to_owned(),
                target_id: (*mid).to_owned(),
                duration_sec: None,
                reason: String::new(),
                status: if res.is_ok() { "ok" } else { "failed" }.into(),
                created_at: now_ms,
            });
            Some(CheckedDecision::command_reply(if res.is_ok() {
                "已撤回指定消息。".into()
            } else {
                "撤回失败。".into()
            }))
        }
        ["/改名片", target_raw, rest @ ..] if !rest.is_empty() => {
            let Some(target) = validate_positive_numeric_id(target_raw) else {
                return Some(CheckedDecision::command_reply(
                    "用法：/改名片 <用户ID> <新名片>".into(),
                ));
            };
            let card = rest.join(" ");
            let res =
                ctrl.set_group_card(&group_id, &target, &card, DEFAULT_ADMIN_ACTION_TIMEOUT_MS);
            if res.is_ok() {
                let _ = store.update_group_member_card(&view.audience, &target, &card, now_ms);
            }
            let _ = store.record_channel_admin_audit(&ChannelAdminAuditEntry {
                conversation: view.audience.clone(),
                group_id,
                action_kind: "set_card".into(),
                via: "command".into(),
                requester_id: requester_uid.to_owned(),
                target_id: target.clone(),
                duration_sec: None,
                reason: preview_text(&card, 60),
                status: if res.is_ok() { "ok" } else { "failed" }.into(),
                created_at: now_ms,
            });
            Some(CheckedDecision::command_reply(if res.is_ok() {
                format!("已修改 {target} 的群名片。")
            } else {
                "修改群名片失败。".into()
            }))
        }
        _ => Some(CheckedDecision::command_reply(
            "群管命令用法：/禁言 <ID> [秒] | /解禁 <ID> | /全禁 开|关 | /踢人 <ID> | /撤回 <msg_id> | /改名片 <ID> <名片>".into(),
        )),
    }
}
