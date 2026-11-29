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
use golem_common::model::oplog::{
    CreateRequest, OplogEntry, OplogIndex, PublicAgentInvocation, PublicOplogEntry,
    PublicOplogEntryWithIndex,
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

    fn describe(&self) -> String {
        self.iter()
            .map(|entry| format!("{}: {}", entry.oplog_index, describe_entry(&entry.entry)))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The invocation ID an `AgentInvocationStarted` carries, when its kind has one.
pub(crate) fn started_invocation_id(invocation: &PublicAgentInvocation) -> Option<&InvocationId> {
    match invocation {
        PublicAgentInvocation::AgentInitialization(params) => Some(&params.invocation_id),
        PublicAgentInvocation::AgentMethodInvocation(params) => Some(&params.invocation_id),
        PublicAgentInvocation::ExternalTool(params) => Some(&params.invocation_id),
        PublicAgentInvocation::ProcessOplogEntries(params) => Some(&params.invocation_id),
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

/// How many invocation entries of each kind a stored oplog has, of any invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvocationCounts {
    pub pending: usize,
    pub started: usize,
    pub finished: usize,
}

/// The positions in a stored oplog slice of the entries of one invocation.
#[derive(Debug)]
pub struct StoredInvocationRecord {
    pub pending: Vec<usize>,
    pub started: Vec<usize>,
    pub finished: Vec<usize>,
    pub settled: Vec<usize>,
}

/// Queries over a stored oplog, as `stored_oplog` returns it. Positions are indexes into the
/// slice, because stored entries carry no oplog index.
pub trait StoredOplogView {
    /// The number of `PendingAgentInvocation`, `AgentInvocationStarted` and
    /// `AgentInvocationFinished` entries.
    fn invocation_counts(&self) -> InvocationCounts;

    /// The pending, started, finished and settled entries of one invocation.
    fn invocation(&self, invocation_id: &InvocationId) -> StoredInvocationRecord;

    /// The requests of the `Create` entries, in oplog order.
    fn create_requests(&self) -> Vec<&CreateRequest>;
}

impl StoredOplogView for [OplogEntry] {
    fn invocation_counts(&self) -> InvocationCounts {
        let count =
            |predicate: fn(&OplogEntry) -> bool| self.iter().filter(|e| predicate(e)).count();
        InvocationCounts {
            pending: count(|entry| matches!(entry, OplogEntry::PendingAgentInvocation { .. })),
            started: count(|entry| matches!(entry, OplogEntry::AgentInvocationStarted { .. })),
            finished: count(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. })),
        }
    }

    fn invocation(&self, invocation_id: &InvocationId) -> StoredInvocationRecord {
        let mut record = StoredInvocationRecord {
            pending: Vec::new(),
            started: Vec::new(),
            finished: Vec::new(),
            settled: Vec::new(),
        };
        for (position, entry) in self.iter().enumerate() {
            match entry {
                OplogEntry::PendingAgentInvocation {
                    invocation_id: id, ..
                } if id == invocation_id => record.pending.push(position),
                OplogEntry::AgentInvocationStarted {
                    invocation_id: id, ..
                } if id == invocation_id => record.started.push(position),
                OplogEntry::AgentInvocationFinished {
                    invocation_id: id, ..
                } if id == invocation_id => record.finished.push(position),
                OplogEntry::AgentInvocationSettled {
                    invocation_id: id, ..
                } if id == invocation_id => record.settled.push(position),
                _ => {}
            }
        }
        record
    }

    fn create_requests(&self) -> Vec<&CreateRequest> {
        self.iter()
            .filter_map(|entry| match entry {
                OplogEntry::Create { parameters, .. } => Some(&parameters.create_request),
                _ => None,
            })
            .collect()
    }
}
