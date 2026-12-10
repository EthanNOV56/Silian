//! Test-only scripted RoleGateway & demo activity fixtures (`#[cfg(test)]` ONLY).
//! Never compiled into production release binaries!
use crate::Store;
use silian_kernel::*;
use silian_world::{ActivitySpec, ActivityStepSpec, DEFAULT_STEP_MS};
use std::collections::BTreeMap;

/// Seed the P4/P5 synthetic photo-sorting activity using `Store::register_activity_material`
/// (moved out of production `ensure_genesis` in P7).
pub fn seed_test_photo_activity(store: &Store) {
    let spec = ActivitySpec {
        step_ms: DEFAULT_STEP_MS,
        total_steps: 2,
        steps: vec![
            ActivityStepSpec {
                step: 1,
                summary: "核对了第一张旧照片的背面标注，确认拍摄季节与地标线索。".into(),
                public_fact: Some("第一张照片的背面标注已经核对完".into()),
            },
            ActivityStepSpec {
                step: 2,
                summary: "核对了第二张旧照片，对照旧图认出街名：梧桐北街。".into(),
                public_fact: Some("第二张照片已经核对完，认出街名是梧桐北街".into()),
            },
        ],
    };
    store
        .register_activity_material(
            "photo",
            "整理旧照片并认出第二张照片的街名",
            "act:photo",
            "photo_sort",
            "整理旧照片",
            "public",
            crate::world::DEFAULT_GENESIS_TIME,
            &spec,
        )
        .unwrap();
}

/// Deterministic test-only scripted RoleGateway for P2–P6 regression tests.
pub struct ScriptedTestGateway {
    limits: LimitsPolicy,
    policies: BTreeMap<Role, EndpointPolicy>,
}

impl ScriptedTestGateway {
    pub fn new() -> Self {
        Self::with_allow_private(true)
    }

    pub fn with_allow_private(allow_private: bool) -> Self {
        let mut policies = BTreeMap::new();
        for role in Role::ALL {
            policies.insert(
                role,
                EndpointPolicy {
                    role,
                    provider_id: format!("test-fixture:{}", role.as_str()),
                    model: format!("test-{}", role.as_str()),
                    allow_private,
                    timeout_ms: 10_000,
                    max_output_tokens: 512,
                    max_context_tokens: 8192,
                    context_window_source: "explicit".into(),
                    reasoning_effort: None,
                    temperature: None,
                    top_p: None,
                    context_overflow: OverflowPolicy::TruncateRounds,
                    keep_recent_rounds: 2,
                    adapter_version: "test-fixture-v1".into(),
                    custom_header_names: Vec::new(),
                    custom_extra_body_keys: Vec::new(),
                    tool_mode: ToolWireMode::Json,
                },
            );
        }
        Self {
            limits: LimitsPolicy::default(),
            policies,
        }
    }
}

fn parse_test_window(text: &str, now: i64) -> Option<Window> {
    let mut times = text
        .split(|c: char| !c.is_ascii_digit() && c != ':')
        .filter_map(|word| {
            let (h, m) = word.split_once(':')?;
            if h.is_empty() || h.len() > 2 || m.len() != 2 {
                return None;
            }
            let h: i64 = h.parse().ok()?;
            let m: i64 = m.parse().ok()?;
            (h < 24 && m < 60).then_some((h * 60 + m) * 60_000)
        });
    let start = times.next()?;
    let end = times.next()?;
    if times.next().is_some() || end <= start {
        return None;
    }
    const DAY: i64 = 86_400_000;
    const OFFSET: i64 = 8 * 3_600_000;
    let today = now.checked_add(OFFSET)?.div_euclid(DAY);
    let days = if text.contains("明天") {
        1
    } else if text.contains("周五") || text.contains("星期五") {
        (4 - (today + 3).rem_euclid(7)).rem_euclid(7)
    } else {
        0
    };
    let midnight = today
        .checked_add(days)?
        .checked_mul(DAY)?
        .checked_sub(OFFSET)?;
    Some(Window {
        resource: "silian".into(),
        start: midnight.checked_add(start)?,
        end: midnight.checked_add(end)?,
    })
}

