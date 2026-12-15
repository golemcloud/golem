// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Read-only queries over a public oplog, as `get_oplog` returns it. The queries only select
//! entries; every expectation stays in the test that states it.

use anyhow::{anyhow, ensure};
use golem_common::model::InvocationId;
use golem_common::model::durable_stream::{StreamSessionRecord, StreamTerminalRecord};
use golem_common::model::oplog::{
    OplogIndex, PublicAgentEntityKind, PublicAgentInvocation, PublicEntityInvocationContext,
    PublicOplogEntry, PublicOplogEntryAttribution, PublicOplogEntryWithIndex,
};
use golem_common::schema::FromSchema;

/// The entries that refer to one durable call, selected by the oplog index of its `Start`.
#[derive(Debug)]
pub struct CallRecord<'a> {
    pub start: Option<&'a PublicOplogEntryWithIndex>,
    pub ends: Vec<&'a PublicOplogEntryWithIndex>,
    pub cancellations: Vec<&'a PublicOplogEntryWithIndex>,
    pub deliveries: Vec<&'a PublicOplogEntryWithIndex>,
    pub discards: Vec<&'a PublicOplogEntryWithIndex>,
}

impl CallRecord<'_> {
    /// The number of `End` and `Cancelled` entries of the call.
    pub fn terminal_count(&self) -> usize {
        self.ends.len() + self.cancellations.len()
    }

    /// Decodes the response of the call's single `End`. Fails when the call has no `End`,
    /// more than one, or an `End` without a response.
    pub fn end_response<T: FromSchema>(&self) -> anyhow::Result<T> {
        ensure!(
            self.ends.len() == 1,
            "expected exactly one End, found {}",
            self.ends.len()
        );
        let PublicOplogEntry::End(end) = &self.ends[0].entry else {
            unreachable!("CallRecord::ends holds only End entries")
        };
        let response = end
            .response
            .as_ref()
            .ok_or_else(|| anyhow!("the End at {} has no response", self.ends[0].oplog_index))?;
        T::from_value(response.value()).map_err(|error| anyhow!("{error:?}"))
    }
}

/// The entries of one agent invocation, selected by its invocation ID.
#[derive(Debug)]
pub struct InvocationRecord<'a> {
    pub started: Vec<&'a PublicOplogEntryWithIndex>,
    /// `AgentInvocationFinished` and `AgentInvocationFailed` entries.
    pub terminals: Vec<&'a PublicOplogEntryWithIndex>,
    pub settled: Vec<&'a PublicOplogEntryWithIndex>,
}

/// Queries over a public oplog.
pub trait OplogView {
    /// The `Start` entries of the host function with this name, in oplog order.
    fn starts_of(&self, function_name: &str) -> Vec<&PublicOplogEntryWithIndex>;

    /// The `AgentInvocationStarted` entries of the agent method invocations of `method_name`, in
    /// oplog order.
    fn method_starts(&self, method_name: &str) -> Vec<&PublicOplogEntryWithIndex>;

    /// The `AgentInvocationStarted` entries of every invocation, in oplog order.
    fn invocation_starts(&self) -> Vec<&PublicOplogEntryWithIndex>;

    /// The `golem::entity::invoke` `Start` entries that the entity of this kind and name
    /// executes, in oplog order.
    fn entity_starts(
        &self,
        kind: PublicAgentEntityKind,
        name: &str,
    ) -> Vec<&PublicOplogEntryWithIndex>;

    /// The `entity_starts` of the entity of `kind` and `name` whose immediate parent entity
    /// invocation is of `parent_kind` and `parent_name`, in oplog order.
    fn entity_starts_with_parent(
        &self,
        kind: PublicAgentEntityKind,
        name: &str,
        parent_kind: PublicAgentEntityKind,
        parent_name: &str,
    ) -> Vec<&PublicOplogEntryWithIndex>;

    /// The index of the last entry that `predicate` accepts.
    fn last_index_of(&self, predicate: impl Fn(&PublicOplogEntry) -> bool) -> Option<OplogIndex>;

    /// The index of the first entry that `predicate` accepts.
    fn first_index_of(&self, predicate: impl Fn(&PublicOplogEntry) -> bool) -> Option<OplogIndex>;

