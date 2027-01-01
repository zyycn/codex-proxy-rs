//! 统一账号调度循环，负责等待、容量争用和准入后的租约交接

use super::contract::*;
use crate::{
    account::{
        AccountAffinity, AccountCandidate, AccountSelection, AccountSelectionContext,
        AccountSelector, ProviderAccountId,
    },
    concurrency::{CapacityWait, ConcurrencyQueuePolicy, QueueRejection},
    engine::policy::{AccountPolicyError, AccountScheduleOwnership},
    provider_ports::{
        ProviderLeaseAcquisition, ProviderLeaseRequest, ProviderSchedulingLeaseRequest,
    },
};
use futures::{FutureExt, select_biased};
use std::{
    borrow::Cow,
    collections::HashSet,
    time::{Instant, SystemTime},
};

pub async fn schedule<A: ScheduleAdapter>(
    input: ScheduleInput<'_>,
    mut adapter: A,
) -> Result<Admitted<A::Output>, ScheduleError<A::Error>> {
    if input.cancellation.is_cancelled() {
        return Err(ScheduleError::Cancelled);
    }
    if input.deadline.is_elapsed() {
        return Err(ScheduleError::Timeout);
    }
    let run = async {
        let result = choose(
            &input,
            &mut adapter,
            input.queue_policy,
            input.prior_rejection,
        )
        .await;
        let Err(ScheduleError::Queue(reason)) = result else {
            return result;
        };
        if !input.allow_reselect || input.prior_rejection.is_some() {
            return Err(reason.into());
        }
        // 原队位随首次 choose 结束释放。重选沿用同一请求的等待预算和未到期延迟
        input
            .policy
            .reselect_after_queue_rejection(
                reason,
                input.deadline.remaining(),
                |queue| {
                    if let Some(attempt) = input.attempt {
                        attempt.trace().record(
                            "account.queue.reselect",
                            serde_json::json!({"reason": reason.to_string()}),
                        );
                    }
                    choose(&input, &mut adapter, queue, Some(reason))
                },
                |error| match error {
                    ScheduleError::Capacity { .. } => true,
                    ScheduleError::Platform(error) => A::no_alternative(error),
                    _ => false,
                },
            )
            .await
    };
    select_biased! {
        () = input.cancellation.cancelled().fuse() => Err(ScheduleError::Cancelled),
        () = input.deadline.wait().fuse() => Err(ScheduleError::Timeout),
        result = run.fuse() => result,
    }
}

enum SelectionOutcome<'a, 'c> {
    Try(AccountSelection<'c>),
    Wait(WaitPlan<'a>),
    Refresh,
    Unavailable,
}

struct WaitPlan<'a> {
    targets: Cow<'a, [ProviderAccountId]>,
    recheck_at: Option<Instant>,
}

fn next_action<'a, 'c>(
    snapshot: &'a Snapshot<impl Send>,
    affinity: Option<&'a ProviderAccountId>,
    waiting: &CapacityWait<'_, ProviderAccountId>,
    queue: ConcurrencyQueuePolicy,
    selected: Option<AccountSelection<'c>>,
) -> SelectionOutcome<'a, 'c> {
    let context = &snapshot.context;
    let candidates = &snapshot.candidates;
    let can_wait = |id: &ProviderAccountId| {
        candidates.iter().any(|candidate| {
            candidate.account.id() == id && AccountSelector.can_wait_for(candidate, context)
        })
    };
    let wait_one = |id: &'a ProviderAccountId| {
        SelectionOutcome::Wait(WaitPlan {
            targets: Cow::Borrowed(std::slice::from_ref(id)),
            recheck_at: context.deferred_until(id),
        })
    };
    let ownership = &snapshot.ownership;
    // 固定归属与根会话目标不同时，等待也只能在固定账号上进行
    let follow = ownership
        .follow
        .as_ref()
        .filter(|id| ownership.pinned.as_ref().is_none_or(|pinned| pinned == *id));
    let enabled = queue.max_waiting > 0 && !context.eligibility.bypasses_local_eligibility();
    if let Some(queued) = &snapshot.queued_only {
        // 局部快照只验证旧队位；准入前需展开完整容量与目录
        if !enabled
            || (waiting.can_try(queued) && selected.is_some())
            || (follow.is_none() && !can_wait(queued))
        {
            return SelectionOutcome::Refresh;
        }
        return wait_one(queued);
    }
    let strict = affinity.filter(|id| {
        enabled && context.policy.account_affinity() == AccountAffinity::Strict && can_wait(id)
    });
    let target = ownership.pinned.as_ref().or(follow).or(strict);
    let choice = selected.filter(|s| {
        s.is_policy_choice() || target.is_none_or(|id| id == s.candidate().account.id())
    });
    if let Some(projected) = &snapshot.projected
        && choice.is_none_or(|selected| selected.candidate().account.id() != projected)
        && !(choice.is_none()
            && follow.is_none()
            && target == Some(projected)
            && enabled
            && can_wait(projected))
    {
        return SelectionOutcome::Refresh;
    }
    if let Some(choice) = choice {
        return SelectionOutcome::Try(choice);
    }
    if !enabled {
        return SelectionOutcome::Unavailable;
    }
    if let Some(id) = follow {
        return wait_one(id);
    }
    let targets = AccountSelector.wait_targets(candidates, context, waiting, target);
    if targets.is_empty() {
        return SelectionOutcome::Unavailable;
    }
    let recheck_at = match target {
        Some(id) => context.deferred_until(id),
        None => context
            .deferred_until
            .iter()
            .filter(|(id, _)| !context.excluded_accounts.contains(*id))
            .map(|(_, at)| *at)
            .min(),
    };
    SelectionOutcome::Wait(WaitPlan {
        targets,
        recheck_at,
    })
}

