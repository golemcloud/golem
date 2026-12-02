use super::*;
use anyhow::ensure;
use golem_common::model::oplog::{PublicAgentInvocation, PublicOplogEntryWithIndex};
use golem_test_framework::oplog::{Count, Key, OplogRules, OplogShape};

mod blob_filesystem;
mod blob_mutations;
mod db_kv;
mod entity;
mod frontend_streams;
mod http_peer;
mod p2;
mod p3;
mod rpc;
mod sleep;
mod websocket;

test_r::tag_suite!(blob_filesystem, group5);
test_r::tag_suite!(blob_mutations, group5);
test_r::tag_suite!(db_kv, group5);
test_r::tag_suite!(entity, group5);
test_r::tag_suite!(frontend_streams, group5);
test_r::tag_suite!(rpc, group5);
test_r::tag_suite!(sleep, group5);
test_r::tag_suite!(websocket, group5);

/// Fails unless the method invocation `key` started once and its segment holds `finished`
/// `AgentInvocationFinished` entries.
pub(super) fn assert_invocation(
    entries: &[PublicOplogEntryWithIndex],
    key: &golem_common::model::InvocationId,
    finished: usize,
) -> anyhow::Result<()> {
    OplogRules::of(entries)
        .invocation(Key::Method(*key))
        .started(Count::exactly(1))
        .finished_in_segment(Count::exactly(finished))
        .and()
        .ensure()
}

/// Fails unless the history is settled with no failed invocation, cancellation or error hint.
pub(super) fn assert_settled_history(entries: &[PublicOplogEntryWithIndex]) -> anyhow::Result<()> {
    OplogShape::of(entries)
        .no_background_work()
        .forbid("a failed invocation, cancellation or error hint", |entry| {
            matches!(
                entry,
                PublicOplogEntry::AgentInvocationFailed(_)
                    | PublicOplogEntry::Cancelled(_)
                    | PublicOplogEntry::Error(_)
            )
        })
        .ensure_settled()
}