    /// The number of entries that `predicate` accepts.
    fn count_of(&self, predicate: impl Fn(&PublicOplogEntry) -> bool) -> usize;

    /// The indexes of the `Snapshot` entries, in oplog order.
    fn snapshot_indexes(&self) -> Vec<OplogIndex>;

    /// The `Start` entries whose `observational_owner` is `owner`: the host calls made inside
    /// the custom durable operation that starts at `owner`, in oplog order.
    fn owned_starts(&self, owner: OplogIndex) -> Vec<&PublicOplogEntryWithIndex>;

    /// The `Start` and the terminals and completion markers of the call that starts at `start`.
    fn call(&self, start: OplogIndex) -> CallRecord<'_>;

    /// The `AgentInvocationStarted`, terminal and `AgentInvocationSettled` entries of an
    /// invocation. Snapshot and manual-update starts carry no invocation ID, so they are never
    /// in `started`.
    fn invocation(&self, invocation_id: &InvocationId) -> InvocationRecord<'_>;

    /// The stream session records of the oplog with their oplog index, in oplog order. Fails
    /// when a record does not decode.
    fn stream_session_records(&self) -> anyhow::Result<Vec<(OplogIndex, StreamSessionRecord)>>;

    /// The stream terminal records of the oplog with their oplog index, in oplog order. Fails
    /// when a record does not decode.
    fn stream_terminal_records(&self) -> anyhow::Result<Vec<(OplogIndex, StreamTerminalRecord)>>;

    /// One line per entry, such as `12: Start(golem:websocket/client::receive), 13: End(@12)`,
    /// for assertion messages.
    fn describe(&self) -> String;
}

