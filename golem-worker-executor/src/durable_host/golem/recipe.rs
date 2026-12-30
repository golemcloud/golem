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
//! A span, an invocation context and an RPC client name spans of the agent's invocation context.
//! Their records keep the span and its ancestors as the context holds them: the attributes, and
//! for each span whether the context holds it and with which trace origin. A restore puts the
//! spans that the context held back into it, and reuses a span that it holds already, so the
//! handles share their spans again. A finished span is not in the context, so it stays out.

use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::golem::invocation_context_api::{InvocationContextEntry, SpanEntry};
use crate::durable_host::golem::retry_scope::RetryPolicyScopeEntry;
use crate::durable_host::golem::v1x::{
    GetAgentsEntry, GetOplogEntry, GetOplogReader, GetPromiseResultEntry, SearchOplogEntry,
    SearchOplogReader,
};
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{Plain, Recipe, fixed};
use crate::model::InvocationContext;
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::component::ComponentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::{
    InvocationContextSpan, InvocationContextStack, SpanId, TraceId,
};
use golem_common::model::oplog::SpanData;
use golem_common::model::{
    AgentFilter, AgentFingerprint, OplogIndex, OwnedAgentId, PromiseId, ScanCursor,
};
use std::sync::Arc;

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
    /// The span as the agent's invocation context holds it; `None` when the context does not.
    chain: Option<SpanChainRecord>,
}

#[derive(BinaryCodec)]
struct InvocationContextRecord {
    trace_id: TraceId,
    chain: SpanChainRecord,
}

/// A span and its ancestors as the agent's invocation context holds them.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub(crate) struct SpanChainRecord {
    /// The span and its ancestors, the span first.
    spans: Vec<SpanData>,
    /// For each span of `spans`, whether the context holds it.
    held: Vec<HeldSpan>,
}

impl SpanChainRecord {
    /// The span whose chain this is.
    pub(crate) fn span_id(&self) -> Option<&SpanId> {
        self.spans.first().map(|span| match span {
            SpanData::LocalSpan { span_id, .. } | SpanData::ExternalSpan { span_id } => span_id,
        })
    }
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
enum HeldSpan {
    /// The context does not hold the span, for example because it finished.
    No,
    /// The context holds the span, without a trace origin.
    Yes,
    /// The context holds the span with the trace in which it started.
    WithOrigin {
        trace_id: TraceId,
        trace_states: Vec<String>,
    },
}

/// The chain of the span `span_id`, when the context of an open invocation or of the loop holds it.
pub(crate) fn record_span<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    span_id: &SpanId,
) -> Option<SpanChainRecord> {
    contexts(ctx).find_map(|context| {
        let span = context.get(span_id).ok()?;
        Some(record_chain(context, &span))
    })
}

/// The invocation contexts of the Store, the one of the invocation that the loop runs first.
fn contexts<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
) -> impl Iterator<Item = &InvocationContext> {
    std::iter::once(ctx.state.loop_invocation_state())
        .chain(ctx.state.invocations.entries().map(|(_, entry)| entry))
        .map(|entry| &entry.invocation_context)
}

pub(crate) fn record_chain(
    context: &InvocationContext,
    span: &Arc<InvocationContextSpan>,
) -> SpanChainRecord {
    let chain = span.to_chain();
    let held = chain
        .iter()
        .map(|span| match context.spans.get(span.span_id()) {
            Some(held) if Arc::ptr_eq(held, span) => match context.span_origin(span.span_id()) {
                Some((trace_id, trace_states)) => HeldSpan::WithOrigin {
                    trace_id,
                    trace_states,
                },
                None => HeldSpan::Yes,
            },
            _ => HeldSpan::No,
        })
        .collect();
    SpanChainRecord {
        spans: SpanData::from_chain(&chain),
        held,
    }
}

/// Rebuilds the chain in the invocation context of the loop; see [`restore_chain`].
pub(crate) fn restore_span<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    record: SpanChainRecord,
) -> Result<Arc<InvocationContextSpan>, String> {
    restore_chain(
        &mut ctx.state.loop_invocation_state_mut().invocation_context,
        record,
    )
}

