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
//!
//! The span of an RPC client or of a span handle is also kept for every invocation of the agent,
//! because another invocation can use the resource. When the invocation that created it overlapped
//! the one that settled last, the agent's context does not hold it, so the record reads it from
//! the kept spans. A chain says for each of its spans whether the agent kept it, and a restore
//! keeps it again and reuses a kept span that another record restored already, so the handles
//! share it as they did, also when the context does not hold it.

use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::golem::invocation_context_api::{InvocationContextEntry, SpanEntry};
use crate::durable_host::golem::retry_scope::RetryPolicyScopeEntry;
use crate::durable_host::golem::v1x::{
    GetAgentsEntry, GetOplogEntry, GetOplogReader, GetPromiseResultEntry, SearchOplogEntry,
    SearchOplogReader,
};
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{Copies, Plain, Recipe, fixed};
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::component::ComponentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::{
    AttributeValue, InvocationContextSpan, InvocationContextStack, SpanId, TraceId,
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
    trace_states: Vec<String>,
    chain: SpanChainRecord,
}

/// A span and its ancestors as the agent's invocation context holds them.
#[derive(BinaryCodec)]
pub(crate) struct SpanChainRecord {
    /// The span and its ancestors, the span first.
    spans: Vec<SpanData>,
    /// For each span of `spans`, whether the context holds it.
    held: Vec<HeldSpan>,
    /// For each span of `spans`, the trace that it started in when the agent keeps it as the
    /// span of a guest resource.
    kept: Vec<Option<ResourceOrigin>>,
}

#[derive(BinaryCodec)]
struct ResourceOrigin {
    trace_id: TraceId,
    trace_states: Vec<String>,
}

#[derive(BinaryCodec)]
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

/// The chain of the span `span_id`, when the agent's invocation context holds it or the agent
/// keeps it for a guest resource.
pub(crate) fn record_span<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    span_id: &SpanId,
) -> Option<SpanChainRecord> {
    let span = held_span(ctx, span_id)?;
    Some(record_chain(ctx, &span))
}

/// The span `span_id` as the agent's context holds it, or as the agent keeps it for a guest
/// resource.
fn held_span<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    span_id: &SpanId,
) -> Option<Arc<InvocationContextSpan>> {
    let context = &ctx.state.loop_invocation_state().invocation_context;
    context.get(span_id).ok().or_else(|| {
        ctx.state
            .invocations
            .resource_span(span_id)
            .map(|(span, _, _)| span.clone())
    })
}

fn record_chain<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    span: &Arc<InvocationContextSpan>,
) -> SpanChainRecord {
    let context = &ctx.state.loop_invocation_state().invocation_context;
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
    let kept = chain
        .iter()
        .map(
            |span| match ctx.state.invocations.resource_span(span.span_id()) {
                Some((kept, trace_id, trace_states)) if Arc::ptr_eq(kept, span) => {
                    Some(ResourceOrigin {
                        trace_id: trace_id.clone(),
                        trace_states: trace_states.to_vec(),
                    })
                }
                _ => None,
            },
        )
        .collect();
    SpanChainRecord {
        spans: SpanData::from_chain(&chain),
        held,
        kept,
    }
}

/// What [`record_span`] copies of the span `span_id`: nothing when neither the agent's
/// invocation context holds the span nor the agent keeps it for a guest resource.
pub(crate) fn span_copies<Ctx: WorkerCtx>(ctx: &DurableWorkerCtx<Ctx>, span_id: &SpanId) -> Copies {
    match held_span(ctx, span_id) {
        Some(span) => chain_copies(ctx, &span),
        None => Copies::default(),
    }
}

/// What [`record_chain`] copies of the chain of `span`: the data of each span of the chain and of
/// its linked contexts, with the names and values of its attributes, and the trace states that
/// the context holds for it. The walk follows the parents in place and borrows the trace states,
/// so it copies nothing of the chain.
fn chain_copies<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    span: &Arc<InvocationContextSpan>,
) -> Copies {
    let context = &ctx.state.loop_invocation_state().invocation_context;
    let mut copies = Copies::default();
    // The first span of each chain that the walk has still to count.
    let mut chains = vec![span.clone()];
    while let Some(first) = chains.pop() {
        let mut current = Some(first);
        while let Some(span) = current.take() {
            copies = copies
                + Copies::slots::<SpanData>(1)
                + Copies::slots::<HeldSpan>(1)
                + Copies::slots::<Option<ResourceOrigin>>(1);
            let kept = ctx
                .state
                .invocations
                .resource_span(span.span_id())
                .map(|(_, _, trace_states)| trace_states);
            for trace_states in [context.span_trace_states(span.span_id()), kept]
                .into_iter()
                .flatten()
            {
                copies = copies
                    + Copies::bytes(trace_states.iter().map(String::len).sum())
                    + Copies::slots::<String>(trace_states.len());
            }
            if let InvocationContextSpan::Local { state, .. } = &*span {
                let state = state.read().unwrap();
                copies = copies
                    + Copies::slots::<(String, AttributeValue)>(state.attributes.len())
                    + Copies::bytes(
                        state
                            .attributes
                            .iter()
                            .map(|(name, AttributeValue::String(value))| name.len() + value.len())
                            .sum(),
                    );
                if let Some(linked) = &state.linked_context {
                    chains.push(linked.clone());
                }
                current = state.parent.clone();
            }
        }
    }
    copies
}