impl OplogView for [PublicOplogEntryWithIndex] {
    fn starts_of(&self, function_name: &str) -> Vec<&PublicOplogEntryWithIndex> {
        self.iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start)
                    if start.function_name == function_name)
            })
            .collect()
    }

    fn method_starts(&self, method_name: &str) -> Vec<&PublicOplogEntryWithIndex> {
        self.iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(&started.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.method_name == method_name))
            })
            .collect()
    }

    fn invocation_starts(&self) -> Vec<&PublicOplogEntryWithIndex> {
        self.iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
            .collect()
    }

    fn entity_starts(
        &self,
        kind: PublicAgentEntityKind,
        name: &str,
    ) -> Vec<&PublicOplogEntryWithIndex> {
        self.iter()
            .filter(|entry| entity_start_context(entry, kind, name).is_some())
            .collect()
    }

    fn entity_starts_with_parent(
        &self,
        kind: PublicAgentEntityKind,
        name: &str,
        parent_kind: PublicAgentEntityKind,
        parent_name: &str,
    ) -> Vec<&PublicOplogEntryWithIndex> {
        self.iter()
            .filter(|entry| {
                entity_start_context(entry, kind, name).is_some_and(|context| {
                    context.ancestors.last().is_some_and(|parent| {
                        parent.entity.kind == parent_kind && parent.entity.name == parent_name
                    })
                })
            })
            .collect()
    }

    fn last_index_of(&self, predicate: impl Fn(&PublicOplogEntry) -> bool) -> Option<OplogIndex> {
        self.iter()
            .rev()
            .find(|entry| predicate(&entry.entry))
            .map(|entry| entry.oplog_index)
    }

    fn first_index_of(&self, predicate: impl Fn(&PublicOplogEntry) -> bool) -> Option<OplogIndex> {
        self.iter()
            .find(|entry| predicate(&entry.entry))
            .map(|entry| entry.oplog_index)
    }

    fn count_of(&self, predicate: impl Fn(&PublicOplogEntry) -> bool) -> usize {
        self.iter().filter(|entry| predicate(&entry.entry)).count()
    }

    fn snapshot_indexes(&self) -> Vec<OplogIndex> {
        self.iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
            .map(|entry| entry.oplog_index)
            .collect()
    }

    fn owned_starts(&self, owner: OplogIndex) -> Vec<&PublicOplogEntryWithIndex> {
        self.iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::Start(start) if start.observational_owner == Some(owner)
                )
            })
            .collect()
    }

    fn call(&self, start: OplogIndex) -> CallRecord<'_> {
        let mut record = CallRecord {
            start: None,
            ends: Vec::new(),
            cancellations: Vec::new(),
            deliveries: Vec::new(),
            discards: Vec::new(),
        };
        for entry in self {
            match &entry.entry {
                PublicOplogEntry::Start(_) if entry.oplog_index == start => {
                    record.start = Some(entry)
                }
                PublicOplogEntry::End(end) if end.start_index == start => record.ends.push(entry),
                PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == start => {
                    record.cancellations.push(entry)
                }
                PublicOplogEntry::CompletionDelivered(delivered)
                    if delivered.start_index == start =>
                {
                    record.deliveries.push(entry)
                }
                PublicOplogEntry::CompletionDiscarded(discarded)
                    if discarded.start_index == start =>
                {
                    record.discards.push(entry)
                }
                _ => {}
            }
        }
        record
    }

    fn invocation(&self, invocation_id: &InvocationId) -> InvocationRecord<'_> {
        let mut record = InvocationRecord {
            started: Vec::new(),
            terminals: Vec::new(),
            settled: Vec::new(),
        };
        for entry in self {
            match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(started)
                    if started_invocation_id(&started.invocation) == Some(invocation_id) =>
                {
                    record.started.push(entry)
                }
                PublicOplogEntry::AgentInvocationFinished(finished)
                    if &finished.invocation_id == invocation_id =>
                {
                    record.terminals.push(entry)
                }
                PublicOplogEntry::AgentInvocationFailed(failed)
                    if &failed.invocation_id == invocation_id =>
                {
                    record.terminals.push(entry)
                }
                PublicOplogEntry::AgentInvocationSettled(settled)
                    if &settled.invocation_id == invocation_id =>
                {
                    record.settled.push(entry)
                }
                _ => {}
            }
        }
        record
    }

    fn stream_session_records(&self) -> anyhow::Result<Vec<(OplogIndex, StreamSessionRecord)>> {
        self.iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::StreamSession(params) => Some(
                    StreamSessionRecord::from_value(params.record.value())
                        .map(|record| (entry.oplog_index, record))
                        .map_err(|error| {
                            anyhow!(
                                "the stream session record at {} does not decode: {error:?}",
                                entry.oplog_index
                            )
                        }),
                ),
                _ => None,
            })
            .collect()
    }

    fn stream_terminal_records(&self) -> anyhow::Result<Vec<(OplogIndex, StreamTerminalRecord)>> {
        self.iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::StreamTerminal(params) => Some(
                    StreamTerminalRecord::from_value(params.record.value())
                        .map(|record| (entry.oplog_index, record))
                        .map_err(|error| {
                            anyhow!(
                                "the stream terminal record at {} does not decode: {error:?}",
                                entry.oplog_index
                            )
                        }),
                ),
                _ => None,
            })
            .collect()
    }

    fn describe(&self) -> String {
        self.iter()
            .map(|entry| format!("{}: {}", entry.oplog_index, describe_entry(&entry.entry)))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The entity attribution of `entry` when it is a `golem::entity::invoke` `Start` that the
/// entity of `kind` and `name` executes.
fn entity_start_context<'a>(
    entry: &'a PublicOplogEntryWithIndex,
    kind: PublicAgentEntityKind,
    name: &str,
) -> Option<&'a PublicEntityInvocationContext> {
    let PublicOplogEntry::Start(start) = &entry.entry else {
        return None;
    };
    let PublicOplogEntryAttribution::Entity(context) = &entry.attribution else {
        return None;
    };
    (start.function_name == "golem::entity::invoke"
        && context.invocation.entity.kind == kind
        && context.invocation.entity.name == name)
        .then_some(context)
}

/// The invocation ID an `AgentInvocationStarted` carries, when its kind has one.
pub(crate) fn started_invocation_id(invocation: &PublicAgentInvocation) -> Option<&InvocationId> {
    match invocation {
        PublicAgentInvocation::AgentInitialization(params) => Some(&params.invocation_id),
        PublicAgentInvocation::AgentMethodInvocation(params) => Some(&params.invocation_id),
        PublicAgentInvocation::ExternalTool(params) => Some(&params.invocation_id),
        PublicAgentInvocation::ProcessOplogEntries(params) => Some(&params.invocation_id),
        PublicAgentInvocation::WebhookDelivery(params) => Some(&params.invocation_id),
        PublicAgentInvocation::SaveSnapshot(_)
        | PublicAgentInvocation::LoadSnapshot(_)
        | PublicAgentInvocation::ManualUpdate(_) => None,
    }
}

