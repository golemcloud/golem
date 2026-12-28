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

use super::{Oplog, UnreadableOplog};
use golem_common::model::InvocationId;
use golem_common::model::durable_stream::StreamSessionRecord;
use golem_common::model::oplog::{OplogEntry, OplogIndex, OplogPayload, ReturnedValue};

pub enum StreamFact {
    Session(OplogPayload<StreamSessionRecord>),
    Returned(InvocationId, OplogPayload<ReturnedValue>),
    Finished(InvocationId),
}

impl StreamFact {
    fn of(entry: &OplogEntry) -> Option<Self> {
        match entry {
            OplogEntry::StreamSession { record, .. } => Some(Self::Session(record.reference())),
            OplogEntry::AgentInvocationReturned {
                invocation_id,
                result,
                ..
            } => Some(Self::Returned(*invocation_id, result.reference())),
            OplogEntry::AgentInvocationFinished { invocation_id, .. } => {
                Some(Self::Finished(*invocation_id))
            }
            _ => None,
        }
    }
}

/// Capture before loading committed projections. A concurrent commit can then only overlap
/// the snapshot; discard facts already covered by the returned projection.
pub struct StreamTail {
    pub committed: OplogIndex,
    pub through: OplogIndex,
    facts: Vec<(OplogIndex, StreamFact)>,
}

impl StreamTail {
    pub fn committed(index: OplogIndex) -> Self {
        Self {
            committed: index,
            through: index,
            facts: Vec::new(),
        }
    }

    pub fn capture<'a>(
        committed: OplogIndex,
        entries: impl Iterator<Item = &'a OplogEntry>,
    ) -> Self {
        let mut tail = Self::committed(committed);
        for entry in entries {
            tail.through = tail.through.next();
            if let Some(fact) = StreamFact::of(entry) {
                tail.facts.push((tail.through, fact));
            }
        }
        tail
    }

    pub fn session(self, index: OplogIndex) -> Option<OplogPayload<StreamSessionRecord>> {
        self.facts
            .into_iter()
            .find_map(|(position, fact)| match fact {
                StreamFact::Session(record) if position == index => Some(record),
                _ => None,
            })
    }

    pub fn after(self, oplog: &dyn Oplog, covered: OplogIndex) -> StreamFacts<'_> {
        let overlap = self.facts.partition_point(|(index, _)| *index <= covered);
        StreamFacts {
            cold: (covered < self.committed).then_some((oplog, covered, self.committed)),
            batch: std::collections::BTreeMap::new().into_iter(),
            buffered: self.facts.into_iter().skip(overlap),
        }
    }
}

/// Standalone stores without a covering index rebuild the missing prefix one batch at a time.
pub struct StreamFacts<'a> {
    cold: Option<(&'a dyn Oplog, OplogIndex, OplogIndex)>,
    batch: std::collections::btree_map::IntoIter<OplogIndex, OplogEntry>,
    buffered: std::iter::Skip<std::vec::IntoIter<(OplogIndex, StreamFact)>>,
}

impl StreamFacts<'_> {
    pub async fn next(&mut self) -> Result<Option<(OplogIndex, StreamFact)>, UnreadableOplog> {
        while let Some((oplog, covered, committed)) = &mut self.cold {
            for (index, entry) in self.batch.by_ref() {
                *covered = index;
                if let Some(fact) = StreamFact::of(&entry) {
                    return Ok(Some((index, fact)));
                }
            }
            let Some(chunk) = oplog.retention().chunk(covered.next(), *committed, 1024) else {
                self.cold = None;
                break;
            };
            self.batch = oplog
                .read_exact(&super::ReadPermit(()), chunk.start, chunk.count)
                .await?
                .into_iter();
        }
        Ok(self.buffered.next())
    }
}
