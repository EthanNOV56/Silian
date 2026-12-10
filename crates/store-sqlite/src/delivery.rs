use super::*;
use serde_json::json;
use silian_kernel::{DeliveryAttempt, DeliveryStore};
pub(super) fn allowed_action_in_tx(
    tx: &Transaction,
    action: &str,
    now: i64,
) -> Result<bool, Error> {
    // Private actions enforce strict audience membership & validity boundaries; group actions
    // tolerate bystander member join/leave churn while still enforcing group enablement and
    // memory source/watermark dependencies.
    db(tx.query_row("with target as (
        select e.message_id,e.conversation,e.audience_version,c.kind from delivery d
        join events e on e.message_id=d.message
        join conversations c on c.id=e.conversation
        where d.action=?1
    ), current(actor) as (
        select m.actor from members m join target t on t.conversation=m.conversation
        where m.since<=?2 and (m.until is null or m.until>?2)
    ), original(actor) as (
        select r.actor from event_readers r join target t on t.message_id=r.message_id
    ) select exists(select 1 from target t join conversations c on c.id=t.conversation
        where (
            (t.kind='private'
                and t.audience_version=c.audience_version
                and not exists(select actor from original except select actor from current)
                and not exists(select actor from current except select actor from original)
                and not exists(select 1 from memory_action_policy p where p.action=?1 and p.valid_until is not null and p.valid_until<=?2))
            or (t.kind='group'
                and (not exists(select 1 from group_policies gp where gp.conversation=c.id and gp.enabled=0)
                     or (exists(select 1 from feature_gates fg where fg.scope=c.id and fg.enabled=1)
                         and not exists(select 1 from memory_dependencies md where md.action=?1))))
        ))
        and not exists(select 1 from memory_dependencies d left join memory_sources s
        on s.instance=d.instance and s.kind=d.kind and s.id=d.id
        left join memory_times mt
        on mt.instance=s.instance and mt.kind=s.kind and mt.id=s.id
        where d.action=?1
        and (s.rev is null or s.rev<>d.rev or s.state<>'active'
             or mt.valid_from>?2 or mt.valid_until<=?2
             or exists(select 1 from memory_truncated_domains td join memory_delete_watermarks w on w.domain=td.domain
                       where td.instance=s.instance and td.kind=s.kind and td.id=s.id and td.rev=s.rev and w.watermark>td.delete_watermark)))",
        params![action, now],|row|row.get(0)))
}
fn allowed(tx: &Transaction, attempt: &DeliveryAttempt, now: i64) -> Result<bool, Error> {
    let claimed: bool = db(tx.query_row(
        "select exists(select 1 from delivery where action=?1 and number=?2 and state='claimed')",
        params![attempt.action, attempt.number],
        |r| r.get(0),
    ))?;
    if !claimed {
        return Ok(false);
    }
    allowed_action_in_tx(tx, &attempt.action, now)
}
fn suppress(tx: &Transaction, a: &DeliveryAttempt, now: i64) -> Result<(), Error> {
    db(tx.execute(
        "update delivery set state='suppressed' where action=? and number=? and state='claimed'",
        params![a.action, a.number],
    ))?;
    super::proactive_companion::on_delivery_settled_in_tx(
        tx,
        &a.action,
        false,
        "delivery_suppressed",
        now,
    )?;
    Ok(())
}
impl DeliveryStore for Store {
    fn claim(&self, now: i64) -> Result<Option<DeliveryAttempt>, Error> {
        self.claim_for(&Route::local(), now)
    }
    fn claim_for(&self, route: &Route, now: i64) -> Result<Option<DeliveryAttempt>, Error> {
        let backoff_ids: std::collections::BTreeSet<String> = self
            .delivery_retry_after
            .lock()
            .map(|mut map| {
                map.retain(|_, &mut until| until > now);
                map.keys().cloned().collect()
            })
            .unwrap_or_default();
        self.write(|tx| {
            loop {
                let mut stmt = db(tx.prepare(
                    "select d.action from delivery d
                     left join delivery_routes dr on dr.action=d.action
                     where d.state='pending'
                       and coalesce(dr.route_instance,'local:dev')=?1
                       and coalesce(dr.self_id,'local')=?2
                       and not exists(select 1 from migration_held_actions ha where ha.action=d.action and ha.held=1)
                       and not exists(select 1 from migration_state ms where ms.isolated=1)
                       and not exists(select 1 from delivery_parts dp where dp.action=d.action)
                     order by d.rowid limit 16",
                ))?;
                let pending_ids: Vec<String> = db(db(stmt.query_map(
                    params![route.instance, route.self_id],
                    |r| r.get(0),
                ))?
                .collect())?;
                drop(stmt);
                let Some(next_action) = pending_ids
                    .into_iter()
                    .find(|id| !backoff_ids.contains(id))
                else {
                    return Ok(None);
                };
                let candidate = db(tx
                    .query_row(
                        "update delivery set state='claimed',number=number+1
                         where action=?1 and state='pending'
                         returning action,number",
                        [&next_action],
                        |r| {
                            Ok(DeliveryAttempt {
                                action: r.get(0)?,
                                number: r.get(1)?,
                                term: self.term,
                            })
                        },
                    )
                    .optional())?;
                let Some(a) = candidate else { continue };
                if allowed(tx, &a, now)? {
                    return Ok(Some(a));
                }
                suppress(tx, &a, now)?;
            }
        })
    }
    fn prepare(&self, a: &DeliveryAttempt, now: i64) -> Result<Option<DeliveryRequest>, Error> {
        self.prepare_with_echo(a, &Route::local(), 0, "", now)
    }
    fn prepare_with_echo(
        &self,
        a: &DeliveryAttempt,
        route: &Route,
        generation: u64,
        echo: &str,
        now: i64,
    ) -> Result<Option<DeliveryRequest>, Error> {
        // For OneBot group actions, ensure group membership proof is fresh BEFORE writing to socket.
        if !route.is_local() {
            let conv_opt: Option<(String, String)> = {
                let c = self.db.lock().map_err(|_| Error::Unavailable)?;
                db(c.query_row(
                    "select e.conversation,c.kind from delivery d
                     join events e on e.message_id=d.message
                     join conversations c on c.id=e.conversation
                     where d.action=?1",
                    [&a.action],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?
            };
            if let Some((conv, kind)) = conv_opt
                && kind == "group"
                && self.is_group_chat_enabled(&conv)
                && self.group_sync_valid(&conv).is_none()
            {
                // Membership unverified or failed: release claimed back to pending without sending!
                self.write(|tx| {
                    db(tx.execute(
                        "update delivery set state='pending',number=case when number>0 then number-1 else 0 end
                         where action=?1 and number=?2 and state='claimed'",
                        params![a.action, a.number],
                    ))?;
                    Ok(())
                })?;
                return Ok(None);
            }
        }
        self.write(|tx| {
            if self.term != a.term {
                return Err(Error::Conflict);
            }
            if !route.is_local() {
                let active_gen: Option<i64> = db(tx
                    .query_row(
                        "select active_generation from channel_routes where instance=?1 and self_id=?2 and state='ready'",
                        params![route.instance, route.self_id],
                        |r| r.get(0),
                    )
                    .optional())?;
                let expected = i64::try_from(generation).map_err(|_| Error::Invalid)?;
                if active_gen != Some(expected) || expected <= 0 {
                    return Err(Error::Conflict);
                }
            }
            if !allowed(tx, a, now)? {
                suppress(tx, a, now)?;
                return Ok(None);
            }
            let request = db(tx.query_row(
                "select e.conversation,e.message_id,e.body from delivery d
                 join events e on e.message_id=d.message
                 left join delivery_routes dr on dr.action=d.action
                 where d.action=?1 and d.number=?2 and d.state='claimed'
                   and coalesce(dr.route_instance,'local:dev')=?3
                   and coalesce(dr.self_id,'local')=?4",
                params![a.action, a.number, route.instance, route.self_id],
                |r| {
                    Ok(DeliveryRequest {
                        action: a.action.clone(),
                        number: a.number,
                        target: ConversationId(r.get(0)?),
                        message: r.get(1)?,
                        text: r.get(2)?,
                    })
                },
            ))?;
            db(tx.execute(
                "update delivery set state='sending' where action=?",
                [&a.action],
            ))?;
            if !echo.is_empty() {
                let gen_i64 = i64::try_from(generation).map_err(|_| Error::Invalid)?;
                db(tx.execute(
                    "insert into delivery_attempts(echo,route_instance,self_id,generation,action,number,term,created_at)
                     values(?1,?2,?3,?4,?5,?6,?7,?8)",
                    params![
                        echo,
                        route.instance,
                        route.self_id,
                        gen_i64,
                        a.action,
                        a.number,
                        a.term,
                        now
                    ],
                ))?;
                db(tx.execute(
                    "update delivery_routes set generation=?1,last_echo=?2 where action=?3",
                    params![gen_i64, echo, a.action],
                ))?;
            }
            Ok(Some(request))
        })
    }
    fn unresolved(&self, after: Option<&str>, limit: u32) -> Result<Vec<DeliveryAttempt>, Error> {
        self.unresolved_for(&Route::local(), after, limit)
    }
    fn unresolved_for(
        &self,
        route: &Route,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<DeliveryAttempt>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select d.action,d.number
             from delivery d
             left join delivery_routes dr on dr.action=d.action
             where d.state='unknown'
               and coalesce(dr.route_instance,'local:dev')=?1
               and coalesce(dr.self_id,'local')=?2
               and (?3 is null or d.action>?3)
             order by d.action limit ?4",
        ))?;
        db(db(
            stmt.query_map(params![route.instance, route.self_id, after, limit], |r| {
                Ok(DeliveryAttempt {
                    action: r.get(0)?,
                    number: r.get(1)?,
                    term: self.term,
                })
            }),
        )?
        .collect())
    }
    fn settle(&self, a: &DeliveryAttempt, result: Outcome) -> Result<(), Error> {
        let (state, receipt) = match result {
            Outcome::Confirmed(proof) if proof.trim().is_empty() => return Err(Error::Invalid),
            Outcome::Confirmed(proof) => ("confirmed", Some(proof)),
            Outcome::Unknown => ("unknown", None),
            Outcome::NotExecuted { retryable } => (
                if retryable && a.number < 3 {
                    "pending"
                } else {
                    "failed"
                },
                None,
            ),
        };
        self.transition(a, state, receipt)
    }
    fn reconcile(
        &self,
        a: &DeliveryAttempt,
        r: Reconcile,
        caps: ChannelCapabilities,
    ) -> Result<(), Error> {
        match r {
            Reconcile::Found(receipt) => self.settle(a, Outcome::Confirmed(receipt)),
            Reconcile::ProvenAbsent => {
                self.transition(a, if a.number < 3 { "pending" } else { "failed" }, None)
            }
            Reconcile::Inconclusive if caps.reliable_idempotency && a.number < 3 => {
                self.transition(a, "pending", None)
            }
            Reconcile::Inconclusive => Ok(()),
        }
    }
}

