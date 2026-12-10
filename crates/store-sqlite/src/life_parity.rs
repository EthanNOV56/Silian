//! Phase D (`life-parity-and-group-gate` · v18) SQLite persistence & out-of-transaction
//! orchestration for:
//! - Independent daily LLM budget buckets (`daily_life` vs `meal`)
//! - Two-stage meal planning (`life_meals`) + `world_life_events(kind='meal_planned')`
//! - 07:30 loose daily intentions (`life_intentions`)
//! - Yesterday ledger diary & highlights (`life_diaries`)
//! - Global & per-group keyword/probability light gate (`group_gate_config`, `group_gate_overrides`)

use super::*;
use serde_json::{Value, json};
use silian_kernel::RoleGateway;
use silian_protocol::{GroupGateConfig, GroupGateOverride};
use silian_world::{
    DailyIntention, DiaryEntry, LifeProfile, MealDish, WorldLifeState, active_block_is_meal,
    build_diary_prompts, build_intention_prompts, build_meal_dish_prompts,
    build_meal_taste_prompts, clean_taste_text, fallback_diary, fallback_intentions,
    fallback_meal_dish, fallback_taste_text, format_local_hhmm, format_local_iso_date,
    format_yesterday_iso_date, life_parity::should_plan_meal_slot, local_hour, local_minute_of_day,
    meal_key_for_hour, meal_label_for_key, parse_diary, parse_intentions, parse_meal_dish,
};

/// Generous per-call output ceilings for life-parity neutral slots so reasoning/CJK models
/// do not truncate mid-sentence or mid-JSON. `complete_neutral_on_client` still clamps to each
/// slot's configured `max_output_tokens`.
const LIFE_DIARY_MAX_TOKENS: u32 = 1024;
const LIFE_INTENTIONS_MAX_TOKENS: u32 = 1024;
const LIFE_MEAL_TASTE_MAX_TOKENS: u32 = 1024;
const LIFE_MEAL_PARSE_MAX_TOKENS: u32 = 1024;

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct LifeParityStepOutcome {
    pub diary_written: bool,
    pub diary_date: Option<String>,
    pub diary_used_fallback: bool,
    pub intentions_planned: usize,
    pub intentions_date: Option<String>,
    pub intentions_used_fallback: bool,
    pub meal_planned: bool,
    pub meal_dish: Option<String>,
    pub meal_used_fallback: bool,
    pub daily_life_budget_used: u32,
    pub daily_life_budget_limit: u32,
    pub meal_budget_used: u32,
    pub meal_budget_limit: u32,
}

