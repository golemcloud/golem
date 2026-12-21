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

//! Recipes of the Golem API resources that hold only data: oplog reads and searches, agent
//! listings, promise results, retry policy scopes, spans and invocation contexts.
//!
//! Replay rebuilds each of them from recorded results: an oplog read or an agent listing moves
//! by the recorded batches, and a span is the recorded `span_started`. The record is the state
//! that the recorded calls leave, so a restore gives the resource that replay gives.
//!
//! A span and an invocation context name spans of the agent's invocation context. That context
//! is execution state, not a resource, so these recipes recreate only the guest's handle.

use crate::durable_host::golem::invocation_context_api::{InvocationContextEntry, SpanEntry};
use crate::durable_host::golem::retry_scope::RetryPolicyScopeEntry;
use crate::durable_host::golem::v1x::{
    GetAgentsEntry, GetOplogEntry, GetPromiseResultEntry, SearchOplogEntry,
};
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{Plain, Recipe};
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::component::ComponentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::{InvocationContextStack, SpanId, TraceId};
use golem_common::model::oplog::SpanData;
use golem_common::model::{
    AgentFilter, AgentFingerprint, OplogIndex, OwnedAgentId, PromiseId, ScanCursor,
};

#[derive(BinaryCodec)]
struct OplogReadRecord {
    owned_agent_id: OwnedAgentId,
    next_oplog_index: OplogIndex,
    current_component_revision: ComponentRevision,
    page_size: u64,
    initialized: bool,
    fingerprint: Option<AgentFingerprint>,
}

#[derive(BinaryCodec)]
struct OplogSearchRecord {
    read: OplogReadRecord,
    last_oplog_index: Option<OplogIndex>,
    query: String,
}

#[derive(BinaryCodec)]
struct AgentListingRecord {
    agent_type_name: AgentTypeName,
    filter: Option<AgentFilter>,
    precise: bool,
    count: u64,
    next_cursor: Option<ScanCursor>,
}

#[derive(BinaryCodec)]
struct PromiseResultRecord {
    environment_id: EnvironmentId,
    promise_id: PromiseId,
}

#[derive(BinaryCodec)]
struct SpanRecord {
    span_id: SpanId,
    creation_index: Option<OplogIndex>,
    finished: bool,
}

#[derive(BinaryCodec)]
struct InvocationContextRecord {
    trace_id: TraceId,
    trace_states: Vec<String>,
    /// The span of the context and its ancestors, the span first.
    spans: Vec<SpanData>,
}