impl Store {
    fn transition(
        &self,
        a: &DeliveryAttempt,
        state: &str,
        receipt: Option<String>,
    ) -> Result<(), Error> {
        self.write(|tx| {
            if self.term != a.term {
                return Err(Error::Conflict);
            }
            // A positive receipt can arrive after reconciliation released the action
            // for retry, including between claim and prepare of the next attempt.
            if state=="confirmed" {
                db(tx.execute("insert or ignore into delivery_conflicts
                    select action,?2,state,'confirmed',?3 from delivery
                    where action=?1 and ?2>0 and number>=?2 and
                    (state in ('pending','claimed') or (number>?2 and state in ('sending','unknown')))",
                    params![a.action,a.number,receipt]))?;
            }
            let n = db(tx.execute("update delivery set state=?,receipt=? where action=?3 and (
                (number=?4 and state in ('sending','unknown') and state<>?1) or
                (?1='confirmed' and ?4>0 and number>=?4 and state in ('pending','claimed','sending','unknown')))",
                params![state, receipt, a.action, a.number]))?;
            if n == 1 {
                decision::append(
                    tx,
                    json!({"action":a.action,"number":a.number,"state":state,"receipt":receipt}),
                )?
            } else {
                db(tx.execute("insert or ignore into delivery_conflicts
                    select action,?2,state,?3,coalesce(?4,'') from delivery
                    where action=?1 and number>=?2 and state in ('confirmed','failed','suppressed')
                    and (state<>?3 or receipt is not ?4)",params![a.action,a.number,state,receipt]))?;
            }
            Ok(())
        })
    }
}
