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

//! Recipes of the RPC clients and of the handles of accepted invocations.
//!
//! Replay rebuilds a client of a durable agent from its recorded connection call with
//! [`super::target::reconstruct_wasm_rpc_resource`]: pinned to the recorded incarnation, with no
//! environment and no configuration, and activated again by its next call. A client of an
//! ephemeral agent type is rebuilt as it was made: deferred, with no environment and no
//! configuration. The remote agent type, its method streams and its owner come from the
//! immutable metadata of the remote component revision, so the record keeps them as they are.
//! The record also keeps the connection span as the agent's invocation context holds it, so the
//! next call finds the span and its trace origin.

use super::WasmRpcTargetActivation;
use super::{EphemeralRpcTarget, InvocationEntry, WasmRpcEntry, WasmRpcEntryPayload};
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::golem::recipe::{SpanChainRecord, record_span, restore_span, span_copies};
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{Copies, Plain, Recipe};
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use golem_common::model::agent::{AgentConfigEntryDto, ParsedAgentKey};
use golem_common::model::card::owner::AgentOwnerPattern;
use golem_common::model::component::ComponentId;
use golem_common::model::invocation_context::SpanId;
use golem_common::model::type_id::TypeId;
use golem_common::model::{AgentFingerprint, OplogIndex, OwnedAgentId, OwnedInvocationId};
use golem_common::schema::agent::AgentTypeSchema;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(BinaryCodec)]
struct EphemeralRecord {
    type_id: TypeId,
    component_id: ComponentId,
    constructor: ParsedAgentKey,
}

#[derive(BinaryCodec)]
enum ActivationRecord {
    /// A client of an ephemeral agent type, with what it was made with.
    Deferred {
        env: Vec<(String, String)>,
        config: Vec<AgentConfigEntryDto>,
    },
    /// A client pinned to an incarnation of its agent.
    Pinned {
        target_fingerprint: AgentFingerprint,
    },
}

#[derive(BinaryCodec)]
struct ClientRecord {
    remote_agent_id: OwnedAgentId,
    ephemeral: Option<EphemeralRecord>,
    span_id: SpanId,
    creation_index: Option<OplogIndex>,
    activation: ActivationRecord,
    remote_agent_type: AgentTypeSchema,
    remote_component_id: ComponentId,
    remote_method_streams: BTreeMap<String, bool>,
    remote_owner: AgentOwnerPattern,
    /// The connection span as the agent's invocation context holds it.
    connection_span: Option<SpanChainRecord>,
}

/// What [`client_record`] copies of `entry`, with the chain of its connection span.
fn client_copies<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    entry: &WasmRpcEntry,
) -> Result<Copies, Decline> {
    let payload = &entry.payload;
    let activation = match &payload.target_activation {
        WasmRpcTargetActivation::DeferredEphemeral { env, config } => {
            Copies::tree(env)? + Copies::tree(config)?
        }
        _ => Copies::default(),
    };
    let ephemeral = match &payload.ephemeral {
        Some(ephemeral) => Copies::tree(&ephemeral.constructor)?,
        None => Copies::default(),
    };
    Ok(Copies::tree(&payload.remote_agent_id)?
        + ephemeral
        + Copies::tree(&payload.span_id)?
        + activation
        + Copies::tree(&*payload.remote_agent_type)?
        + Copies::tree(&*payload.remote_method_streams)?
        + Copies::tree(&payload.remote_owner)?
        + span_copies(ctx, &payload.span_id))
}

fn client_record<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    entry: &WasmRpcEntry,
) -> Result<ClientRecord, Decline> {
    let payload = &entry.payload;
    let activation = match &payload.target_activation {
        WasmRpcTargetActivation::DeferredEphemeral { env, config } => ActivationRecord::Deferred {
            env: env.clone(),
            config: config.clone(),
        },
        WasmRpcTargetActivation::Activated {
            target_fingerprint, ..
        }
        | WasmRpcTargetActivation::ReplayPending {
            target_fingerprint, ..
        } => ActivationRecord::Pinned {
            target_fingerprint: *target_fingerprint,
        },
    };
    Ok(ClientRecord {
        remote_agent_id: payload.remote_agent_id.clone(),
        ephemeral: payload.ephemeral.as_ref().map(|ephemeral| EphemeralRecord {
            type_id: ephemeral.type_id,
            component_id: ephemeral.component_id,
            constructor: ephemeral.constructor.clone(),
        }),
        span_id: payload.span_id.clone(),
        creation_index: payload.creation_index,
        activation,
        remote_agent_type: (*payload.remote_agent_type).clone(),
        remote_component_id: payload.remote_component_id,
        remote_method_streams: (*payload.remote_method_streams).clone(),
        remote_owner: payload.remote_owner.clone(),
        connection_span: record_span(ctx, &payload.span_id),
    })
}

fn recreated_client<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    record: ClientRecord,
) -> Result<WasmRpcEntry, String> {
    if let Some(span) = record.connection_span {
        restore_span(ctx, span)?;
    }
    let target_activation = match record.activation {
        ActivationRecord::Deferred { env, config } => {
            WasmRpcTargetActivation::DeferredEphemeral { env, config }
        }
        ActivationRecord::Pinned { target_fingerprint } => WasmRpcTargetActivation::ReplayPending {
            target_fingerprint,
            env: vec![],
            config: vec![],
        },
    };
    Ok(WasmRpcEntry {
        payload: Box::new(WasmRpcEntryPayload {
            remote_agent_id: record.remote_agent_id,
            ephemeral: record.ephemeral.map(|ephemeral| EphemeralRpcTarget {
                type_id: ephemeral.type_id,
                component_id: ephemeral.component_id,
                constructor: ephemeral.constructor,
            }),
            span_id: record.span_id,
            creation_index: record.creation_index,
            target_activation,
            remote_agent_type: Arc::new(record.remote_agent_type),
            remote_component_id: record.remote_component_id,
            remote_method_streams: Arc::new(record.remote_method_streams),
            remote_owner: record.remote_owner,
        }),
    })
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(Plain::<Ctx, WasmRpcEntry, ClientRecord> {
        name: "golem:agent/wasm-rpc",
        copies: client_copies,
        record: client_record,
        recreate: recreated_client,
    }));
    recipes.push(Box::new(Plain::<Ctx, InvocationEntry, OwnedInvocationId> {
        name: "golem:agent/invocation",
        copies: |_, entry| Copies::tree(&entry.id),
        record: |_, entry| Ok(entry.id.clone()),
        recreate: |_, id| Ok(InvocationEntry { id }),
    }));
}

crate::durable_host::runtime_image::resources::host_resources! {
    WasmRpcEntry,
    InvocationEntry,
}