impl RoleGateway for ScriptedTestGateway {
    fn limits(&self) -> &LimitsPolicy {
        &self.limits
    }

    fn policy(&self, role: Role) -> &EndpointPolicy {
        &self.policies[&role]
    }

    fn deliberate(
        &self,
        _: &CallContext,
        i: &DeliberateInput,
    ) -> Result<RoleResult<Proposal>, ModelError> {
        let text = i.presented.join(" ");
        let has_active_moving = i
            .private_context
            .iter()
            .any(|s| s.contains("搬家") && !s.contains("延期") && !s.contains("取消"));
        let mut fact_ids = Vec::new();
        let intent = if let Some((window, free)) = &i.availability {
            if *free {
                Intent::Accept {
                    window: window.clone(),
                }
            } else {
                Intent::Answer {}
            }
        } else if let Some(window) = parse_test_window(&text, i.now) {
            if window.valid(i.now) {
                return Ok(RoleResult {
                    value: Proposal::CheckAvailability { window },
                    meta: CallMeta::default(),
                });
            }
            Intent::Clarify {}
        } else if (text.contains("约见") || text.contains("见面") || text.contains("聚一聚"))
            && has_active_moving
        {
            Intent::AskPreferredTime {}
        } else if (text.contains("先") && (text.contains("讲") || text.contains("发言")))
            || (text.contains("点名")
                && i.private_context
                    .iter()
                    .any(|s| s.contains("点名") || s.contains("发言")))
        {
            Intent::VolunteerFirst {}
        } else {
            if text.contains("经历") || text.contains("关系") {
                for f in &i.facts {
                    if f.text.contains("说（") {
                        fact_ids.push(f.id.clone());
                    }
                }
            } else if text.contains("照片")
                || text.contains("街名")
                || text.contains("那条街")
                || text.contains("进展")
                || text.contains("弄完")
                || text.contains("另约")
            {
                for f in &i.facts {
                    if f.text.contains("照片")
                        || f.text.contains("梧桐北街")
                        || f.text.contains("活动")
                        || f.text.contains("时段")
                        || f.text.contains("另约")
                    {
                        fact_ids.push(f.id.clone());
                    }
                }
            } else if text.contains("原话") {
                if let Some(last) = i
                    .facts
                    .iter()
                    .rev()
                    .find(|f| !f.text.starts_with("活动「") && !f.text.starts_with("日程可用性"))
                    .or_else(|| i.facts.last())
                {
                    fact_ids.push(last.id.clone());
                }
            } else {
                for f in i.facts.iter().rev().take(2) {
                    if f.text.contains("引用[")
                        || f.text.contains("引用内容")
                        || f.text.contains("引用消息")
                    {
                        fact_ids.push(f.id.clone());
                    }
                }
            }
            Intent::Answer {}
        };
        Ok(RoleResult {
            value: Proposal::Decide {
                intent,
                fact_ids,
                target_speaker_id: None,
                stance_hint: StanceHint::Normal,
                chat_hold: Default::default(),
            },
            meta: CallMeta::default(),
        })
    }

    fn express(
        &self,
        _: &CallContext,
        i: &ExpressInput,
    ) -> Result<RoleResult<ExpressDraft>, ModelError> {
        let text = match i.act.as_str() {
            "volunteer_first" => "我先讲".into(),
            "ask_preferred_time" => "我们先问问大家各自方便的时间再定吧。".into(),
            "unavailable_slot" => "那段时间我有安排了".into(),
            "accept_slot" => "好，那段时间我有空。".into(),
            "clarify" => "请再说明一下。".into(),
            _ => {
                if i.presented.len() > 1 {
                    "这两条消息我一起看到了".into()
                } else if !i.facts.is_empty() {
                    i.facts.join("；")
                } else {
                    format!("收到「{}」。", i.presented.join("、"))
                }
            }
        };
        Ok(RoleResult {
            value: ExpressDraft { text },
            meta: CallMeta::default(),
        })
    }