fn describe_entry(entry: &PublicOplogEntry) -> String {
    match entry {
        PublicOplogEntry::Start(params) => format!("Start({})", params.function_name),
        PublicOplogEntry::End(params) => format!("End(@{})", params.start_index),
        PublicOplogEntry::Cancelled(params) => format!("Cancelled(@{})", params.start_index),
        PublicOplogEntry::CompletionDelivered(params) => {
            format!("CompletionDelivered(@{})", params.start_index)
        }
        PublicOplogEntry::CompletionDiscarded(params) => {
            format!("CompletionDiscarded(@{})", params.start_index)
        }
        PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
            PublicAgentInvocation::AgentMethodInvocation(invocation) => {
                format!("AgentInvocationStarted({})", invocation.method_name)
            }
            _ => "AgentInvocationStarted".to_string(),
        },
        PublicOplogEntry::AgentInvocationFinished(params) => format!(
            "AgentInvocationFinished({})",
            params.method_name.as_deref().unwrap_or("?")
        ),
        other => other.entry_type().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::OplogView;
    use golem_common::model::Timestamp;
    use golem_common::model::oplog::public_oplog_entry::StartParams;
    use golem_common::model::oplog::{
        DurableFunctionType, OplogIndex, PublicAgentEntity, PublicAgentEntityKind,
        PublicEntityCallMode, PublicEntityInvocation, PublicEntityInvocationContext,
        PublicOplogEntry, PublicOplogEntryAttribution, PublicOplogEntryWithIndex,
    };
    use test_r::test;

    fn invocation(kind: PublicAgentEntityKind, name: &str) -> PublicEntityInvocation {
        PublicEntityInvocation {
            entity: PublicAgentEntity {
                kind,
                name: name.to_string(),
            },
            start_index: OplogIndex::from_u64(1),
            call_mode: PublicEntityCallMode::Synchronous,
            operation: None,
            env_overlay: None,
        }
    }

    fn entity_start(
        index: u64,
        entity: PublicEntityInvocation,
        ancestors: Vec<PublicEntityInvocation>,
    ) -> PublicOplogEntryWithIndex {
        PublicOplogEntryWithIndex {
            oplog_index: OplogIndex::from_u64(index),
            attribution: PublicOplogEntryAttribution::entity(PublicEntityInvocationContext {
                invocation: entity,
                ancestors,
            }),
            entry: PublicOplogEntry::Start(StartParams {
                timestamp: Timestamp::now_utc(),
                parent_start_index: None,
                function_name: "golem::entity::invoke".into(),
                invocation_id: None,
                observational_owner: None,
                request: None,
                durable_function_type: DurableFunctionType::WriteRemote.into(),
                span_started: None,
                denial: None,
            }),
        }
    }

    #[test]
    fn entity_starts_with_parent_checks_only_the_immediate_parent() {
        let tool = || invocation(PublicAgentEntityKind::Tool, "write-file");
        let policy = || invocation(PublicAgentEntityKind::ToolMiddleware, "path-policy");
        let other = || invocation(PublicAgentEntityKind::ToolMiddleware, "audit");
        let oplog = [
            entity_start(1, tool(), vec![policy()]),
            entity_start(2, tool(), vec![policy(), other()]),
            entity_start(3, other(), vec![policy()]),
        ];

        let starts = oplog.entity_starts(PublicAgentEntityKind::Tool, "write-file");
        assert_eq!(
            starts
                .iter()
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>(),
            vec![OplogIndex::from_u64(1), OplogIndex::from_u64(2)]
        );

        let with_parent = oplog.entity_starts_with_parent(
            PublicAgentEntityKind::Tool,
            "write-file",
            PublicAgentEntityKind::ToolMiddleware,
            "path-policy",
        );
        assert_eq!(
            with_parent
                .iter()
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>(),
            vec![OplogIndex::from_u64(1)]
        );
    }
}