/// Rebuilds the chain from its root, puts the spans that the context held back into `context`,
/// and gives the span of the chain. A span that `context` holds already is kept, with the
/// attributes of the record.
pub(crate) fn restore_chain(
    context: &mut InvocationContext,
    record: SpanChainRecord,
) -> Result<Arc<InvocationContextSpan>, String> {
    if record.spans.len() != record.held.len() {
        return Err("the span chain does not say for each span whether it is held".to_string());
    }
    let mut span: Option<Arc<InvocationContextSpan>> = None;
    for (data, held) in record.spans.into_iter().zip(record.held).rev() {
        let span_id = match &data {
            SpanData::LocalSpan { span_id, .. } | SpanData::ExternalSpan { span_id } => {
                span_id.clone()
            }
        };
        let existing = match held {
            HeldSpan::No => None,
            HeldSpan::Yes | HeldSpan::WithOrigin { .. } => context.spans.get(&span_id).cloned(),
        };
        let restored = match existing {
            Some(existing) => {
                if let (
                    InvocationContextSpan::Local { .. },
                    SpanData::LocalSpan { attributes, .. },
                ) = (&*existing, data)
                {
                    for (key, value) in attributes {
                        existing.set_attribute(key, value);
                    }
                }
                existing
            }
            None => {
                let restored = match data {
                    SpanData::ExternalSpan { span_id } => {
                        InvocationContextSpan::external_parent(span_id)
                    }
                    SpanData::LocalSpan {
                        span_id,
                        start,
                        parent_id,
                        linked_context,
                        attributes,
                        inherited,
                    } => InvocationContextSpan::local()
                        .with_span_id(span_id)
                        .with_start(start)
                        .parent(parent_id.and(span.clone()))
                        .with_attributes(attributes)
                        .with_inherited(inherited)
                        .linked_context(linked_context.map(|linked| {
                            InvocationContextStack::from_oplog_data(
                                context.trace_id.clone(),
                                context.trace_states.clone(),
                                linked,
                            )
                            .spans
                            .first()
                            .clone()
                        }))
                        .build(),
                };
                match held {
                    HeldSpan::No => {}
                    HeldSpan::Yes => {
                        context.spans.insert(span_id, restored.clone());
                    }
                    HeldSpan::WithOrigin {
                        trace_id,
                        trace_states,
                    } => context.add_span_with_origin(restored.clone(), trace_id, trace_states),
                }
                restored
            }
        };
        span = Some(restored);
    }
    span.ok_or_else(|| "the span chain is empty".to_string())
}

fn batch_in_flight() -> Decline {
    Decline("a batch read of the oplog is in flight".to_string())
}

fn page_size(value: u64) -> Result<usize, String> {
    usize::try_from(value).map_err(|_| format!("the page size {value} is too large"))
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(Plain::<Ctx, GetOplogReader, OplogReadRecord> {
        name: "golem:api/get-oplog",
        copies: fixed,
        record: |_, reader| {
            let entry = reader.0.try_lock().map_err(|_| batch_in_flight())?;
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
            Ok(GetOplogReader(std::sync::Arc::new(
                tokio::sync::Mutex::new(GetOplogEntry {
                    owned_agent_id: record.owned_agent_id,
                    next_oplog_index: record.next_oplog_index,
                    current_component_revision: record.current_component_revision,
                    page_size: page_size(record.page_size)?,
                    initialized: record.initialized,
                    fingerprint: record.fingerprint,
                }),
            )))
        },
    }));
    recipes.push(Box::new(
        Plain::<Ctx, SearchOplogReader, OplogSearchRecord> {
            name: "golem:api/search-oplog",
            copies: fixed,
            record: |_, reader| {
                let entry = reader.0.try_lock().map_err(|_| batch_in_flight())?;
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
                Ok(SearchOplogReader(std::sync::Arc::new(
                    tokio::sync::Mutex::new(SearchOplogEntry {
                        owned_agent_id: record.read.owned_agent_id,
                        next_oplog_index: record.read.next_oplog_index,
                        current_component_revision: record.read.current_component_revision,
                        last_oplog_index: record.last_oplog_index,
                        page_size: page_size(record.read.page_size)?,
                        query: record.query,
                        initialized: record.read.initialized,
                        fingerprint: record.read.fingerprint,
                    }),
                )))
            },
        },
    ));
    recipes.push(Box::new(Plain::<Ctx, GetAgentsEntry, AgentListingRecord> {
        name: "golem:api/get-agents",
        copies: fixed,
        record: |_, entry| {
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
        copies: fixed,
        record: |_, entry| {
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
        copies: fixed,
        record: |_, entry| Ok(entry.scope_id),
        recreate: |_, scope_id| Ok(RetryPolicyScopeEntry { scope_id }),
    }));
    recipes.push(Box::new(Plain::<Ctx, SpanEntry, SpanRecord> {
        name: "golem:api/span",
        copies: fixed,
        record: |ctx, entry| {
            Ok(SpanRecord {
                span_id: entry.span_id.clone(),
                creation_index: entry.creation_index,
                finished: entry.finished,
                chain: if entry.finished {
                    None
                } else {
                    record_span(ctx, &entry.span_id)
                },
            })
        },
        recreate: |ctx, record| {
            if let Some(chain) = record.chain {
                restore_span(ctx, chain)?;
            }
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
        copies: fixed,
        record: |ctx, entry| {
            Ok(InvocationContextRecord {
                trace_id: TraceId::from_string(&entry.trace_id).map_err(Decline)?,
                chain: record_chain(
                    contexts(ctx)
                        .find(|context| {
                            context
                                .get(entry.span.span_id())
                                .is_ok_and(|held| Arc::ptr_eq(&held, &entry.span))
                        })
                        .unwrap_or(&ctx.state.loop_invocation_state().invocation_context),
                    &entry.span,
                ),
            })
        },
        recreate: |ctx, record| {
            Ok(InvocationContextEntry {
                trace_id: record.trace_id.to_string(),
                span: restore_span(ctx, record.chain)?,
            })
        },
    }));
}
