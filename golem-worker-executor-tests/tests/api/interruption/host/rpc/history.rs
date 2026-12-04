use super::*;
use golem_common::model::oplog::payload::HostRequestGolemRpcInvoke;
use golem_common::model::oplog::{
    PublicAgentInvocation, PublicDurableFunctionType, PublicOplogEntryWithIndex,
};
use golem_common::schema::FromSchema;
use golem_test_framework::oplog::{Calls, Count, Key, OplogRules, OplogView, Terminals};

const RPC: &str = "golem::rpc::wasm-rpc::invoke_and_await";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Call {
    pub start: OplogIndex,
    pub target_key: IdempotencyKey,
}

pub(super) fn invocation(
    entries: &[PublicOplogEntryWithIndex],
    key: &golem_common::model::InvocationId,
    method: &str,
    finished: usize,
) -> anyhow::Result<OplogIndex> {
    OplogRules::of(entries)
        .invocation(Key::MethodWithName(*key, method.to_string()))
        .started(Count::exactly(1))
        .finished_in_segment(Count::exactly(finished))
        .and()
        .count("PendingAgentInvocation of the key", Count::exactly(1), {
            let key = *key;
            move |entry| is_pending_of(entry, &key)
        })
        .ensure()?;
    let start = entries
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(started)
                if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                    if &call.invocation_id == key && call.method_name == method))
        })
        .expect("the rules require one Started of the invocation")
        .oplog_index;
    let accepted = entries
        .iter()
        .find(|entry| is_pending_of(&entry.entry, key))
        .expect("the rules require one PendingAgentInvocation of the key");
    ensure!(
        matches!(&accepted.entry, PublicOplogEntry::PendingAgentInvocation(pending)
            if matches!(&pending.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                if call.method_name == method)),
        "the accepted invocation {key} is not of {method}"
    );
    ensure!(accepted.oplog_index < start);
    Ok(start)
}

/// Whether `entry` is the `PendingAgentInvocation` of the method invocation `key`.
fn is_pending_of(entry: &PublicOplogEntry, key: &golem_common::model::InvocationId) -> bool {
    matches!(entry, PublicOplogEntry::PendingAgentInvocation(pending)
        if matches!(&pending.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
            if &call.invocation_id == key))
}

pub(super) fn caller(
    entries: &[PublicOplogEntryWithIndex],
    key: &golem_common::model::InvocationId,
    target: &AgentId,
    completed: bool,
    finished: usize,
) -> anyhow::Result<Option<Call>> {
    let calls: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) if start.function_name == RPC => {
                Some((entry.oplog_index, start))
            }
            _ => None,
        })
        .collect();
    if calls.is_empty() {
        return Ok(None);
    }
    ensure!(
        calls.len() == 1,
        "repair must retain one caller Start: {calls:?}"
    );
    let (start, call) = calls[0];
    ensure!(call.parent_start_index.is_none() && call.observational_owner.is_none());
    ensure!(matches!(
        call.durable_function_type,
        PublicDurableFunctionType::WriteRemote(_)
    ));
    let request = HostRequestGolemRpcInvoke::from_value(
        call.request.as_ref().context("RPC request")?.value(),
    )
    .map_err(anyhow::Error::msg)?;
    ensure!(&request.remote_agent_id == target && request.method_name == "inc_after_promise");
    // The invocation span is embedded in Start. The key derives from the call's own Start index.
    ensure!(
        call.span_started.is_some(),
        "the RPC Start must carry its span"
    );
    let golem_common::model::InvocationRequestKey::Internal(target_key) = &request.request_key
    else {
        bail!("RPC must carry an internal request key: {request:?}");
    };
    ensure!(
        *target_key == IdempotencyKey::derived(&IdempotencyKey::new(key.to_string()), start),
        "unexpected derived key: {request:?}, {start}"
    );
    let target_key = target_key.clone();
    let invocation = invocation(entries, key, METHOD, finished)?;
    ensure!(invocation < start);
    terminal(entries, start, completed, usize::from(completed))?;
    ensure!(
        !entries
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Revert(_)))
    );
    Ok(Some(Call { start, target_key }))
}

