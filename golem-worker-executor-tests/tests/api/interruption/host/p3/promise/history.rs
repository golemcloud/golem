use super::*;
use golem_common::model::oplog::host_functions::host_response_from_typed_schema_value;
use golem_common::model::oplog::{
    HostResponseGolemApiPromiseId, HostResponseGolemApiPromiseResult, PublicAgentInvocation,
    PublicDurableFunctionType, PublicOplogEntryWithIndex,
};
use golem_test_framework::oplog::{Calls, Count, Key, OplogRules, OplogView, Terminals};

const CREATE: &str = "golem::api::create_promise";
const GET: &str = "golem::api::get_promise_result";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PromiseRecord {
    pub invocation: OplogIndex,
    pub promise: PromiseId,
    pub create_end: OplogIndex,
    pub create_delivery: OplogIndex,
    pub wait: OplogIndex,
}

pub(super) fn invocation(
    entries: &[PublicOplogEntryWithIndex],
    key: &golem_common::model::InvocationId,
    finished: usize,
) -> anyhow::Result<OplogIndex> {
    OplogRules::of(entries)
        .invocation(Key::Method(*key))
        .started(Count::exactly(1))
        .finished_in_segment(Count::exactly(finished))
        .and()
        .ensure()?;
    let start = entries
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(start)
                if matches!(&start.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if &method.invocation_id == key))
        })
        .expect("the rules require one Started of the invocation");
    Ok(start.oplog_index)
}

fn terminals(entries: &[PublicOplogEntryWithIndex], start: OplogIndex) -> usize {
    entries.call(start).terminal_count()
}

fn completed(
    entries: &[PublicOplogEntryWithIndex],
    start: OplogIndex,
) -> anyhow::Result<(
    OplogIndex,
    OplogIndex,
    golem_common::model::oplog::HostResponse,
)> {
    let ends: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) if end.start_index == start => {
                Some((entry.oplog_index, end))
            }
            _ => None,
        })
        .collect();
    let deliveries: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::CompletionDelivered(delivery) if delivery.start_index == start => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect();
    ensure!(ends.len() == 1 && terminals(entries, start) == 1 && deliveries.len() == 1);
    let (end_index, end) = ends[0];
    ensure!(start < end_index && end_index < deliveries[0]);
    let name = entries
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(call) if entry.oplog_index == start => {
                Some(call.function_name.as_str())
            }
            _ => None,
        })
        .context("Start")?;
    let response = host_response_from_typed_schema_value(
        name,
        end.response.clone().context("promise response")?,
    )
    .map_err(anyhow::Error::msg)?;
    Ok((end_index, deliveries[0], response))
}

pub(super) fn promise_record(
    entries: &[PublicOplogEntryWithIndex],
    key: &golem_common::model::InvocationId,
    owner: &AgentId,
    ready: bool,
    finished: usize,
) -> anyhow::Result<Option<PromiseRecord>> {
    let waits = entries.starts_of(GET);
    if waits.is_empty() {
        return Ok(None);
    }
    ensure!(
        waits.len() == 1,
        "original get-result Start must be repaired, not replaced: {waits:?}"
    );
    let invocation = invocation(entries, key, finished)?;
    let creates = entries.starts_of(CREATE);
    ensure!(
        creates.len() == 1,
        "one real guest-created promise: {creates:?}"
    );
    let create = creates[0].oplog_index;
    let wait = waits[0].oplog_index;
    ensure!(invocation < create && create < wait);
    for entry in [creates[0], waits[0]] {
        let PublicOplogEntry::Start(start) = &entry.entry else {
            unreachable!()
        };
        ensure!(start.parent_start_index.is_none() && start.observational_owner.is_none());
        ensure!(if entry.oplog_index == create {
            matches!(
                start.durable_function_type,
                PublicDurableFunctionType::WriteLocal(_)
            )
        } else {
            matches!(
                start.durable_function_type,
                PublicDurableFunctionType::ReadRemote(_)
            )
        });
    }
    let (create_end, create_delivery, response) = completed(entries, create)?;
    let promise = HostResponseGolemApiPromiseId::try_from(response)
        .map_err(anyhow::Error::msg)?
        .promise_id;
    ensure!(
        &promise.agent_id == owner && promise.oplog_idx == create,
        "guest promise must belong to the actual invocation owner: {promise:?}, {owner:?}"
    );
    ensure!(create_delivery < wait);
    ensure!(!entries.iter().any(|entry| matches!(&entry.entry, PublicOplogEntry::CompletionDiscarded(d) if d.start_index == create || d.start_index == wait)));
    ensure!(
        !entries
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Revert(_)))
    );
    if ready {
        let (_, delivery, response) = completed(entries, wait)?;
        ensure!(
            HostResponseGolemApiPromiseResult::try_from(response)
                .map_err(anyhow::Error::msg)?
                .result
                == Some(PAYLOAD.to_vec())
        );
        if finished == 1 {
            let finish = entries
                .iter()
                .find(|entry| {
                    entry.oplog_index > invocation
                        && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                })
                .context("method Finished")?;
            ensure!(delivery < finish.oplog_index);
        }
    } else {
        ensure!(terminals(entries, wait) == 0);
        ensure!(!entries.iter().any(|entry| matches!(&entry.entry, PublicOplogEntry::CompletionDelivered(d) if d.start_index == wait)), "no fabricated result or observation while pending");
    }
    Ok(Some(PromiseRecord {
        invocation,
        promise,
        create_end,
        create_delivery,
        wait,
    }))
}

pub(super) fn settled(entries: &[PublicOplogEntryWithIndex]) -> anyhow::Result<()> {
    let last = entries
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .context("Finished")?;
    OplogRules::of(entries)
        .calls(Calls::all())
        .each_has(Terminals::exactly(1))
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
            "Cancelled, Error, Interrupted or Exited",
            Count::exactly(0),
            |entry| {
                matches!(
                    entry,
                    PublicOplogEntry::Cancelled(_)
                        | PublicOplogEntry::Error(_)
                        | PublicOplogEntry::Interrupted(_)
                        | PublicOplogEntry::Exited(_)
                )
            },
        )
        .ensure()
}
