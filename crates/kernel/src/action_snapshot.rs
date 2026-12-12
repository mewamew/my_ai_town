//! 动作账本和队列一起验证，拒绝恢复缺组、重复编号或无法对应原动作的状态。
use crate::error::{KernelError, Result};
use crate::{
    action_state::{ActionBinding, GROUP_LIMIT},
    actor::Actor,
};
use protocol::{ActionGroup, ActionStatus, GroupStatus};

pub(crate) fn validate(actor: &Actor, now: f64) -> Result<()> {
    // 先确认事件按编号递增：后面按编号二分查找回执的事件。
    validate_events(actor, now)?;
    let state = &actor.actions;
    // 回执按完成顺序追加。只查编号集合会漏掉对调的两项，到下一次读档才发现回执对不上。
    let mut pending = actor
        .current
        .action
        .iter()
        .chain(actor.plan.iter().filter_map(|q| q.binding()));
    let mut running = 0;
    for (id, group) in &state.groups {
        validate_group(id, group, actor, now)?;
        if group.status == GroupStatus::Running {
            running += 1;
            ensure!(
                group.results.len() < group.actions.len()
                    && group
                        .results
                        .iter()
                        .all(|r| r.status == ActionStatus::Succeeded)
                    && (state.agent_controlled || actor.is_avatar())
                    && (group.results.len()..group.actions.len()).all(|i| {
                        pending.next().is_some_and(|binding| {
                            binding.group_id == *id
                                && binding.action_id == ActionBinding::id_for(id, i)
                                && binding.draft == group.actions[i]
                        })
                    }),
                KernelError::snapshot("存档未完成动作组与执行队列不一致")
            );
        } else {
            ensure!(
                group.results.len() == group.actions.len()
                    && (group.status != GroupStatus::Succeeded
                        || group
                            .results
                            .iter()
                            .all(|r| r.status == ActionStatus::Succeeded)),
                KernelError::snapshot("存档动作组缺少最终回执")
            );
        }
    }
    ensure!(
        running <= 1 && pending.next().is_none(),
        KernelError::snapshot("同一村民存在多组并行身体动作")
    );
    Ok(())
}

fn validate_group(id: &str, group: &ActionGroup, actor: &Actor, now: f64) -> Result<()> {
    ensure!(
        id == group.id
            && !id.is_empty()
            && !group.actions.is_empty()
            && group.actions.len() <= GROUP_LIMIT
            && group.accepted_at.is_finite()
            && group.accepted_at <= now
            && group.results.len() <= group.actions.len(),
        KernelError::snapshot("存档动作组无效")
    );
    for (i, result) in group.results.iter().enumerate() {
        let draft = &group.actions[i];
        let events_match = !result.event_ids.is_empty()
            && result.event_ids.iter().all(|id| {
                actor
                    .journal
                    .event(*id)
                    .is_some_and(|e| e.action_id.as_ref() == Some(&result.action_id))
            });
        ensure!(
            result.action_id == ActionBinding::id_for(id, i)
                && result.group_id == id
                && result.verb == draft.intent.verb
                && result.prop_id == draft.prop_id
                && result.ended_at.is_finite()
                && result.ended_at <= now
                && !result
                    .started_at
                    .is_some_and(|s| !s.is_finite() || s > result.ended_at)
                && events_match,
            KernelError::snapshot("存档动作回执与原命令或事件不一致")
        );
    }
    Ok(())
}

fn validate_events(actor: &Actor, now: f64) -> Result<()> {
    let mut previous = 0;
    for event in &actor.journal.events {
        ensure!(
            event.event_id > previous && event.at.is_finite() && event.at <= now,
            KernelError::snapshot("存档事件编号或时间无效")
        );
        previous = event.event_id;
    }
    Ok(())
}