pub(super) fn terminal(
    entries: &[PublicOplogEntryWithIndex],
    start: OplogIndex,
    completed: bool,
    deliveries: usize,
) -> anyhow::Result<()> {
    let mut ends = Vec::new();
    let mut delivered = Vec::new();
    for entry in entries {
        match &entry.entry {
            PublicOplogEntry::End(end) if end.start_index == start => ends.push(entry.oplog_index),
            PublicOplogEntry::CompletionDelivered(d) if d.start_index == start => {
                delivered.push(entry.oplog_index)
            }
            PublicOplogEntry::Cancelled(c) if c.start_index == start => {
                bail!("fabricated cancellation: {entry:?}")
            }
            PublicOplogEntry::CompletionDiscarded(d) if d.start_index == start => {
                bail!("discarded result: {entry:?}")
            }
            _ => {}
        }
    }
    ensure!(
        ends.len() == usize::from(completed) && delivered.len() == deliveries,
        "{start}: End {ends:?}, delivery {delivered:?}, expected completed={completed}, deliveries={deliveries}"
    );
    if completed {
        ensure!(ends[0] > start);
        ensure!(delivered.iter().all(|index| *index > ends[0]));
    }
    Ok(())
}

pub(super) fn target(
    entries: &[PublicOplogEntryWithIndex],
    key: &golem_common::model::InvocationId,
    completed: bool,
) -> anyhow::Result<Option<OplogIndex>> {
    let waits: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name == "golem::api::get_promise_result" =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect();
    if waits.is_empty() {
        return Ok(None);
    }
    ensure!(waits.len() == 1);
    let invocation = invocation(entries, key, "inc_after_promise", usize::from(completed))?;
    ensure!(invocation < waits[0]);
    terminal(entries, waits[0], completed, usize::from(completed))?;
    Ok(Some(waits[0]))
}

pub(super) fn settled(entries: &[PublicOplogEntryWithIndex]) -> anyhow::Result<()> {
    let last = entries
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .context("Finished")?;
    OplogRules::of(entries)
        .calls(Calls::all())
        .each_has(Terminals::exactly(1).ends_only())
        .count_indexed(
            "Start or End at or after last",
            Count::exactly(0),
            move |e| {
                e.oplog_index >= last
                    && matches!(
                        e.entry,
                        PublicOplogEntry::Start(_) | PublicOplogEntry::End(_)
                    )
            },
        )
        .count(
            "Cancelled, CompletionDiscarded, Error, Interrupted or Exited",
            Count::exactly(0),
            |entry| {
                matches!(
                    entry,
                    PublicOplogEntry::Cancelled(_)
                        | PublicOplogEntry::CompletionDiscarded(_)
                        | PublicOplogEntry::Error(_)
                        | PublicOplogEntry::Interrupted(_)
                        | PublicOplogEntry::Exited(_)
                )
            },
        )
        .ensure()
}

/// The user `Interrupted` at `interrupt_index` is the only `Interrupted` entry and comes before
/// the last `AgentInvocationFinished`; otherwise the history is settled as [`settled`] checks.
pub(super) fn settled_after_user_interrupt(
    entries: &[PublicOplogEntryWithIndex],
    interrupt_index: OplogIndex,
) -> anyhow::Result<()> {
    let interrupts: Vec<_> = entries
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::Interrupted(_)))
        .map(|entry| entry.oplog_index)
        .collect();
    ensure!(
        interrupts == [interrupt_index],
        "changed user Interrupt history: {interrupts:?}"
    );
    let last = entries
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .context("Finished")?;
    ensure!(interrupt_index < last);
    OplogRules::of(entries)
        .calls(Calls::all())
        .each_has(Terminals::exactly(1).ends_only())
        .count_indexed(
            "Start or End at or after last",
            Count::exactly(0),
            move |e| {
                e.oplog_index >= last
                    && matches!(
                        e.entry,
                        PublicOplogEntry::Start(_) | PublicOplogEntry::End(_)
                    )
            },
        )
        .count(
            "Cancelled, CompletionDiscarded, Error or Exited",
            Count::exactly(0),
            |entry| {
                matches!(
                    entry,
                    PublicOplogEntry::Cancelled(_)
                        | PublicOplogEntry::CompletionDiscarded(_)
                        | PublicOplogEntry::Error(_)
                        | PublicOplogEntry::Exited(_)
                )
            },
        )
        .ensure()
}