    fn review(
        &self,
        _: &CallContext,
        i: &ReviewInput,
    ) -> Result<RoleResult<ReviewDecision>, ModelError> {
        let leaked =
            i.audience_kind == "group" && i.protected_context.iter().any(|s| i.draft.contains(s));
        Ok(RoleResult {
            value: ReviewDecision {
                allow: !leaked,
                reject_code: if leaked {
                    ReviewRejectCode::PrivateLeak
                } else {
                    ReviewRejectCode::None
                },
                reason: leaked.then(|| "protected private context leaked in group draft".into()),
            },
            meta: CallMeta::default(),
        })
    }

    fn reflect(
        &self,
        _: &CallContext,
        input: &ReflectInput,
    ) -> Result<RoleResult<ReflectOutput>, ModelError> {
        let mut relations = Vec::new();
        for ev in &input.evidence {
            let speaker_person = input.persons.iter().find(|p| {
                p.label == ev.speaker_label
                    || p.id == ev.speaker_id
                    || p.id == format!("person:{}", ev.speaker_id.trim_start_matches("local:"))
                    || p.aliases.iter().any(|a| {
                        a == &ev.speaker_label
                            || a == ev
                                .speaker_id
                                .trim_start_matches("local:")
                                .trim_start_matches("user:")
                    })
            });
            let speaker_name = speaker_person
                .and_then(|p| {
                    p.aliases
                        .first()
                        .map(String::as_str)
                        .or(Some(p.label.as_str()))
                })
                .unwrap_or(ev.speaker_label.as_str());
            let normalized = ev.text.replace('我', speaker_name);
            for pred in ["信任", "感谢", "教过"] {
                if let Some((before, after)) = normalized.split_once(pred) {
                    let find_in = |hay: &str,
                                   rightmost: bool|
                     -> Option<&RelationCandidatePerson> {
                        input
                            .persons
                            .iter()
                            .filter_map(|p| {
                                let names = p
                                    .aliases
                                    .iter()
                                    .map(String::as_str)
                                    .chain(std::iter::once(p.label.as_str()))
                                    .chain(std::iter::once(p.id.as_str()));
                                if rightmost {
                                    names
                                        .filter_map(|n| {
                                            (!n.is_empty()).then(|| hay.rfind(n)).flatten()
                                        })
                                        .max()
                                        .map(|pos| (pos, p))
                                } else {
                                    names
                                        .filter_map(|n| {
                                            (!n.is_empty()).then(|| hay.find(n)).flatten()
                                        })
                                        .min()
                                        .map(|pos| (pos, p))
                                }
                            })
                            .reduce(|best, cur| {
                                if (rightmost && cur.0 > best.0) || (!rightmost && cur.0 < best.0) {
                                    cur
                                } else {
                                    best
                                }
                            })
                            .map(|(_, p)| p)
                    };
                    if let (Some(s), Some(o)) = (find_in(before, true), find_in(after, false))
                        && s.id != o.id
                    {
                        let attr =
                            if speaker_person.is_some_and(|sp| sp.id == s.id || sp.id == o.id) {
                                "self_report"
                            } else {
                                "hearsay"
                            };
                        relations.push(RelationProposalItem {
                            subject_id: s.id.clone(),
                            object_id: o.id.clone(),
                            predicate: pred.into(),
                            dimension: "trust".into(),
                            attribution: attr.into(),
                            evidence_ids: vec![ev.id.clone()],
                        });
                    }
                }
            }
        }
        Ok(RoleResult {
            value: ReflectOutput {
                relations,
                memorize: Vec::new(),
                social_grades: Vec::new(),
                followups: Vec::new(),
            },
            meta: CallMeta::default(),
        })
    }

    fn summarize(
        &self,
        _: &CallContext,
        i: &SummarizeInput,
    ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
        Ok(RoleResult {
            value: SummarizeOutput {
                text: i
                    .sources
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect::<Vec<_>>()
                    .join("；"),
                evidence_ids: i.sources.iter().map(|s| s.id.clone()).collect(),
                key_facts: Vec::new(),
                topics: Vec::new(),
            },
            meta: CallMeta::default(),
        })
    }
}