fn load_display_name_in_tx(tx: &Transaction) -> Result<String, Error> {
    let from_profile: Option<String> = db(tx
        .query_row(
            "select display_name from persona_profiles where id=1",
            [],
            |r| r.get(0),
        )
        .optional())?;
    if let Some(name) = from_profile.filter(|s| !s.trim().is_empty()) {
        return Ok(name);
    }
    let from_head: Option<String> = db(tx
        .query_row("select display_name from world_head where id=1", [], |r| {
            r.get(0)
        })
        .optional())?;
    Ok(from_head
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Silian".into()))
}

pub(super) fn load_budget_used_in_tx(
    tx: &Transaction,
    budget_day: &str,
    bucket: &str,
) -> Result<u32, Error> {
    let used: Option<i64> = db(tx
        .query_row(
            "select used_calls from life_llm_budget where budget_day=?1 and bucket=?2",
            params![budget_day, bucket],
            |r| r.get(0),
        )
        .optional())?;
    Ok(used.unwrap_or(0).max(0) as u32)
}

fn increment_budget_in_tx(
    tx: &Transaction,
    budget_day: &str,
    bucket: &str,
    delta: u32,
    now_ms: i64,
) -> Result<(), Error> {
    if delta == 0 {
        return Ok(());
    }
    db(tx.execute(
        "insert into life_llm_budget(budget_day,bucket,used_calls,updated_at_ms)
         values(?1,?2,?3,?4)
         on conflict(budget_day,bucket) do update set
           used_calls=life_llm_budget.used_calls + excluded.used_calls,
           updated_at_ms=excluded.updated_at_ms",
        params![budget_day, bucket, i64::from(delta), now_ms],
    ))?;
    Ok(())
}

pub(super) fn load_intentions_for_date_in_tx(
    tx: &Transaction,
    local_date: &str,
) -> Result<Vec<DailyIntention>, Error> {
    let mut stmt = db(tx.prepare(
        "select intention_id, local_date, text, window, affordance_hint, status, created_at_ms, updated_at_ms
         from life_intentions where local_date=?1 order by intention_id asc",
    ))?;
    let rows = db(db(stmt.query_map([local_date], |r| {
        Ok(DailyIntention {
            intention_id: r.get(0)?,
            local_date: r.get(1)?,
            text: r.get(2)?,
            window: r.get(3)?,
            affordance_hint: r.get(4)?,
            status: r.get(5)?,
            created_at_ms: r.get(6)?,
            updated_at_ms: r.get(7)?,
        })
    }))?
    .collect())?;
    Ok(rows)
}

pub(super) fn load_diary_for_date_in_tx(
    tx: &Transaction,
    local_date: &str,
) -> Result<Option<DiaryEntry>, Error> {
    db(tx
        .query_row(
            "select local_date, diary_text, highlights_json, used_fallback, created_at_ms, updated_at_ms
             from life_diaries where local_date=?1",
            [local_date],
            |r| {
                let h_raw: String = r.get(2)?;
                let highlights = serde_json::from_str::<Vec<String>>(&h_raw).unwrap_or_default();
                Ok(DiaryEntry {
                    local_date: r.get(0)?,
                    diary_text: r.get(1)?,
                    highlights,
                    used_fallback: r.get::<_, i64>(3)? != 0,
                    created_at_ms: r.get(4)?,
                    updated_at_ms: r.get(5)?,
                })
            },
        )
        .optional())
}

pub(super) fn load_recent_meals_in_tx(tx: &Transaction, limit: usize) -> Result<Vec<Value>, Error> {
    let lim = limit.clamp(1, 30) as i64;
    let mut stmt = db(tx.prepare(
        "select meal_id, local_date, meal_key, block_id, dish_name, description, kind,
                taste_text, hunger_before_bp, used_fallback, planned_at_ms
         from life_meals order by planned_at_ms desc, rowid desc limit ?1",
    ))?;
    let rows = db(db(stmt.query_map([lim], |r| {
        Ok(json!({
            "meal_id": r.get::<_, String>(0)?,
            "local_date": r.get::<_, String>(1)?,
            "meal_key": r.get::<_, String>(2)?,
            "block_id": r.get::<_, Option<String>>(3)?,
            "dish_name": r.get::<_, String>(4)?,
            "description": r.get::<_, String>(5)?,
            "kind": r.get::<_, String>(6)?,
            "taste_text": r.get::<_, String>(7)?,
            "hunger_before_bp": r.get::<_, i64>(8)?,
            "used_fallback": r.get::<_, i64>(9)? != 0,
            "planned_at_ms": r.get::<_, i64>(10)?,
        }))
    }))?
    .collect())?;
    Ok(rows)
}

pub(super) fn load_recent_diaries_in_tx(
    tx: &Transaction,
    limit: usize,
) -> Result<Vec<DiaryEntry>, Error> {
    let lim = limit.clamp(1, 14) as i64;
    let mut stmt = db(tx.prepare(
        "select local_date, diary_text, highlights_json, used_fallback, created_at_ms, updated_at_ms
         from life_diaries order by local_date desc limit ?1",
    ))?;
    let rows = db(db(stmt.query_map([lim], |r| {
        let h_raw: String = r.get(2)?;
        let highlights = serde_json::from_str::<Vec<String>>(&h_raw).unwrap_or_default();
        Ok(DiaryEntry {
            local_date: r.get(0)?,
            diary_text: r.get(1)?,
            highlights,
            used_fallback: r.get::<_, i64>(3)? != 0,
            created_at_ms: r.get(4)?,
            updated_at_ms: r.get(5)?,
        })
    }))?
    .collect())?;
    Ok(rows)
}

pub(super) fn load_recent_diary_highlights_in_tx(
    tx: &Transaction,
    limit: usize,
) -> Result<Vec<String>, Error> {
    let diaries = load_recent_diaries_in_tx(tx, 2)?;
    let mut out = Vec::new();
    for d in diaries {
        for h in d.highlights {
            if !h.trim().is_empty() {
                out.push(format!("{}日常高光：{}", d.local_date, h.trim()));
            }
            if out.len() >= limit {
                return Ok(out);
            }
        }
    }
    Ok(out)
}

// ---------- Group Gate Persistence ----------

pub(super) fn load_group_gate_config_in_tx(
    tx: &Transaction,
) -> Result<(GroupGateConfig, i64, String), Error> {
    let row: Option<(String, i64, String)> = db(tx
        .query_row(
            "select config_json, updated_at, updated_by from group_gate_config where id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional())?;
    let Some((raw, updated_at, updated_by)) = row else {
        return Ok((GroupGateConfig::default(), 0, "default".into()));
    };
    let cfg = serde_json::from_str::<GroupGateConfig>(&raw).unwrap_or_default();
    Ok((cfg, updated_at, updated_by))
}

pub(super) fn load_effective_group_gate_in_tx(
    tx: &Transaction,
    conv: &str,
) -> Result<GroupGateConfig, Error> {
    let (global, _, _) = load_group_gate_config_in_tx(tx)?;
    let route_row: Option<(String, String, String)> = db(tx
        .query_row(
            "select route_instance, self_id, peer_id from conversation_routes
             where conversation=?1 and peer_kind='group' limit 1",
            [conv],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional())?;
    let ov_raw: Option<String> = if let Some((ri, sid, gid)) = route_row {
        db(tx
            .query_row(
                "select override_json from group_gate_overrides
                 where route_instance=?1 and self_id=?2 and group_id=?3",
                params![ri, sid, gid],
                |r| r.get(0),
            )
            .optional())?
    } else {
        db(tx
            .query_row(
                "select override_json from group_gate_overrides
                 where group_id=?1 order by updated_at desc limit 1",
                [conv],
                |r| r.get(0),
            )
            .optional())?
    };
    let ov = ov_raw.and_then(|s| serde_json::from_str::<GroupGateOverride>(&s).ok());
    Ok(global.effective_for(ov.as_ref()))
}

// ---------- Out-of-Transaction Daily Parity Orchestration ----------

struct DiaryPlanJob {
    yesterday_date: String,
    today_date: String,
    display_name: String,
    weather_label: String,
    event_lines: Vec<String>,
    meal_lines: Vec<String>,
    intention_lines: Vec<String>,
    skipped_intentions: Vec<String>,
    can_call_llm: bool,
}

struct IntentionPlanJob {
    today_date: String,
    display_name: String,
    weather_label: String,
    profile: LifeProfile,
    yesterday_diary: String,
    count: usize,
    seed: String,
    can_call_llm: bool,
}

struct MealPlanJob {
    today_date: String,
    meal_key: String,
    meal_label: String,
    local_hhmm: String,
    block_id: String,
    display_name: String,
    weather_label: String,
    hunger_before_bp: u16,
    recent_meals: Vec<String>,
    seed: String,
    remaining_meal_budget: u32,
}

impl Store {
    /// Sync startup `[group_gate]` config from TOML. Preserves Admin WebUI overrides when `updated_by='admin'`.
    pub fn sync_group_gate_from_config(
        &self,
        cfg: &GroupGateConfig,
        now_ms: i64,
    ) -> Result<(), Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let existing_by: Option<String> = db(tx
                .query_row(
                    "select updated_by from group_gate_config where id=1",
                    [],
                    |r| r.get(0),
                )
                .optional())?;
            if existing_by.as_deref() == Some("admin") {
                return Ok(());
            }
            let raw = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
            db(tx.execute(
                "insert into group_gate_config(id,config_json,updated_at,updated_by)
                 values(1,?1,?2,'config')
                 on conflict(id) do update set
                   config_json=excluded.config_json,
                   updated_at=excluded.updated_at,
                   updated_by='config'",
                params![raw, now_ms],
            ))?;
            Ok(())
        })
    }

    pub fn admin_group_gate_overview(&self) -> Result<Value, Error> {
        self.write(|tx| {
            let (cfg, updated_at, updated_by) = load_group_gate_config_in_tx(tx)?;
            let mut stmt = db(tx.prepare(
                "select route_instance, self_id, group_id, override_json, updated_at, updated_by
                 from group_gate_overrides order by group_id asc",
            ))?;
            let overrides: Vec<Value> = db(db(stmt.query_map([], |r| {
                let raw: String = r.get(3)?;
                let ov = serde_json::from_str::<GroupGateOverride>(&raw).unwrap_or_default();
                let effective = cfg.effective_for(Some(&ov));
                Ok(json!({
                    "route_instance": r.get::<_, String>(0)?,
                    "self_id": r.get::<_, String>(1)?,
                    "group_id": r.get::<_, String>(2)?,
                    "override": ov,
                    "effective": effective,
                    "updated_at": r.get::<_, i64>(4)?,
                    "updated_by": r.get::<_, String>(5)?,
                }))
            }))?
            .collect())?;
            Ok(json!({
                "config": cfg,
                "config_updated_at": updated_at,
                "config_updated_by": updated_by,
                "overrides": overrides,
            }))
        })
    }

    pub fn admin_update_group_gate_config(
        &self,
        cfg: &GroupGateConfig,
        now_ms: i64,
    ) -> Result<Value, Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let raw = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
            db(tx.execute(
                "insert into group_gate_config(id,config_json,updated_at,updated_by)
                 values(1,?1,?2,'admin')
                 on conflict(id) do update set
                   config_json=excluded.config_json,
                   updated_at=excluded.updated_at,
                   updated_by='admin'",
                params![raw, now_ms],
            ))?;
            Ok(())
        })?;
        self.admin_group_gate_overview()
    }

    pub fn admin_upsert_group_gate_override(
        &self,
        group_id: &str,
        ov: &GroupGateOverride,
        now_ms: i64,
    ) -> Result<Value, Error> {
        let gid = group_id.trim();
        if gid.is_empty() || gid.len() > 64 || gid.chars().any(|c| c.is_control()) {
            return Err(Error::Invalid);
        }
        ov.validate().map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let route: Option<(String, String)> = db(tx
                .query_row(
                    "select route_instance, self_id from group_allowlist where group_id=?1 limit 1",
                    [gid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?
            .or_else(|| {
                tx.query_row(
                    "select instance, self_id from channel_routes order by rowid desc limit 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .ok()
                .flatten()
            });
            let (ri, sid) = route.unwrap_or_else(|| ("default".into(), "default".into()));
            let raw = serde_json::to_string(ov).map_err(|_| Error::Invalid)?;
            db(tx.execute(
                "insert into group_gate_overrides(route_instance,self_id,group_id,override_json,updated_at,updated_by)
                 values(?1,?2,?3,?4,?5,'admin')
                 on conflict(route_instance,self_id,group_id) do update set
                   override_json=excluded.override_json,
                   updated_at=excluded.updated_at,
                   updated_by='admin'",
                params![ri, sid, gid, raw, now_ms],
            ))?;
            Ok(())
        })?;
        self.admin_group_gate_overview()
    }

    pub fn admin_delete_group_gate_override(&self, group_id: &str) -> Result<Value, Error> {
        let gid = group_id.trim();
        if gid.is_empty() || gid.len() > 64 {
            return Err(Error::Invalid);
        }
        self.write(|tx| {
            db(tx.execute("delete from group_gate_overrides where group_id=?1", [gid]))?;
            Ok(())
        })?;
        self.admin_group_gate_overview()
    }

    /// Execute one out-of-transaction Phase D life parity cycle:
    /// 1. Yesterday's ledger diary & highlights (idempotent per `yesterday_date`, >= trigger_minute)
    /// 2. Today's 07:30 loose intentions (idempotent per `today_date`, >= trigger_minute)
    /// 3. Two-stage meal planning with independent `meal` LLM budget (idempotent per `block_id`)
    ///
    /// ZERO LLM network I/O is ever performed while holding a SQLite transaction or mutex lock.
    pub fn step_life_parity_once(
        &self,
        gateway: &dyn RoleGateway,
        now_ms: i64,
    ) -> Result<LifeParityStepOutcome, Error> {
        let mut outcome = LifeParityStepOutcome::default();

        // Phase 1: Prepare diary job in a short tx.
        let diary_job: Option<DiaryPlanJob> = self.write(|tx| {
            let (cfg, _, _) = super::world_life::load_world_life_config_in_tx(tx)?;
            if !cfg.enabled || !cfg.diary_enabled {
                return Ok(None);
            }
            let Some((map, _profile)) =
                super::world_life::load_active_world_map_and_profile_in_tx(tx)?
            else {
                return Ok(None);
            };
            let local_min = local_minute_of_day(now_ms, map.tz_offset_ms);
            if local_min < cfg.intentions_trigger_minute {
                return Ok(None);
            }
            let today_date = format_local_iso_date(now_ms, map.tz_offset_ms);
            let yesterday_date = format_yesterday_iso_date(now_ms, map.tz_offset_ms);
            if load_diary_for_date_in_tx(tx, &yesterday_date)?.is_some() {
                return Ok(None);
            }
            // Collect yesterday's non-private ledger events, meals, and intentions.
            let y_day = silian_world::local_day(now_ms, map.tz_offset_ms) - 1;
            let y_start_ms = y_day * 86_400_000 - map.tz_offset_ms;
            let y_end_ms = y_start_ms + 86_400_000;
            let mut ev_stmt = db(tx.prepare(
                "select kind, result_json from world_life_events
                 where scope<>'private' and occurred_at >= ?1 and occurred_at < ?2
                 order by occurred_at asc limit 20",
            ))?;
            let ev_rows: Vec<(String, String)> = db(db(ev_stmt
                .query_map(params![y_start_ms, y_end_ms], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                }))?
            .collect())?;
            let mut event_lines = Vec::new();
            for (kind, rjson) in ev_rows {
                let detail = serde_json::from_str::<Value>(&rjson)
                    .ok()
                    .and_then(|v| {
                        v.get("detail")
                            .or_else(|| v.get("summary"))
                            .or_else(|| v.get("title"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_default();
                if !detail.trim().is_empty() && kind != "diary_written" {
                    event_lines.push(detail);
                }
            }
            let mut meal_stmt = db(tx.prepare(
                "select meal_key, dish_name, description from life_meals
                 where local_date=?1 order by planned_at_ms asc limit 6",
            ))?;
            let meal_lines: Vec<String> = db(db(meal_stmt.query_map([&yesterday_date], |r| {
                let mk: String = r.get(0)?;
                let dish: String = r.get(1)?;
                let desc: String = r.get(2)?;
                Ok(format!("{}：{}（{}）", meal_label_for_key(&mk), dish, desc))
            }))?
            .collect())?;

            // Roll over any yesterday open intentions to skipped so diary reflects reality.
            db(tx.execute(
                "update life_intentions set status='skipped', updated_at_ms=?1
                 where local_date=?2 and status='open'",
                params![now_ms, yesterday_date],
            ))?;
            let y_intentions = load_intentions_for_date_in_tx(tx, &yesterday_date)?;
            let intention_lines: Vec<String> = y_intentions
                .iter()
                .map(|i| format!("{}（{}）", i.text, i.status))
                .collect();
            let skipped_intentions: Vec<String> = y_intentions
                .iter()
                .filter(|i| i.status == "skipped")
                .map(|i| i.text.clone())
                .collect();

            if event_lines.is_empty() && meal_lines.is_empty() && intention_lines.is_empty() {
                return Ok(None);
            }

            let used = load_budget_used_in_tx(tx, &today_date, "daily_life")?;
            let display_name = load_display_name_in_tx(tx)?;
            let weather_label = super::world_life::load_weather_snapshot_in_tx(tx, &map.world_id)?
                .map(|w| w.format_label())
                .unwrap_or_default();
            Ok(Some(DiaryPlanJob {
                yesterday_date,
                today_date,
                display_name,
                weather_label,
                event_lines,
                meal_lines,
                intention_lines,
                skipped_intentions,
                can_call_llm: used < cfg.daily_life_llm_budget,
            }))
        })?;

        if let Some(job) = diary_job {
            let mut llm_calls = 0u32;
            let mut parsed: Option<(String, Vec<String>)> = None;
            if job.can_call_llm {
                let (sys, usr) = build_diary_prompts(
                    &job.display_name,
                    &job.yesterday_date,
                    &job.weather_label,
                    &job.event_lines,
                    &job.meal_lines,
                    &job.intention_lines,
                );
                llm_calls += 1;
                match gateway.complete_slot(
                    "life.diary",
                    &sys,
                    &usr,
                    false,
                    Some(LIFE_DIARY_MAX_TOKENS),
                ) {
                    Ok(raw) => {
                        parsed = parse_diary(&raw);
                        if parsed.is_none() {
                            tracing::warn!(
                                local_date = %job.yesterday_date,
                                raw_len = raw.len(),
                                reason = "parse_failed",
                                "life.diary fell back to deterministic diary"
                            );
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            local_date = %job.yesterday_date,
                            error = ?err,
                            reason = "llm_error",
                            "life.diary fell back to deterministic diary"
                        );
                    }
                }
            }
            let (diary_text, highlights, used_fallback) = match parsed {
                Some((d, h)) => (d, h, false),
                None => {
                    let (d, h) = fallback_diary(
                        &job.yesterday_date,
                        &job.event_lines,
                        &job.meal_lines,
                        &job.skipped_intentions,
                    );
                    (d, h, true)
                }
            };
            let highlights_json =
                serde_json::to_string(&highlights).unwrap_or_else(|_| "[]".into());
            let inserted = self.write(|tx| {
                increment_budget_in_tx(tx, &job.today_date, "daily_life", llm_calls, now_ms)?;
                let changed = db(tx.execute(
                    "insert or ignore into life_diaries(
                       local_date,diary_text,highlights_json,used_fallback,created_at_ms,updated_at_ms
                     ) values(?1,?2,?3,?4,?5,?5)",
                    params![
                        job.yesterday_date,
                        diary_text,
                        highlights_json,
                        i64::from(used_fallback),
                        now_ms
                    ],
                ))?;
                if changed > 0 {
                    let cause = format!("diary:{}", job.yesterday_date);
                    let snippet: String = diary_text.chars().take(120).collect();
                    super::world_life::record_life_event_pub_in_tx(
                        tx,
                        &cause,
                        "diary_written",
                        now_ms,
                        "public",
                        json!({
                            "local_date": job.yesterday_date,
                            "detail": snippet,
                            "highlights": highlights,
                            "used_fallback": used_fallback,
                        }),
                    )?;
                    let _ = super::living_self::record_evolution_evidence_in_tx(
                        tx,
                        "life_diary",
                        &cause,
                        "",
                        "self",
                        false,
                        &diary_text,
                        now_ms,
                    )?;
                }
                Ok(changed > 0)
            })?;
            if inserted {
                outcome.diary_written = true;
                outcome.diary_date = Some(job.yesterday_date);
                outcome.diary_used_fallback = used_fallback;
            }
        }

        // Phase 2: Prepare 07:30 daily intentions job in a short tx.
        let int_job: Option<IntentionPlanJob> = self.write(|tx| {
            let (cfg, _, _) = super::world_life::load_world_life_config_in_tx(tx)?;
            if !cfg.enabled || !cfg.intentions_enabled {
                return Ok(None);
            }
            let Some((map, profile)) =
                super::world_life::load_active_world_map_and_profile_in_tx(tx)?
            else {
                return Ok(None);
            };
            let local_min = local_minute_of_day(now_ms, map.tz_offset_ms);
            if local_min < cfg.intentions_trigger_minute {
                return Ok(None);
            }
            let today_date = format_local_iso_date(now_ms, map.tz_offset_ms);
            if !load_intentions_for_date_in_tx(tx, &today_date)?.is_empty() {
                return Ok(None);
            }
            let yesterday_date = format_yesterday_iso_date(now_ms, map.tz_offset_ms);
            let yesterday_diary = load_diary_for_date_in_tx(tx, &yesterday_date)?
                .map(|d| d.diary_text)
                .unwrap_or_default();
            let used = load_budget_used_in_tx(tx, &today_date, "daily_life")?;
            let display_name = load_display_name_in_tx(tx)?;
            let weather_label = super::world_life::load_weather_snapshot_in_tx(tx, &map.world_id)?
                .map(|w| w.format_label())
                .unwrap_or_default();
            let seed = format!("{}:{}:{today_date}", profile.persona_id, map.world_id);
            Ok(Some(IntentionPlanJob {
                today_date,
                display_name,
                weather_label,
                profile,
                yesterday_diary,
                count: cfg.intentions_count,
                seed,
                can_call_llm: used < cfg.daily_life_llm_budget,
            }))
        })?;

        if let Some(job) = int_job {
            let mut llm_calls = 0u32;
            let mut items: Vec<DailyIntention> = Vec::new();
            if job.can_call_llm {
                let (sys, usr) = build_intention_prompts(
                    &job.display_name,
                    &job.today_date,
                    &job.weather_label,
                    &job.profile.activities,
                    &job.yesterday_diary,
                );
                llm_calls += 1;
                match gateway.complete_slot(
                    "life.intentions",
                    &sys,
                    &usr,
                    false,
                    Some(LIFE_INTENTIONS_MAX_TOKENS),
                ) {
                    Ok(raw) => {
                        items = parse_intentions(&raw, &job.today_date, job.count, now_ms);
                        if items.len() < 3 {
                            tracing::warn!(
                                local_date = %job.today_date,
                                parsed_count = items.len(),
                                raw_len = raw.len(),
                                reason = "too_few_valid_intentions",
                                "life.intentions fell back to deterministic intentions"
                            );
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            local_date = %job.today_date,
                            error = ?err,
                            reason = "llm_error",
                            "life.intentions fell back to deterministic intentions"
                        );
                    }
                }
            }
            let used_fallback = items.len() < 3;
            if used_fallback {
                items = fallback_intentions(
                    &job.today_date,
                    &job.profile,
                    job.count,
                    &job.seed,
                    now_ms,
                );
            }
            let count = self.write(|tx| {
                increment_budget_in_tx(tx, &job.today_date, "daily_life", llm_calls, now_ms)?;
                let mut inserted = 0usize;
                for it in &items {
                    let ch = db(tx.execute(
                        "insert or ignore into life_intentions(
                           intention_id,local_date,text,window,affordance_hint,status,created_at_ms,updated_at_ms
                         ) values(?1,?2,?3,?4,?5,?6,?7,?8)",
                        params![
                            it.intention_id,
                            it.local_date,
                            it.text,
                            it.window,
                            it.affordance_hint,
                            it.status,
                            it.created_at_ms,
                            it.updated_at_ms
                        ],
                    ))?;
                    inserted += ch;
                }
                if inserted > 0 {
                    let summary = items
                        .iter()
                        .map(|i| i.text.as_str())
                        .collect::<Vec<_>>()
                        .join("；");
                    let cause = format!("intentions:{}", job.today_date);
                    super::world_life::record_life_event_pub_in_tx(
                        tx,
                        &cause,
                        "intentions_planned",
                        now_ms,
                        "public",
                        json!({
                            "local_date": job.today_date,
                            "count": inserted,
                            "detail": format!("今日想做的事：{summary}"),
                            "used_fallback": used_fallback,
                        }),
                    )?;
                }
                Ok(inserted)
            })?;
            if count > 0 {
                outcome.intentions_planned = count;
                outcome.intentions_date = Some(job.today_date);
                outcome.intentions_used_fallback = used_fallback;
            }
        }

        // Phase 3: Prepare independent-budget two-stage meal planning job in a short tx.
        let meal_job: Option<MealPlanJob> = self.write(|tx| {
            let (cfg, _, _) = super::world_life::load_world_life_config_in_tx(tx)?;
            if !cfg.enabled || !cfg.meal_planner_enabled {
                return Ok(None);
            }
            let Some((map, profile)) =
                super::world_life::load_active_world_map_and_profile_in_tx(tx)?
            else {
                return Ok(None);
            };
            let Some(state) = super::world_life::load_saved_life_state_in_tx(tx)? else {
                return Ok(None);
            };
            let Some(block) = &state.active_block else {
                return Ok(None);
            };
            if !active_block_is_meal(block, &profile) {
                return Ok(None);
            }
            let already_planned: bool = db(tx.query_row(
                "select exists(select 1 from life_meals where block_id=?1)",
                [&block.block_id],
                |r| r.get(0),
            ))?;
            if already_planned {
                return Ok(None);
            }
            let today_date = format_local_iso_date(now_ms, map.tz_offset_ms);
            let hour = local_hour(now_ms, map.tz_offset_ms);
            let mkey = meal_key_for_hour(hour).to_owned();
            let slot_already_planned: bool = db(tx.query_row(
                "select exists(select 1 from life_meals where local_date=?1 and meal_key=?2)",
                params![&today_date, &mkey],
                |r| r.get(0),
            ))?;
            let last_planned_meal_at_ms: Option<i64> = db(tx
                .query_row(
                    "select planned_at_ms from life_meals order by planned_at_ms desc, rowid desc limit 1",
                    [],
                    |r| r.get(0),
                )
                .optional())?;
            // Recover hunger_before_bp from the matching meal start event if recorded, else estimate.
            let mut hb_stmt = db(tx.prepare(
                "select result_json from world_life_events
                 where kind='life_block_started' order by rowid desc limit 6",
            ))?;
            let recent_starts: Vec<String> =
                db(db(hb_stmt.query_map([], |r| r.get::<_, String>(0)))?.collect())?;
            let hunger_before: u16 = recent_starts
                .into_iter()
                .find_map(|s| {
                    let v = serde_json::from_str::<Value>(&s).ok()?;
                    (v.get("block_id").and_then(Value::as_str) == Some(block.block_id.as_str()))
                        .then(|| v.get("hunger_before_bp").and_then(Value::as_u64))
                        .flatten()
                        .map(|n| n.min(10_000) as u16)
                })
                .unwrap_or(6500);
            if !should_plan_meal_slot(
                slot_already_planned,
                hunger_before,
                last_planned_meal_at_ms,
                now_ms,
            ) {
                return Ok(None);
            }
            let mlabel = meal_label_for_key(&mkey).to_owned();
            let local_hhmm = format_local_hhmm(now_ms, map.tz_offset_ms);
            let used_meal = load_budget_used_in_tx(tx, &today_date, "meal")?;
            let remaining = cfg.meal_daily_llm_budget.saturating_sub(used_meal);
            let mut r_stmt = db(tx.prepare(
                "select dish_name from life_meals order by planned_at_ms desc, rowid desc limit ?1",
            ))?;
            let recent_meals: Vec<String> = db(db(
                r_stmt.query_map([cfg.meal_recent_count.clamp(1, 20) as i64], |r| r.get(0))
            )?
            .collect())?;
            let display_name = load_display_name_in_tx(tx)?;
            let weather_label = super::world_life::load_weather_snapshot_in_tx(tx, &map.world_id)?
                .map(|w| w.format_label())
                .unwrap_or_default();
            let seed = format!("{}:{}:{}", profile.persona_id, map.world_id, block.block_id);
            Ok(Some(MealPlanJob {
                today_date,
                meal_key: mkey,
                meal_label: mlabel,
                local_hhmm,
                block_id: block.block_id.clone(),
                display_name,
                weather_label,
                hunger_before_bp: hunger_before,
                recent_meals,
                seed,
                remaining_meal_budget: remaining,
            }))
        })?;

        if let Some(job) = meal_job {
            let mut meal_calls = 0u32;
            let mut rem = job.remaining_meal_budget;

            // Stage 1: Natural taste sentence (never asks persona for JSON).
            // Require >= 2 remaining meal budget calls for Stage 1 so a single remaining call is
            // preserved for Stage 2 dish selection rather than guaranteeing a Stage 2 fallback.
            let taste_text = if rem >= 2 {
                let (sys, usr) = build_meal_taste_prompts(
                    &job.display_name,
                    &job.meal_label,
                    &job.local_hhmm,
                    &job.weather_label,
                    job.hunger_before_bp,
                    &job.recent_meals,
                );
                meal_calls += 1;
                rem = rem.saturating_sub(1);
                match gateway.complete_slot(
                    "life.meal_taste",
                    &sys,
                    &usr,
                    false,
                    Some(LIFE_MEAL_TASTE_MAX_TOKENS),
                ) {
                    Ok(raw) => match clean_taste_text(&raw) {
                        Some(clean) => clean,
                        None => {
                            tracing::warn!(
                                meal_key = %job.meal_key,
                                block_id = %job.block_id,
                                raw_len = raw.len(),
                                reason = "taste_rejected",
                                "life.meal_taste fell back to deterministic taste"
                            );
                            fallback_taste_text(
                                &job.meal_key,
                                &job.weather_label,
                                job.hunger_before_bp,
                            )
                        }
                    },
                    Err(err) => {
                        tracing::warn!(
                            meal_key = %job.meal_key,
                            block_id = %job.block_id,
                            error = ?err,
                            reason = "llm_error",
                            "life.meal_taste fell back to deterministic taste"
                        );
                        fallback_taste_text(&job.meal_key, &job.weather_label, job.hunger_before_bp)
                    }
                }
            } else {
                fallback_taste_text(&job.meal_key, &job.weather_label, job.hunger_before_bp)
            };

            // Stage 2: Strict dish sub-LLM parser + recent duplicate & leftover guard.
            let mut parsed_dish: Option<MealDish> = None;
            if rem > 0 {
                let (sys, usr) = build_meal_dish_prompts(
                    &job.display_name,
                    &taste_text,
                    &job.meal_label,
                    &job.local_hhmm,
                    &job.weather_label,
                    job.hunger_before_bp,
                    &job.recent_meals,
                );
                meal_calls += 1;
                match gateway.complete_slot(
                    "life.meal_parse",
                    &sys,
                    &usr,
                    false,
                    Some(LIFE_MEAL_PARSE_MAX_TOKENS),
                ) {
                    Ok(raw) => {
                        parsed_dish = parse_meal_dish(&raw, &job.recent_meals);
                        if parsed_dish.is_none() {
                            tracing::warn!(
                                meal_key = %job.meal_key,
                                block_id = %job.block_id,
                                raw_len = raw.len(),
                                reason = "parse_or_guard_failed",
                                "life.meal_parse fell back to deterministic dish"
                            );
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            meal_key = %job.meal_key,
                            block_id = %job.block_id,
                            error = ?err,
                            reason = "llm_error",
                            "life.meal_parse fell back to deterministic dish"
                        );
                    }
                }
            } else {
                tracing::warn!(
                    meal_key = %job.meal_key,
                    block_id = %job.block_id,
                    reason = "budget_exhausted",
                    "life.meal_parse skipped and fell back to deterministic dish"
                );
            }
            let (dish, used_fallback) = match parsed_dish {
                Some(d) => (d, false),
                None => (
                    fallback_meal_dish(&job.meal_key, &job.recent_meals, &job.seed),
                    true,
                ),
            };

            let meal_id = format!("meal:{}", job.block_id);
            let detail_text = format!(
                "{}准备吃「{}」（{}）",
                job.meal_label, dish.name, dish.description
            );
            let inserted = self.write(|tx| {
                increment_budget_in_tx(tx, &job.today_date, "meal", meal_calls, now_ms)?;
                let slot_taken: bool = db(tx.query_row(
                    "select exists(select 1 from life_meals where local_date=?1 and meal_key=?2)",
                    params![&job.today_date, &job.meal_key],
                    |r| r.get(0),
                ))?;
                if slot_taken {
                    return Ok(false);
                }
                let changed = db(tx.execute(
                    "insert or ignore into life_meals(
                       meal_id,local_date,meal_key,block_id,dish_name,description,kind,
                       taste_text,hunger_before_bp,used_fallback,planned_at_ms
                     ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                    params![
                        meal_id,
                        job.today_date,
                        job.meal_key,
                        job.block_id,
                        dish.name,
                        dish.description,
                        dish.kind,
                        taste_text,
                        i64::from(job.hunger_before_bp),
                        i64::from(used_fallback),
                        now_ms
                    ],
                ))?;
                if changed > 0 {
                    // Patch live WorldLifeState with concrete dish details.
                    if let Some(mut st) = super::world_life::load_saved_life_state_in_tx(tx)? {
                        st.last_meal_at_ms = Some(now_ms);
                        st.hunger_bp = 0;
                        let _ = super::mood_protection::apply_mood_impulse_in_tx(
                            tx,
                            silian_world::MoodImpulse::MealSatisfied,
                            now_ms,
                        )?;
                        st.last_meal_dish = Some(dish.name.clone());
                        st.last_meal_summary = Some(detail_text.clone());
                        if let Some(ab) = &mut st.active_block
                            && ab.block_id == job.block_id
                        {
                            ab.share_summary = detail_text.clone();
                        }
                        super::world_life::save_life_state_pub_in_tx(tx, &st, now_ms)?;
                    }
                    // Emit objective `meal_planned` life event so `proactive_companion` can link it.
                    let cause = format!("meal_planned:{}", job.block_id);
                    super::world_life::record_life_event_pub_in_tx(
                        tx,
                        &cause,
                        "meal_planned",
                        now_ms,
                        "public",
                        json!({
                            "meal_id": meal_id,
                            "meal_key": job.meal_key,
                            "meal_label": job.meal_label,
                            "dish_name": dish.name,
                            "description": dish.description,
                            "kind": dish.kind,
                            "detail": detail_text,
                            "used_fallback": used_fallback,
                        }),
                    )?;
                }
                Ok(changed > 0)
            })?;
            if inserted {
                outcome.meal_planned = true;
                outcome.meal_dish = Some(dish.name);
                outcome.meal_used_fallback = used_fallback;
            }
        }

        // Fill current budget usage summary.
        let _ = self.write(|tx| {
            let (cfg, _, _) = super::world_life::load_world_life_config_in_tx(tx)?;
            let tz = super::world_life::load_active_world_map_and_profile_in_tx(tx)?
                .map(|(m, _)| m.tz_offset_ms)
                .unwrap_or(silian_world::SHANGHAI_OFFSET_MS);
            let today_date = format_local_iso_date(now_ms, tz);
            outcome.daily_life_budget_used = load_budget_used_in_tx(tx, &today_date, "daily_life")?;
            outcome.daily_life_budget_limit = cfg.daily_life_llm_budget;
            outcome.meal_budget_used = load_budget_used_in_tx(tx, &today_date, "meal")?;
            outcome.meal_budget_limit = cfg.meal_daily_llm_budget;
            Ok(())
        });

        Ok(outcome)
    }

    /// Test/admin helper to inspect current `WorldLifeState` plus recent meals, intentions, diaries.
    pub fn load_today_intentions(&self, local_date: &str) -> Result<Vec<DailyIntention>, Error> {
        self.write(|tx| load_intentions_for_date_in_tx(tx, local_date))
    }

    pub fn load_diary_for_date(&self, local_date: &str) -> Result<Option<DiaryEntry>, Error> {
        self.write(|tx| load_diary_for_date_in_tx(tx, local_date))
    }

    pub fn load_recent_meals(&self, limit: usize) -> Result<Vec<Value>, Error> {
        self.write(|tx| load_recent_meals_in_tx(tx, limit))
    }

    pub fn load_life_llm_budget(&self, budget_day: &str, bucket: &str) -> Result<u32, Error> {
        self.write(|tx| load_budget_used_in_tx(tx, budget_day, bucket))
    }

    pub fn set_life_llm_budget_for_test(
        &self,
        budget_day: &str,
        bucket: &str,
        used_calls: u32,
        now_ms: i64,
    ) -> Result<(), Error> {
        self.write(|tx| {
            db(tx.execute(
                "insert into life_llm_budget(budget_day,bucket,used_calls,updated_at_ms)
                 values(?1,?2,?3,?4)
                 on conflict(budget_day,bucket) do update set
                   used_calls=excluded.used_calls,
                   updated_at_ms=excluded.updated_at_ms",
                params![budget_day, bucket, i64::from(used_calls), now_ms],
            ))?;
            Ok(())
        })
    }

    pub fn load_world_life_state_for_test(&self) -> Result<Option<WorldLifeState>, Error> {
        self.load_world_life_state()
    }
}