/// Rebuilds the chain from its root, puts the spans that the context held back into the agent's
/// invocation context and the spans that the agent kept back into its kept spans, and gives the
/// span of the chain. A span that the context or the kept spans hold already is reused.
pub(crate) fn restore_span<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    record: SpanChainRecord,
) -> Result<Arc<InvocationContextSpan>, String> {
    let SpanChainRecord { spans, held, kept } = record;
    if spans.len() != held.len() || spans.len() != kept.len() {
        return Err(
            "the span chain does not say for each span whether it is held and kept".to_string(),
        );
    }
    let (trace_id, trace_states) = {
        let context = &ctx.state.loop_invocation_state().invocation_context;
        (context.trace_id.clone(), context.trace_states.clone())
    };
    let mut span: Option<Arc<InvocationContextSpan>> = None;
    for ((data, held), kept) in spans.into_iter().zip(held).zip(kept).rev() {
        let span_id = match &data {
            SpanData::LocalSpan { span_id, .. } | SpanData::ExternalSpan { span_id } => {
                span_id.clone()
            }
        };
        let in_context = match held {
            HeldSpan::No => None,
            HeldSpan::Yes | HeldSpan::WithOrigin { .. } => ctx
                .state
                .loop_invocation_state()
                .invocation_context
                .spans
                .get(&span_id)
                .cloned(),
        };
        let in_kept = match &kept {
            Some(_) => ctx
                .state
                .invocations
                .resource_span(&span_id)
                .map(|(kept, _, _)| kept.clone()),
            None => None,
        };
        let restored = match in_context.clone().or(in_kept.clone()) {
            Some(existing) => existing,
            None => match data {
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
                            trace_id.clone(),
                            trace_states.clone(),
                            linked,
                        )
                        .spans
                        .first()
                        .clone()
                    }))
                    .build(),
            },
        };
        if in_context.is_none() {
            let context = &mut ctx.state.loop_invocation_state_mut().invocation_context;
            match held {
                HeldSpan::No => {}
                HeldSpan::Yes => {
                    context.spans.insert(span_id.clone(), restored.clone());
                }
                HeldSpan::WithOrigin {
                    trace_id,
                    trace_states,
                } => context.add_span_with_origin(restored.clone(), trace_id, trace_states),
            }
        }
        if let (Some(origin), None) = (kept, in_kept) {
            ctx.state.invocations.keep_restored_resource_span(
                restored.clone(),
                origin.trace_id,
                origin.trace_states,
            );
        }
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
        copies: |_, reader| match reader.0.try_lock() {
            Ok(entry) => Copies::tree(&entry.owned_agent_id),
            Err(_) => Ok(Copies::default()),
        },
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
            copies: |_, reader| match reader.0.try_lock() {
                Ok(entry) => {
                    Ok(Copies::tree(&entry.owned_agent_id)? + Copies::bytes(entry.query.len()))
                }
                Err(_) => Ok(Copies::default()),
            },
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
        copies: |_, entry| {
            let cursor = match entry.next_cursor.try_lock() {
                Ok(cursor) => Copies::tree(&*cursor)?,
                Err(_) => Copies::default(),
            };
            Ok(Copies::tree(&entry.agent_type_name)? + Copies::tree(&entry.filter)? + cursor)
        },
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
        copies: |_, entry| Copies::tree(&entry.promise_id),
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
        // Replay opens the scopes again in their order, so the next scope gets a later ID.
        recreate: |ctx, scope_id| {
            let after = scope_id
                .checked_add(1)
                .ok_or_else(|| format!("the retry policy scope ID {scope_id} is the last one"))?;
            let next = &mut ctx.state.next_retry_policy_scope_id;
            *next = (*next).max(after);
            Ok(RetryPolicyScopeEntry { scope_id })
        },
    }));
    recipes.push(Box::new(Plain::<Ctx, SpanEntry, SpanRecord> {
        name: "golem:api/span",
        copies: |ctx, entry| {
            Ok(if entry.finished {
                Copies::default()
            } else {
                span_copies(ctx, &entry.span_id)
            })
        },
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
        copies: |ctx, entry| {
            Ok(chain_copies(ctx, &entry.span)
                + Copies::bytes(entry.trace_states.iter().map(String::len).sum())
                + Copies::slots::<String>(entry.trace_states.len()))
        },
        record: |ctx, entry| {
            Ok(InvocationContextRecord {
                trace_id: entry.trace_id.clone(),
                trace_states: entry.trace_states.clone(),
                chain: record_chain(ctx, &entry.span),
            })
        },
        recreate: |ctx, record| {
            Ok(InvocationContextEntry {
                trace_id: record.trace_id,
                trace_states: record.trace_states,
                span: restore_span(ctx, record.chain)?,
            })
        },
    }));
}

crate::durable_host::runtime_image::resources::host_resources! {
    GetOplogReader,
    SearchOplogReader,
    GetAgentsEntry,
    GetPromiseResultEntry,
    RetryPolicyScopeEntry,
    SpanEntry,
    InvocationContextEntry,
}
