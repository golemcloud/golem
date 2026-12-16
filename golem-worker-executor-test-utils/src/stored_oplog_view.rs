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

//! Read-only queries over a stored oplog, as `stored_oplog` returns it. The queries only select
//! entries; every expectation stays in the test that states it.

use golem_common::model::InvocationId;
use golem_common::model::oplog::{CreateRequest, OplogEntry};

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