fn page_size(value: u64) -> Result<usize, String> {
    usize::try_from(value).map_err(|_| format!("the page size {value} is too large"))
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(Plain::<Ctx, GetOplogEntry, OplogReadRecord> {
        name: "golem:api/get-oplog",
        record: |entry| {
            Ok(OplogReadRecord {
                owned_agent_id: entry.owned_agent_id.clone(),
                next_oplog_index: entry.next_oplog_index,
                current_component_revision: entry.current_component_revision,
                page_size: entry.page_size as u64,
                initialized: entry.initialized,
                fingerprint: entry.fingerprint,
            })
        },
        recreate: |_, record| {
            Ok(GetOplogEntry {
                owned_agent_id: record.owned_agent_id,
                next_oplog_index: record.next_oplog_index,
                current_component_revision: record.current_component_revision,
                page_size: page_size(record.page_size)?,
                initialized: record.initialized,
                fingerprint: record.fingerprint,
            })
        },
    }));
    recipes.push(Box::new(
        Plain::<Ctx, SearchOplogEntry, OplogSearchRecord> {
            name: "golem:api/search-oplog",
            record: |entry| {
                Ok(OplogSearchRecord {
                    read: OplogReadRecord {
                        owned_agent_id: entry.owned_agent_id.clone(),
                        next_oplog_index: entry.next_oplog_index,
                        current_component_revision: entry.current_component_revision,
                        page_size: entry.page_size as u64,
                        initialized: entry.initialized,
                        fingerprint: entry.fingerprint,
                    },
                    last_oplog_index: entry.last_oplog_index,
                    query: entry.query.clone(),
                })
            },
            recreate: |_, record| {
                Ok(SearchOplogEntry {
                    owned_agent_id: record.read.owned_agent_id,
                    next_oplog_index: record.read.next_oplog_index,
                    current_component_revision: record.read.current_component_revision,
                    last_oplog_index: record.last_oplog_index,
                    page_size: page_size(record.read.page_size)?,
                    query: record.query,
                    initialized: record.read.initialized,
                    fingerprint: record.read.fingerprint,
                })
            },
        },
    ));
    recipes.push(Box::new(Plain::<Ctx, GetAgentsEntry, AgentListingRecord> {
        name: "golem:api/get-agents",
        record: |entry| {
            Ok(AgentListingRecord {
                agent_type_name: entry.agent_type_name.clone(),
                filter: entry.filter.clone(),
                precise: entry.precise,
                count: entry.count,
                next_cursor: entry
                    .next_cursor
                    .try_lock()
                    .map_err(|_| {
                        Decline("a page read of the agent listing is in flight".to_string())
                    })?
                    .clone(),
            })
        },
        recreate: |_, record| {
            Ok(GetAgentsEntry {
                agent_type_name: record.agent_type_name,
                filter: record.filter,
                precise: record.precise,
                count: record.count,
                next_cursor: std::sync::Arc::new(tokio::sync::Mutex::new(record.next_cursor)),
            })
        },
    }));
    recipes.push(Box::new(Plain::<
        Ctx,
        GetPromiseResultEntry,
        PromiseResultRecord,
    > {
        name: "golem:api/get-promise-result",
        record: |entry| {
            Ok(PromiseResultRecord {
                environment_id: entry.environment_id,
                promise_id: entry.promise_id.clone(),
            })
        },
        recreate: |ctx, record| {
            if record.environment_id != ctx.owned_agent_id.environment_id {
                return Err(format!(
                    "the promise result is of the environment {}, not of the agent's",
                    record.environment_id
                ));
            }
            Ok(GetPromiseResultEntry::new(
                record.environment_id,
                record.promise_id,
                ctx.state.promise_service.clone(),
            ))
        },
    }));
    recipes.push(Box::new(Plain::<Ctx, RetryPolicyScopeEntry, u64> {
        name: "golem:api/retry-policy-scope",
        record: |entry| Ok(entry.scope_id),
        // Replay opens the scopes again in their order, so the next scope gets a later ID.
        recreate: |ctx, scope_id| {
            let next = &mut ctx.state.next_retry_policy_scope_id;
            *next = (*next).max(scope_id + 1);
            Ok(RetryPolicyScopeEntry { scope_id })
        },
    }));
    recipes.push(Box::new(Plain::<Ctx, SpanEntry, SpanRecord> {
        name: "golem:api/span",
        record: |entry| {
            Ok(SpanRecord {
                span_id: entry.span_id.clone(),
                creation_index: entry.creation_index,
                finished: entry.finished,
            })
        },
        recreate: |_, record| {
            Ok(SpanEntry {
                span_id: record.span_id,
                creation_index: record.creation_index,
                finished: record.finished,
            })
        },
    }));
    recipes.push(Box::new(Plain::<
        Ctx,
        InvocationContextEntry,
        InvocationContextRecord,
    > {
        name: "golem:api/invocation-context",
        record: |entry| {
            Ok(InvocationContextRecord {
                trace_id: entry.trace_id.clone(),
                trace_states: entry.trace_states.clone(),
                spans: SpanData::from_chain(&entry.span.to_chain()),
            })
        },
        recreate: |_, record| {
            if record.spans.is_empty() {
                return Err(Decline("the invocation context has no span".to_string()).0);
            }
            let stack = InvocationContextStack::from_oplog_data(
                record.trace_id.clone(),
                record.trace_states.clone(),
                record.spans,
            );
            Ok(InvocationContextEntry {
                trace_id: record.trace_id,
                trace_states: record.trace_states,
                span: stack.spans.first().clone(),
            })
        },
    }));
}