async fn evaluate<'a>(
    input: &ScheduleInput<'_>,
    candidates: &'a [AccountCandidate],
    context: &mut AccountSelectionContext,
    ownership: &Ownership,
) -> Result<Option<AccountSelection<'a>>, AccountPolicyError> {
    if let Some(policy) = input.request_policy {
        policy
            .select_account(
                input.attempt_index,
                input.provider,
                input.model,
                candidates,
                context,
                AccountScheduleOwnership {
                    bound_account: ownership.bound.as_ref(),
                    follow_only: ownership.follow.is_some(),
                    pinned_account: ownership.pinned.as_ref(),
                },
            )
            .await
    } else {
        Ok(AccountSelector.select(candidates, context))
    }
}

// 平台快照与提交冲突都可能同步返回，重读前让取消与请求期限有机会被轮询
async fn yield_before_refresh() {
    let mut first = true;
    futures::future::poll_fn(|cx| {
        if std::mem::take(&mut first) {
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
}

async fn choose<A: ScheduleAdapter>(
    input: &ScheduleInput<'_>,
    adapter: &mut A,
    queue: ConcurrencyQueuePolicy,
    rejection: Option<QueueRejection>,
) -> Result<Admitted<A::Output>, ScheduleError<A::Error>> {
    let mut waiting = CapacityWait::new(input.queue, queue, input.deadline.at(), input.budget)
        .with_priority(input.priority)
        .with_periodic_recheck(input.periodic_recheck);
    let mut full = false;
    'refresh: loop {
        if full {
            yield_before_refresh().await;
        }
        let mut snapshot = adapter
            .snapshot(Scope {
                queued: waiting.queued_key(),
                full,
                queue,
                rejection,
            })
            .await
            .map_err(ScheduleError::Platform)?;
        full = true;
        let candidates = &snapshot.candidates;
        let context = &mut snapshot.context;
        if let Some(pinned) = &snapshot.ownership.pinned {
            context.excluded_accounts.extend(
                candidates
                    .iter()
                    .map(|candidate| candidate.account.id())
                    .filter(|id| *id != pinned)
                    .cloned(),
            );
        }
        context.prefer_retained_shift_owner(candidates);
        let initial_preference = context.preferred_account.clone();
        let base_exclusions = context.excluded_accounts.clone();
        let mut retry_after = None;
        loop {
            let context = &mut snapshot.context;
            context.now = SystemTime::now();
            context.excluded_accounts.clone_from(&base_exclusions);
            context.preferred_account.clone_from(&initial_preference);
            if waiting.may_block() {
                for candidate in candidates {
                    if !waiting.can_try(candidate.account.id()) {
                        context.mark_busy(candidate.account.id().clone());
                    }
                }
            }
            if context.preferred_account.is_none()
                && let Some(ids) = adapter.preferred_candidates(&snapshot.state)
            {
                let ids: HashSet<_> = ids.iter().collect();
                let mut preferred = context.clone();
                preferred.excluded_accounts.extend(
                    candidates
                        .iter()
                        .map(|c| c.account.id())
                        .filter(|id| !ids.contains(id))
                        .cloned(),
                );
                context.preferred_account = AccountSelector
                    .select(candidates, &preferred)
                    .map(|chosen| chosen.candidate().account.id().clone());
            }
            let selected = match evaluate(input, candidates, context, &snapshot.ownership).await {
                Ok(result) => result,
                Err(AccountPolicyError::StaleCandidate) => continue 'refresh,
                Err(error) => return Err(ScheduleError::Policy(error)),
            };
            let outcome = next_action(
                &snapshot,
                initial_preference.as_ref(),
                &waiting,
                queue,
                selected,
            );
            if let Some(attempt) = input.attempt {
                attempt.trace().account_selection(
                    candidates,
                    &snapshot.context,
                    match &outcome {
                        SelectionOutcome::Try(choice) => Some(choice),
                        _ => None,
                    },
                );
            }
            let selection = match outcome {
                SelectionOutcome::Refresh => continue 'refresh,
                SelectionOutcome::Try(choice) => choice,
                SelectionOutcome::Unavailable => {
                    let retry_after = retry_after
                        .into_iter()
                        .chain(adapter.retry_after(&snapshot))
                        .min();
                    if retry_after.is_some()
                        || candidates
                            .iter()
                            .any(|c| AccountSelector.can_wait_for(c, &snapshot.context))
                    {
                        return Err(ScheduleError::Capacity { retry_after });
                    }
                    return Err(ScheduleError::Platform(adapter.unavailable(&snapshot)));
                }
                SelectionOutcome::Wait(plan) => {
                    waiting.recheck_by(plan.recheck_at);
                    AccountSelector
                        .wait_for_capacity(
                            &mut waiting,
                            &plan.targets,
                            candidates,
                            &snapshot.context,
                        )
                        .await
                        .map_err(|error| {
                            tracing::info!(
                                queue_layer = "account",
                                queue_wait_ms = waiting.elapsed().as_millis() as u64,
                                reason = %error,
                                "账号排队请求被拒绝"
                            );
                            adapter.queue_error(&snapshot, error)
                        })?;
                    full = false;
                    continue 'refresh;
                }
            };
            let context = &mut snapshot.context;
            let selected = selection.candidate();
            let id = selected.account.id();
            let capacity = AccountSelector.capacity_snapshot(candidates, context);
            let Some(prepared) = adapter
                .prepare(&mut snapshot.state, context, selection)
                .await
                .map_err(ScheduleError::Platform)?
            else {
                continue 'refresh;
            };
            if let Some(attempt) = input.attempt {
                attempt
                    .verify_admission_revision()
                    .await
                    .map_err(ScheduleError::Admission)?;
            }
            // 异步检查期间资格、排班和队位都可能变化，存储端仍须原子校验共享队列令牌
            if input.cancellation.is_cancelled() {
                return Err(ScheduleError::Cancelled);
            }
            if input.deadline.is_elapsed() {
                return Err(ScheduleError::Timeout);
            }
            context.now = SystemTime::now();
            if AccountSelector
                .scheduling_blocker(selected, context)
                .is_some()
            {
                continue 'refresh;
            }
            if !waiting.can_try(id) {
                context.mark_busy(id.clone());
                continue;
            }
            let request = ProviderSchedulingLeaseRequest::new(
                input.provider.clone(),
                id.clone(),
                selected.account.revision(),
                context.concurrency_limit(selected),
                context.rpm_limit(selected),
                input.deadline,
            )
            .with_queue_claim(waiting.claim(id))
            .with_metadata(input.metadata.clone())
            .with_concurrency_pool(input.pool)
            .with_cancellation(input.cancellation.clone());
            let guard = match input
                .leases
                .try_acquire(ProviderLeaseRequest::Scheduling(request))
                .await
                .map_err(ScheduleError::Store)?
            {
                ProviderLeaseAcquisition::Busy { retry_after: delay } => {
                    adapter.busy(&mut snapshot.state, id);
                    if snapshot.projected.is_some() {
                        continue 'refresh;
                    }
                    retry_after = retry_after.into_iter().chain(delay).min();
                    context.mark_busy(id.clone());
                    continue;
                }
                ProviderLeaseAcquisition::Acquired(guard) => guard,
            };
            waiting.acquired(id);
            let elapsed = waiting.elapsed();
            let admission = Admission {
                selection,
                context,
                rejection,
                capacity,
                elapsed,
            };
            match adapter.commit(snapshot.state, prepared, admission).await {
                Ok(Some(value)) => {
                    if !elapsed.is_zero()
                        && let Some(attempt) = input.attempt
                    {
                        attempt.trace().record(
                            "account.queue.acquired",
                            serde_json::json!({"waitMs": elapsed.as_millis()}),
                        );
                    }
                    return Ok(Admitted {
                        value,
                        guard,
                        elapsed,
                    });
                }
                Ok(None) => {
                    guard.release().await.map_err(ScheduleError::Store)?;
                    continue 'refresh;
                }
                Err(error) => {
                    if let Err(release) = guard.release().await {
                        tracing::warn!(cause = %release, "平台准入失败后释放租约失败");
                    }
                    return Err(ScheduleError::Platform(error));
                }
            }
        }
    }
}
